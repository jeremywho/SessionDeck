//! Keeps one `ssh -N -R` to the VPS alive so the gateway's port appears on the server's loopback for Caddy to front
//! (`Gateway/RelayTunnel.cs`). Network trouble is retried with a growing pause; a refused key or a changed host key
//! is final, because retrying those would only feed fail2ban on the server. Whether the path works is measured by
//! asking the public URL, not by the child being alive.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use chrono::Utc;
use serde::{Deserialize, Serialize};
use tokio::sync::watch;

use sd_protocol::{RelaySettings, RelayStatus};

use crate::atomic_file;
use crate::mini_http::{Cancel, utc_text};
use crate::types::BoxFuture;

pub const KEY_FILE_NAME: &str = "relay_ed25519";
pub const KNOWN_HOSTS_FILE_NAME: &str = "relay_known_hosts";
const STATUS_FILE_NAME: &str = "relay.json";
const LONG_LIVED: Duration = Duration::from_secs(60);
const FIRST_PROBE: Duration = Duration::from_secs(2);
const DEFAULT_MAX_PROBE_FAILURES: u32 = 6;
const STDERR_LINES: usize = 20;
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RelayExit {
    Retry,
    Terminal,
}

/// The ssh child as the tunnel sees it; a fake stands in for it in tests.
pub trait RelayChild: Send + Sync {
    /// Resolves with the exit code once the child has exited; may be awaited any number of times.
    fn exited(&self) -> BoxFuture<'_, i32>;
    fn has_exited(&self) -> bool;
    fn stderr_tail(&self) -> String;
    fn kill(&self);
}

pub type StartChild = Arc<dyn Fn(&[String]) -> Result<Arc<dyn RelayChild>, String> + Send + Sync>;
/// `None` when the public path answered, otherwise what went wrong.
pub type Probe = Arc<dyn Fn() -> BoxFuture<'static, Option<String>> + Send + Sync>;
pub type Publish = Arc<dyn Fn(RelayStatus) + Send + Sync>;
pub type Backoff = Arc<dyn Fn(u32) -> Duration + Send + Sync>;

pub struct RelayTunnel {
    settings: RelaySettings,
    gateway_port: u16,
    data_dir: PathBuf,
    start: StartChild,
    probe: Probe,
    publish: Publish,
    backoff: Backoff,
    probe_every: Duration,
    retry_every: Duration,
    max_probe_failures: u32,
    child: Mutex<Option<Arc<dyn RelayChild>>>,
}

impl RelayTunnel {
    pub fn new(settings: RelaySettings, gateway_port: u16, data_dir: impl Into<PathBuf>, start: StartChild, probe: Probe, publish: Publish) -> Self {
        Self {
            settings,
            gateway_port,
            data_dir: data_dir.into(),
            start,
            probe,
            publish,
            backoff: Arc::new(backoff),
            probe_every: Duration::from_secs(30),
            retry_every: Duration::from_secs(5),
            max_probe_failures: DEFAULT_MAX_PROBE_FAILURES,
            child: Mutex::new(None),
        }
    }

    pub fn with_backoff(mut self, backoff: Backoff) -> Self {
        self.backoff = backoff;
        self
    }

    pub fn with_probe_every(mut self, every: Duration) -> Self {
        self.probe_every = every;
        self
    }

    pub fn with_retry_every(mut self, every: Duration) -> Self {
        self.retry_every = every;
        self
    }

    pub fn with_max_probe_failures(mut self, count: u32) -> Self {
        self.max_probe_failures = count.max(1);
        self
    }

    pub async fn run(&self, cancel: &Cancel) {
        if !self.data_dir.join(KEY_FILE_NAME).exists() {
            self.publish_state("down", Some("no key file"), None, None);
            return;
        }
        if !self.data_dir.join(KNOWN_HOSTS_FILE_NAME).exists() {
            self.publish_state("down", Some("no known_hosts file"), None, None);
            return;
        }
        if let Err(msg) = parse_probe_url(&self.settings.public_url) {
            self.publish_state("down", Some(&msg), None, None);
            return;
        }
        let mut attempt = 0u32;
        while !cancel.is_cancelled() {
            self.publish_state("connecting", None, None, None);
            let started_at = Instant::now();
            let child = match (self.start)(&arguments(&self.settings, self.gateway_port, &self.data_dir)) {
                Ok(child) => child,
                Err(e) => {
                    self.publish_state("down", Some(&e), None, None);
                    let pause = (self.backoff)(attempt);
                    attempt += 1;
                    if !pause_or_cancel(pause, cancel).await {
                        break;
                    }
                    continue;
                }
            };
            *self.child.lock().unwrap_or_else(|e| e.into_inner()) = Some(child.clone());
            let probe_failure = match self.watch_until_exit(child.as_ref(), cancel).await {
                WatchOutcome::Cancelled => break,
                WatchOutcome::Exited => None,
                WatchOutcome::ProbeFailed(reason) => Some(reason),
            };
            *self.child.lock().unwrap_or_else(|e| e.into_inner()) = None;

            let tail = child.stderr_tail().trim().to_string();
            let reason = if let Some(probe_reason) = probe_failure {
                probe_reason
            } else if tail.is_empty() {
                "tunnel exited".to_string()
            } else {
                last_line(&tail)
            };
            if classify(&tail) == RelayExit::Terminal {
                self.publish_state("down", Some(&reason), None, None);
                return;
            }
            if started_at.elapsed() >= LONG_LIVED {
                attempt = 0;
            }
            self.publish_state("down", Some(&reason), None, None);
            let pause = (self.backoff)(attempt);
            attempt += 1;
            if !pause_or_cancel(pause, cancel).await {
                break;
            }
        }
        self.kill_child();
        if cancel.is_cancelled() {
            self.publish_state("down", Some("stopped"), None, None);
        }
    }

    async fn watch_until_exit(&self, child: &dyn RelayChild, cancel: &Cancel) -> WatchOutcome {
        let mut since = None;
        let mut consecutive_failures = 0u32;
        let mut wait = self.probe_every.min(FIRST_PROBE);
        loop {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return WatchOutcome::Cancelled,
                _ = child.exited() => return WatchOutcome::Exited,
                _ = tokio::time::sleep(wait) => {}
            }
            let trouble = tokio::select! {
                biased;
                _ = cancel.cancelled() => return WatchOutcome::Cancelled,
                t = (self.probe)() => t,
            };
            if child.has_exited() {
                return WatchOutcome::Exited;
            }
            let now = utc_text(Utc::now());
            match trouble {
                None => {
                    consecutive_failures = 0;
                    let at = since.get_or_insert_with(|| now.clone()).clone();
                    self.publish_state("connected", None, Some(at), Some(now));
                }
                Some(trouble) => {
                    since = None;
                    consecutive_failures += 1;
                    self.publish_state("down", Some(&trouble), None, Some(now));
                    if consecutive_failures >= self.max_probe_failures {
                        child.kill();
                        return WatchOutcome::ProbeFailed(trouble);
                    }
                }
            }
            wait = if since.is_none() { self.retry_every.min(self.probe_every) } else { self.probe_every };
        }
    }

    fn publish_state(&self, state: &str, reason: Option<&str>, since: Option<String>, probed: Option<String>) {
        (self.publish)(RelayStatus {
            state: state.to_string(),
            reason: reason.map(str::to_string),
            connected_since_utc: since,
            last_probe_utc: probed,
        });
    }

    pub fn kill_child(&self) {
        if let Some(child) = self.child.lock().unwrap_or_else(|e| e.into_inner()).take() {
            child.kill();
        }
    }
}

enum WatchOutcome {
    Cancelled,
    Exited,
    ProbeFailed(String),
}

impl Drop for RelayTunnel {
    fn drop(&mut self) {
        self.kill_child();
    }
}

async fn pause_or_cancel(pause: Duration, cancel: &Cancel) -> bool {
    tokio::select! {
        biased;
        _ = cancel.cancelled() => false,
        _ = tokio::time::sleep(pause) => !cancel.is_cancelled(),
    }
}

fn last_line(tail: &str) -> String {
    tail.split('\n').map(str::trim).rfind(|l| !l.is_empty()).unwrap_or(tail).to_string()
}

/// The ssh command line, exactly as the design fixes it; nothing of the user's own ssh configuration or agent takes part.
pub fn arguments(s: &RelaySettings, gateway_port: u16, data_dir: &Path) -> Vec<String> {
    let known_hosts = data_dir.join(KNOWN_HOSTS_FILE_NAME);
    let key = data_dir.join(KEY_FILE_NAME);
    [
        "-F",
        "none",
        "-N",
        "-T",
        "-C",
        "-o",
        "BatchMode=yes",
        "-o",
        "IdentitiesOnly=yes",
        "-o",
        "ExitOnForwardFailure=yes",
        "-o",
        "ServerAliveInterval=20",
        "-o",
        "ServerAliveCountMax=3",
        "-o",
        "StrictHostKeyChecking=yes",
        "-o",
    ]
    .into_iter()
    .map(str::to_string)
    .chain([
        format!("UserKnownHostsFile={}", known_hosts.to_string_lossy()),
        "-i".into(),
        key.to_string_lossy().into_owned(),
        "-p".into(),
        s.ssh_port.to_string(),
        "-R".into(),
        format!("127.0.0.1:{}:127.0.0.1:{gateway_port}", s.remote_port),
        format!("{}@{}", s.ssh_user, s.ssh_host),
    ])
    .collect()
}

/// A refused key, a changed host key or a missing identity file will not get better by trying again.
pub fn classify(stderr_tail: &str) -> RelayExit {
    const TERMINAL: [&str; 4] = [
        "Permission denied",
        "REMOTE HOST IDENTIFICATION HAS CHANGED",
        "Host key verification failed",
        "No such file or directory",
    ];
    if TERMINAL.iter().any(|t| stderr_tail.contains(t)) { RelayExit::Terminal } else { RelayExit::Retry }
}

/// 2 s, 4 s, 8 s … capped at a minute.
pub fn backoff(attempt: u32) -> Duration {
    Duration::from_secs((2u64 << attempt.min(10)).min(60))
}

pub fn ssh_exe() -> PathBuf {
    let root = std::env::var_os("SystemRoot").or_else(|| std::env::var_os("windir")).map(PathBuf::from).unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    root.join("System32").join("OpenSSH").join("ssh.exe")
}

pub fn status_path(data_dir: &Path) -> PathBuf {
    data_dir.join(STATUS_FILE_NAME)
}

/// `relay.json` as `System.Text.Json` writes the C# record: PascalCase keys.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct DiskStatus {
    #[serde(default, alias = "state")]
    state: String,
    #[serde(default, alias = "reason")]
    reason: Option<String>,
    #[serde(default, alias = "connectedSinceUtc")]
    connected_since_utc: Option<String>,
    #[serde(default, alias = "lastProbeUtc")]
    last_probe_utc: Option<String>,
}

/// A plain shared read: the file is rewritten every half minute by the gateway, so a reader that hits the swap comes
/// back empty and never sets the file aside as corrupt.
pub fn read_status(data_dir: &Path) -> Option<RelayStatus> {
    let text = atomic_file::read_shared_string(&status_path(data_dir)).ok()?;
    let d: DiskStatus = serde_json::from_str(&text).ok()?;
    Some(RelayStatus { state: d.state, reason: d.reason, connected_since_utc: d.connected_since_utc, last_probe_utc: d.last_probe_utc })
}

pub fn write_status(data_dir: &Path, status: &RelayStatus) -> bool {
    let disk = DiskStatus {
        state: status.state.clone(),
        reason: status.reason.clone(),
        connected_since_utc: status.connected_since_utc.clone(),
        last_probe_utc: status.last_probe_utc.clone(),
    };
    match serde_json::to_string_pretty(&disk) {
        Ok(json) => atomic_file::write(&status_path(data_dir), &json),
        Err(_) => false,
    }
}

fn probe_client() -> Option<&'static reqwest::Client> {
    static CLIENT: OnceLock<Option<reqwest::Client>> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .no_proxy()
                .connect_timeout(Duration::from_secs(3))
                .timeout(Duration::from_secs(5))
                .build()
                .ok()
        })
        .as_ref()
}

fn parse_probe_url(public_url: &str) -> Result<url::Url, String> {
    let trimmed = public_url.trim().trim_end_matches('/');
    let mut uri = url::Url::parse(trimmed).map_err(|_| format!("relay URL must use https: {public_url}"))?;
    if uri.scheme() != "https"
        || uri.host_str().is_none_or(str::is_empty)
        || !uri.username().is_empty()
        || uri.password().is_some()
        || uri.query().is_some()
        || uri.fragment().is_some()
    {
        return Err(format!("relay URL must use https: {public_url}"));
    }
    let path = format!("{}/health", uri.path().trim_end_matches('/'));
    uri.set_path(&path);
    Ok(uri)
}

/// Unauthenticated GET `<public_url>/health` over HTTPS only: `None` when it answered 204, otherwise what went wrong.
pub fn http_probe(public_url: &str) -> Probe {
    let uri = match parse_probe_url(public_url) {
        Ok(u) => u,
        Err(message) => {
            return Arc::new(move || {
                let m = message.clone();
                Box::pin(async move { Some(m) })
            });
        }
    };
    probe_uri(uri)
}

fn probe_uri(uri: url::Url) -> Probe {
    Arc::new(move || {
        let uri = uri.clone();
        Box::pin(async move {
            let Some(client) = probe_client() else { return Some("no HTTP client".to_string()) };
            match client.get(uri.clone()).send().await {
                Ok(res) if res.status().as_u16() == 204 => None,
                Ok(res) => Some(format!("{} from {}", res.status().as_u16(), uri.host_str().unwrap_or(""))),
                Err(e) => Some(std::error::Error::source(&e).map(|s| s.to_string()).unwrap_or_else(|| e.to_string())),
            }
        })
    })
}

/// The real child: Windows' bundled ssh with no console window, stderr kept (last lines) for the reason when it
/// exits, in a kill-on-close job so it never outlives this process.
pub fn start_ssh(args: &[String]) -> Result<Arc<dyn RelayChild>, String> {
    SshChild::start(&ssh_exe(), args).map(|c| c as Arc<dyn RelayChild>)
}

struct SshChild {
    exit: watch::Receiver<Option<i32>>,
    stderr: Arc<Mutex<VecDeque<String>>>,
    kill: Arc<tokio::sync::Notify>,
    #[cfg(windows)]
    job: Mutex<Option<sd_host::child_job::ChildJob>>,
    _stdin: Mutex<Option<tokio::process::ChildStdin>>,
}

impl SshChild {
    fn start(exe: &Path, args: &[String]) -> Result<Arc<Self>, String> {
        let mut command = tokio::process::Command::new(exe);
        command
            .args(args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .current_dir(crate::paths::user_home())
            .kill_on_drop(true);
        #[cfg(windows)]
        command.creation_flags(CREATE_NO_WINDOW);
        let mut child = command.spawn().map_err(|e| e.to_string())?;

        #[cfg(windows)]
        let job = {
            use windows::Win32::Foundation::HANDLE;
            let job = sd_host::child_job::ChildJob::create_kill_on_close();
            match (job, child.raw_handle()) {
                (Some(job), Some(handle)) if job.assign_process(HANDLE(handle)) => Some(job),
                _ => None,
            }
        };

        let stderr = Arc::new(Mutex::new(VecDeque::new()));
        if let Some(pipe) = child.stderr.take() {
            let lines = stderr.clone();
            tokio::spawn(async move {
                use tokio::io::AsyncBufReadExt;
                let mut reader = tokio::io::BufReader::new(pipe).lines();
                while let Ok(Some(line)) = reader.next_line().await {
                    let mut q = lines.lock().unwrap_or_else(|e| e.into_inner());
                    q.push_back(line);
                    while q.len() > STDERR_LINES {
                        q.pop_front();
                    }
                }
            });
        }
        let stdin = child.stdin.take();
        let (exit_tx, exit_rx) = watch::channel(None);
        let kill = Arc::new(tokio::sync::Notify::new());
        let me = Arc::new(Self {
            exit: exit_rx,
            stderr,
            kill: kill.clone(),
            #[cfg(windows)]
            job: Mutex::new(job),
            _stdin: Mutex::new(stdin),
        });
        let weak = Arc::downgrade(&me);
        tokio::spawn(async move {
            let status = tokio::select! {
                s = child.wait() => s,
                _ = kill.notified() => {
                    let _ = child.start_kill();
                    child.wait().await
                }
            };
            let code = status.ok().and_then(|s| s.code()).unwrap_or(-1);
            if let Some(me) = weak.upgrade() {
                me.release_job();
            }
            exit_tx.send_replace(Some(code));
        });
        Ok(me)
    }

    fn release_job(&self) {
        #[cfg(windows)]
        drop(self.job.lock().unwrap_or_else(|e| e.into_inner()).take());
    }
}

impl RelayChild for SshChild {
    fn exited(&self) -> BoxFuture<'_, i32> {
        let mut rx = self.exit.clone();
        Box::pin(async move {
            match rx.wait_for(Option::is_some).await {
                Ok(v) => v.unwrap_or(-1),
                Err(_) => -1,
            }
        })
    }

    fn has_exited(&self) -> bool {
        self.exit.borrow().is_some()
    }

    fn stderr_tail(&self) -> String {
        self.stderr.lock().unwrap_or_else(|e| e.into_inner()).iter().cloned().collect::<Vec<_>>().join("\n")
    }

    fn kill(&self) {
        self.kill.notify_one();
        self.release_job();
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use super::*;

    struct FakeChild {
        stderr: String,
        exit: watch::Sender<Option<i32>>,
        killed: AtomicBool,
    }

    impl FakeChild {
        fn new(stderr: &str, exit_now: bool) -> Arc<Self> {
            let (exit, _) = watch::channel(exit_now.then_some(255));
            Arc::new(Self { stderr: stderr.into(), exit, killed: AtomicBool::new(false) })
        }

        fn killed(&self) -> bool {
            self.killed.load(Ordering::SeqCst)
        }
    }

    impl RelayChild for FakeChild {
        fn exited(&self) -> BoxFuture<'_, i32> {
            let mut rx = self.exit.subscribe();
            Box::pin(async move { rx.wait_for(Option::is_some).await.map(|v| v.unwrap_or(-1)).unwrap_or(-1) })
        }
        fn has_exited(&self) -> bool {
            self.exit.borrow().is_some()
        }
        fn stderr_tail(&self) -> String {
            self.stderr.clone()
        }
        fn kill(&self) {
            self.killed.store(true, Ordering::SeqCst);
            self.exit.send_replace(Some(-1));
        }
    }

    struct Rig {
        dir: tempfile::TempDir,
        statuses: Arc<Mutex<Vec<RelayStatus>>>,
        starts: Arc<Mutex<Vec<Vec<String>>>>,
    }

    impl Rig {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join(KEY_FILE_NAME), "").unwrap();
            std::fs::write(dir.path().join(KNOWN_HOSTS_FILE_NAME), "[0a.gg]:2222 ssh-ed25519 AAAA\n").unwrap();
            Self { dir, statuses: Default::default(), starts: Default::default() }
        }

        fn tunnel(&self, start: impl Fn() -> Arc<dyn RelayChild> + Send + Sync + 'static, probe: Option<Probe>) -> RelayTunnel {
            let starts = self.starts.clone();
            let statuses = self.statuses.clone();
            RelayTunnel::new(
                RelaySettings::default(),
                7420,
                self.dir.path(),
                Arc::new(move |args: &[String]| {
                    starts.lock().unwrap().push(args.to_vec());
                    Ok(start())
                }),
                probe.unwrap_or_else(|| Arc::new(|| Box::pin(async { None }))),
                Arc::new(move |s| statuses.lock().unwrap().push(s)),
            )
        }

        fn last(&self) -> RelayStatus {
            self.statuses.lock().unwrap().last().cloned().unwrap_or_default()
        }

        fn starts(&self) -> usize {
            self.starts.lock().unwrap().len()
        }

        async fn until(&self, cond: impl Fn(&Self) -> bool) {
            let deadline = Instant::now() + Duration::from_secs(3);
            while !cond(self) && Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            assert!(cond(self), "condition not met in time");
        }
    }

    fn fixed_probe(trouble: Arc<Mutex<Option<String>>>, count: Option<Arc<AtomicUsize>>) -> Probe {
        Arc::new(move || {
            if let Some(c) = &count {
                c.fetch_add(1, Ordering::SeqCst);
            }
            let t = trouble.lock().unwrap().clone();
            Box::pin(async move { t })
        })
    }

    #[test]
    fn arguments_match_the_spec() {
        let args = arguments(&RelaySettings::default(), 7420, Path::new(r"C:\d"));
        let expected = [
            "-F", "none", "-N", "-T", "-C", "-o", "BatchMode=yes", "-o", "IdentitiesOnly=yes", "-o", "ExitOnForwardFailure=yes",
            "-o", "ServerAliveInterval=20", "-o", "ServerAliveCountMax=3", "-o", "StrictHostKeyChecking=yes",
            "-o", r"UserKnownHostsFile=C:\d\relay_known_hosts", "-i", r"C:\d\relay_ed25519", "-p", "2222",
            "-R", "127.0.0.1:8103:127.0.0.1:7420", "sdtunnel@0a.gg",
        ];
        assert_eq!(args, expected);
    }

    #[test]
    fn backoff_doubles_from_two_seconds_to_a_minute() {
        let secs: Vec<u64> = (0..7).map(|a| backoff(a).as_secs()).collect();
        assert_eq!(secs, [2, 4, 8, 16, 32, 60, 60]);
        assert_eq!(backoff(400).as_secs(), 60);
    }

    #[test]
    fn permission_denied_and_host_key_changes_are_terminal() {
        assert_eq!(classify("sdtunnel@0a.gg: Permission denied (publickey)."), RelayExit::Terminal);
        assert_eq!(classify("@@@ WARNING: REMOTE HOST IDENTIFICATION HAS CHANGED!"), RelayExit::Terminal);
        assert_eq!(classify("Host key verification failed."), RelayExit::Terminal);
        assert_eq!(classify("ssh: connect to host 0a.gg port 2222: Connection timed out"), RelayExit::Retry);
        assert_eq!(classify("Error: remote port forwarding failed for listen port 8103"), RelayExit::Retry);
        assert_eq!(classify(""), RelayExit::Retry);
    }

    #[tokio::test]
    async fn instant_exits_back_off_to_the_cap() {
        let rig = Rig::new();
        let attempts = Arc::new(Mutex::new(Vec::new()));
        let cancel = Cancel::new();
        let (a, c) = (attempts.clone(), cancel.clone());
        let tunnel = rig
            .tunnel(|| FakeChild::new("ssh: connect to host 0a.gg port 2222: Connection timed out", true), None)
            .with_backoff(Arc::new(move |n| {
                let mut a = a.lock().unwrap();
                a.push(n);
                if a.len() == 6 {
                    c.cancel();
                }
                Duration::from_millis(1)
            }));
        tunnel.run(&cancel).await;
        assert_eq!(*attempts.lock().unwrap(), [0, 1, 2, 3, 4, 5]);
        assert_eq!(rig.starts(), 6);
        let statuses = rig.statuses.lock().unwrap().clone();
        assert_eq!((statuses[0].state.as_str(), statuses[1].state.as_str()), ("connecting", "down"));
        assert!(statuses[1].reason.as_deref().unwrap().contains("Connection timed out"));
    }

    #[tokio::test]
    async fn a_terminal_exit_stops_the_loop() {
        let rig = Rig::new();
        let tunnel = rig.tunnel(|| FakeChild::new("sdtunnel@0a.gg: Permission denied (publickey).", true), None);
        tokio::time::timeout(Duration::from_secs(5), tunnel.run(&Cancel::new())).await.unwrap();
        assert_eq!(rig.starts(), 1);
        assert_eq!(rig.last().state, "down");
        assert!(rig.last().reason.unwrap().contains("Permission denied"));
    }

    #[tokio::test]
    async fn a_failed_probe_reports_down_without_restarting_the_tunnel() {
        let rig = Rig::new();
        let trouble = Arc::new(Mutex::new(Some("503 from caddy".to_string())));
        let child = FakeChild::new("", false);
        let c2 = child.clone();
        let tunnel = Arc::new(
            rig.tunnel(move || c2.clone() as Arc<dyn RelayChild>, Some(fixed_probe(trouble.clone(), None)))
                .with_probe_every(Duration::from_millis(10))
                .with_max_probe_failures(100),
        );
        let cancel = Cancel::new();
        let (t, c) = (tunnel.clone(), cancel.clone());
        let run = tokio::spawn(async move { t.run(&c).await });
        rig.until(|r| r.last().state == "down" && r.last().reason.as_deref() == Some("503 from caddy")).await;
        assert_eq!(rig.starts(), 1);
        *trouble.lock().unwrap() = None;
        rig.until(|r| r.last().state == "connected").await;
        assert!(rig.last().connected_since_utc.is_some());
        assert!(rig.last().last_probe_utc.is_some());
        assert_eq!(rig.starts(), 1);
        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(5), run).await.unwrap().unwrap();
        assert!(!child.has_exited() || child.killed());
    }

    #[tokio::test]
    async fn a_missing_key_file_is_terminal_before_any_child() {
        let rig = Rig::new();
        std::fs::remove_file(rig.dir.path().join(KEY_FILE_NAME)).unwrap();
        let tunnel = rig.tunnel(|| FakeChild::new("", false), None);
        tokio::time::timeout(Duration::from_secs(5), tunnel.run(&Cancel::new())).await.unwrap();
        assert_eq!(rig.starts(), 0);
        assert_eq!((rig.last().state.as_str(), rig.last().reason.as_deref()), ("down", Some("no key file")));
    }

    #[tokio::test]
    async fn a_missing_known_hosts_file_is_terminal_before_any_child() {
        let rig = Rig::new();
        std::fs::remove_file(rig.dir.path().join(KNOWN_HOSTS_FILE_NAME)).unwrap();
        let tunnel = rig.tunnel(|| FakeChild::new("", false), None);
        tokio::time::timeout(Duration::from_secs(5), tunnel.run(&Cancel::new())).await.unwrap();
        assert_eq!(rig.starts(), 0);
        assert_eq!((rig.last().state.as_str(), rig.last().reason.as_deref()), ("down", Some("no known_hosts file")));
    }

    #[tokio::test]
    async fn repeated_probe_failures_kill_and_restart_the_tunnel() {
        let rig = Rig::new();
        let first = FakeChild::new("", false);
        let second = FakeChild::new("", false);
        let children = Arc::new(Mutex::new(VecDeque::from([first.clone(), second.clone()])));
        let trouble = Arc::new(Mutex::new(Some("502 from caddy".to_string())));
        let tunnel = Arc::new(
            rig.tunnel(
                move || children.lock().unwrap().pop_front().unwrap_or_else(|| FakeChild::new("", false)) as Arc<dyn RelayChild>,
                Some(fixed_probe(trouble.clone(), None)),
            )
            .with_backoff(Arc::new(|_| Duration::from_millis(5)))
            .with_probe_every(Duration::from_millis(10))
            .with_retry_every(Duration::from_millis(10))
            .with_max_probe_failures(3),
        );
        let cancel = Cancel::new();
        let (t, c) = (tunnel.clone(), cancel.clone());
        let run = tokio::spawn(async move { t.run(&c).await });
        rig.until(|r| r.starts() >= 2).await;
        assert!(first.killed());
        *trouble.lock().unwrap() = None;
        rig.until(|r| r.last().state == "connected").await;
        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(5), run).await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn cancelling_kills_the_child() {
        let rig = Rig::new();
        let child = FakeChild::new("", false);
        let c2 = child.clone();
        let tunnel = Arc::new(rig.tunnel(move || c2.clone() as Arc<dyn RelayChild>, None).with_probe_every(Duration::from_millis(10)));
        let cancel = Cancel::new();
        let (t, c) = (tunnel.clone(), cancel.clone());
        let run = tokio::spawn(async move { t.run(&c).await });
        rig.until(|r| r.last().state == "connected").await;
        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(5), run).await.unwrap().unwrap();
        assert!(child.killed());
        assert_eq!((rig.last().state.as_str(), rig.last().reason.as_deref()), ("down", Some("stopped")));
    }

    #[tokio::test]
    async fn a_long_lived_child_resets_the_backoff() {
        let rig = Rig::new();
        let attempts = Arc::new(Mutex::new(Vec::new()));
        let children = Arc::new(Mutex::new(VecDeque::from([
            FakeChild::new("timed out", true),
            FakeChild::new("timed out", true),
            FakeChild::new("", false),
        ])));
        let a = attempts.clone();
        let tunnel = Arc::new(
            rig.tunnel(move || children.lock().unwrap().pop_front().unwrap() as Arc<dyn RelayChild>, None)
                .with_backoff(Arc::new(move |n| {
                    a.lock().unwrap().push(n);
                    Duration::from_millis(1)
                }))
                .with_probe_every(Duration::from_millis(10)),
        );
        let cancel = Cancel::new();
        let (t, c) = (tunnel.clone(), cancel.clone());
        let run = tokio::spawn(async move { t.run(&c).await });
        rig.until(|r| r.starts() == 3).await;
        assert_eq!(*attempts.lock().unwrap(), [0, 1]);
        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(5), run).await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn the_path_is_asked_again_soon_until_it_answers_once_then_at_the_slow_cadence() {
        let rig = Rig::new();
        let probes = Arc::new(AtomicUsize::new(0));
        let trouble = Arc::new(Mutex::new(Some("503 from caddy".to_string())));
        let child = FakeChild::new("", false);
        let tunnel = Arc::new(
            rig.tunnel(move || child.clone() as Arc<dyn RelayChild>, Some(fixed_probe(trouble.clone(), Some(probes.clone()))))
                .with_probe_every(Duration::from_secs(10))
                .with_retry_every(Duration::from_millis(20))
                .with_max_probe_failures(100),
        );
        let cancel = Cancel::new();
        let (t, c) = (tunnel.clone(), cancel.clone());
        let run = tokio::spawn(async move { t.run(&c).await });
        rig.until(|_| probes.load(Ordering::SeqCst) >= 4).await;
        *trouble.lock().unwrap() = None;
        rig.until(|r| r.last().state == "connected").await;
        let at_connect = probes.load(Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(probes.load(Ordering::SeqCst), at_connect);
        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(5), run).await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn a_bad_or_non_https_public_url_is_a_probe_failure_not_an_error() {
        assert!(http_probe("sessiondeck.0a.gg")().await.unwrap().contains("sessiondeck.0a.gg"));
        assert!(http_probe("http://sessiondeck.0a.gg")().await.unwrap().contains("must use https"));
        assert!(http_probe("ftp://x")().await.unwrap().contains("must use https"));
        assert!(http_probe("https://user:pass@sessiondeck.0a.gg")().await.unwrap().contains("must use https"));
        assert!(http_probe("https://")().await.unwrap().contains("must use https"));
        assert!(http_probe("https:")().await.unwrap().contains("must use https"));
        assert!(http_probe("https://sessiondeck.0a.gg?q=1")().await.unwrap().contains("must use https"));
        assert!(http_probe("https://sessiondeck.0a.gg#frag")().await.unwrap().contains("must use https"));

        let rig = Rig::new();
        let bad = RelaySettings { public_url: "http://sessiondeck.0a.gg".into(), ..RelaySettings::default() };
        let starts = rig.starts.clone();
        let statuses = rig.statuses.clone();
        let tunnel = RelayTunnel::new(
            bad,
            7420,
            rig.dir.path(),
            Arc::new(move |args: &[String]| {
                starts.lock().unwrap().push(args.to_vec());
                Ok(FakeChild::new("", false))
            }),
            Arc::new(|| Box::pin(async { None })),
            Arc::new(move |s| statuses.lock().unwrap().push(s)),
        );
        tokio::time::timeout(Duration::from_secs(5), tunnel.run(&Cancel::new())).await.unwrap();
        assert_eq!(rig.starts(), 0);
        assert_eq!(rig.last().state, "down");
        assert!(rig.last().reason.unwrap().contains("must use https"));
    }

    #[tokio::test]
    async fn the_probe_asks_health_without_auth_never_follows_redirects_and_only_204_is_up() {
        use crate::mini_http;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let redirect_target = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let redirect_port = redirect_target.local_addr().unwrap().port();
        let target_hit = Arc::new(AtomicBool::new(false));
        let hit = target_hit.clone();
        tokio::spawn(async move {
            if let Ok((mut tcp, _)) = redirect_target.accept().await {
                hit.store(true, Ordering::SeqCst);
                let _ = mini_http::write_status(&mut tcp, 204, "No Content", "").await;
            }
        });
        let seen = Arc::new(Mutex::new(Vec::new()));
        let s = seen.clone();
        tokio::spawn(async move {
            for (status, extra) in [
                (204u16, String::new()),
                (503, String::new()),
                (308, format!("Location: http://127.0.0.1:{redirect_port}/health\r\n")),
            ] {
                let (mut tcp, _) = listener.accept().await.unwrap();
                let r = mini_http::read_request(&mut tcp).await.unwrap();
                s.lock().unwrap().push((r.path.clone(), r.header("Authorization").to_string()));
                mini_http::write_status(&mut tcp, status, "X", &extra).await.unwrap();
            }
        });
        let probe = probe_uri(url::Url::parse(&format!("http://127.0.0.1:{port}/health")).unwrap());
        assert_eq!(probe().await, None);
        assert_eq!(probe().await.as_deref(), Some("503 from 127.0.0.1"));
        assert_eq!(probe().await.as_deref(), Some("308 from 127.0.0.1"));
        assert_eq!(seen.lock().unwrap()[0], ("/health".to_string(), String::new()));
        assert!(!target_hit.load(Ordering::SeqCst));
    }

    #[test]
    fn status_round_trips_through_relay_json_in_pascal_case() {
        let dir = tempfile::tempdir().unwrap();
        let status = RelayStatus {
            state: "connected".into(),
            reason: None,
            connected_since_utc: Some("2026-10-30T21:00:00Z".into()),
            last_probe_utc: Some("2026-10-30T21:05:00Z".into()),
        };
        assert!(write_status(dir.path(), &status));
        assert_eq!(read_status(dir.path()), Some(status));
        let text = std::fs::read_to_string(status_path(dir.path())).unwrap();
        assert!(text.contains("\"State\": \"connected\""), "{text}");
        assert!(text.contains("\"ConnectedSinceUtc\""));
        assert_eq!(read_status(&dir.path().join("nowhere")), None);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn the_real_child_runs_hidden_reports_its_stderr_and_dies_when_killed() {
        let cmd = std::env::var_os("ComSpec").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(r"C:\Windows\System32\cmd.exe"));
        let quick = SshChild::start(&cmd, &["/d".into(), "/c".into(), "echo boom 1>&2 & exit 3".into()]).unwrap();
        assert_eq!(tokio::time::timeout(Duration::from_secs(10), quick.exited()).await.unwrap(), 3);
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(quick.stderr_tail().contains("boom"));

        let long = SshChild::start(&cmd, &["/d".into(), "/q".into(), "/k".into()]).unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!long.has_exited());
        long.kill();
        tokio::time::timeout(Duration::from_secs(10), long.exited()).await.unwrap();
        assert!(long.has_exited());
    }
}
