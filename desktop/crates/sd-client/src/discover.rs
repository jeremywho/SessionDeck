//! Finding the running daemon through `gateway.json`, and starting one when none answers.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use sd_protocol::GatewayRecord;

use crate::error::{ClientError, Result};

pub const GATEWAY_FILE: &str = "gateway.json";
pub const BACKEND_EXE: &str = "SessionDeck.exe";
pub const HEALTH_TIMEOUT: Duration = Duration::from_millis(1500);
pub const DAEMON_START_TIMEOUT: Duration = Duration::from_secs(10);
pub const REPLACE_QUIT_WAIT: Duration = Duration::from_secs(5);
const START_POLL: Duration = Duration::from_millis(200);
const QUIT_POLL: Duration = Duration::from_millis(100);
const DOTNET_UNIX_EPOCH_TICKS: i64 = 621_355_968_000_000_000;
const TICKS_PER_SECOND: i64 = 10_000_000;
/// Windows retries a refused connect for about two seconds; on loopback a listener accepts at once, so a connect
/// still pending after this means nothing is listening.
const LOOPBACK_CONNECT: Duration = Duration::from_millis(300);

/// `SD_DATA_DIR` when set and non-empty, else `%APPDATA%\SessionDeck` (as `Settings.DataDir`).
pub fn resolve_data_dir() -> Result<PathBuf> {
    data_dir_from(std::env::var_os("SD_DATA_DIR"), std::env::var_os("APPDATA"))
        .ok_or_else(|| ClientError::DaemonUnavailable("neither SD_DATA_DIR nor APPDATA is set".into()))
}

/// [`resolve_data_dir`] over explicit values, so it can be tested without touching the process environment.
pub fn data_dir_from(sd_data_dir: Option<OsString>, appdata: Option<OsString>) -> Option<PathBuf> {
    match sd_data_dir.filter(|d| !d.is_empty()) {
        Some(dir) => Some(PathBuf::from(dir)),
        None => default_data_dir_from(appdata),
    }
}

fn default_data_dir_from(appdata: Option<OsString>) -> Option<PathBuf> {
    appdata.filter(|d| !d.is_empty()).map(|d| PathBuf::from(d).join("SessionDeck"))
}

/// Reads `<data_dir>\gateway.json`. `Ok(None)` when there is no such file.
pub fn read_gateway_record(data_dir: &Path) -> Result<Option<GatewayRecord>> {
    let bytes = match std::fs::read(data_dir.join(GATEWAY_FILE)) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let text = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes);
    Ok(Some(serde_json::from_slice(text)?))
}

/// Where the daemon's loopback admin listener is, and the token it wants.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DaemonEndpoint {
    pub port: u16,
    pub admin_token: String,
    pub pid: u32,
}

impl DaemonEndpoint {
    /// The admin listener a record names: `DesktopPort` when set, else `Port`. `None` when it names neither.
    pub fn from_record(record: &GatewayRecord) -> Option<Self> {
        let port = record.admin_port();
        if port == 0 || record.admin_token.is_empty() {
            return None;
        }
        Some(Self { port, admin_token: record.admin_token.clone(), pid: u32::try_from(record.pid).unwrap_or(0) })
    }

    pub fn http_base(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }
}

/// `GET /health` answered `204` within [`HEALTH_TIMEOUT`].
pub async fn probe_health(endpoint: &DaemonEndpoint) -> bool {
    let Ok(client) = reqwest::Client::builder().no_proxy().timeout(HEALTH_TIMEOUT).build() else {
        return false;
    };
    match client.get(format!("{}/health", endpoint.http_base())).send().await {
        Ok(response) => response.status() == reqwest::StatusCode::NO_CONTENT,
        Err(_) => false,
    }
}

/// `POST /admin/quit` with the admin token, waiting at most `timeout`. True when the daemon said `204`.
pub async fn request_quit(endpoint: &DaemonEndpoint, timeout: Duration) -> bool {
    let Ok(client) = reqwest::Client::builder().no_proxy().connect_timeout(LOOPBACK_CONNECT).timeout(timeout).build() else {
        return false;
    };
    let request = client.post(format!("{}/admin/quit", endpoint.http_base())).header(crate::rest::ADMIN_TOKEN_HEADER, &endpoint.admin_token);
    match request.send().await {
        Ok(response) => response.status() == reqwest::StatusCode::NO_CONTENT,
        Err(_) => false,
    }
}

/// Asks the daemon `gateway.json` names to quit, then waits up to `wait` for its `/health` to stop answering. Each
/// step is bounded by `wait`. Best effort: no record, or a daemon already down, is a daemon stopped. Only the daemon
/// is asked; the `--host` processes it started are processes of their own and keep running. True when nothing
/// answers `/health` at the end.
pub async fn stop_daemon(data_dir: &Path, wait: Duration) -> bool {
    let Some(endpoint) = read_gateway_record(data_dir).ok().flatten().as_ref().and_then(DaemonEndpoint::from_record) else {
        return true;
    };
    request_quit(&endpoint, wait).await;
    let Ok(client) = reqwest::Client::builder().no_proxy().connect_timeout(LOOPBACK_CONNECT).timeout(HEALTH_TIMEOUT).build() else {
        return false;
    };
    let health = format!("{}/health", endpoint.http_base());
    let gone = async {
        while client.get(&health).send().await.is_ok_and(|r| r.status() == reqwest::StatusCode::NO_CONTENT) {
            tokio::time::sleep(QUIT_POLL).await;
        }
    };
    tokio::time::timeout(wait, gone).await.is_ok()
}

/// The endpoint `gateway.json` names, if the daemon there answers `/health`. An unreadable or half-written
/// record counts as none.
pub async fn live_endpoint(data_dir: &Path) -> Option<DaemonEndpoint> {
    let record = read_gateway_record(data_dir).ok().flatten()?;
    let endpoint = DaemonEndpoint::from_record(&record)?;
    probe_health(&endpoint).await.then_some(endpoint)
}

/// Where to look for the backend, in order: the hint, `SessionDeck.exe` beside this program, the installed copy.
pub fn backend_exe_candidates(hint: Option<&Path>) -> Vec<PathBuf> {
    candidates_from(hint, std::env::current_exe().ok(), std::env::var_os("LOCALAPPDATA"))
}

/// [`backend_exe_candidates`] over explicit values.
pub fn candidates_from(hint: Option<&Path>, current_exe: Option<PathBuf>, local_app_data: Option<OsString>) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(hint) = hint {
        out.push(hint.to_path_buf());
    }
    if let Some(current) = current_exe
        && let Some(dir) = current.parent()
    {
        let sibling = dir.join(BACKEND_EXE);
        // Never ourselves: once this binary is promoted to SessionDeck.exe, `--daemon` on it is not the C# daemon.
        if !same_path(&sibling, &current) {
            out.push(sibling);
        }
    }
    if let Some(local) = local_app_data.filter(|d| !d.is_empty()) {
        out.push(PathBuf::from(local).join("Programs").join("SessionDeck").join(BACKEND_EXE));
    }
    out
}

pub fn locate_backend_exe(hint: Option<&Path>) -> Option<PathBuf> {
    backend_exe_candidates(hint).into_iter().find(|p| p.is_file())
}

fn same_path(a: &Path, b: &Path) -> bool {
    a.as_os_str().to_string_lossy().eq_ignore_ascii_case(&b.as_os_str().to_string_lossy())
}

fn dotnet_ticks(time: std::time::SystemTime) -> i64 {
    match time.duration_since(std::time::UNIX_EPOCH) {
        Ok(d) => DOTNET_UNIX_EPOCH_TICKS + d.as_secs() as i64 * TICKS_PER_SECOND + (d.subsec_nanos() / 100) as i64,
        Err(_) => DOTNET_UNIX_EPOCH_TICKS,
    }
}

pub fn staged_exe_path(src_exe: &Path, data_dir: &Path) -> Result<PathBuf> {
    let modified = std::fs::metadata(src_exe)?.modified()?;
    let stamp = dotnet_ticks(modified).to_string();
    let file = src_exe
        .file_name()
        .ok_or_else(|| ClientError::DaemonUnavailable(format!("{} has no file name", src_exe.display())))?;
    Ok(data_dir.join("host-bin").join(&stamp).join(file))
}

/// Copies `src_exe` into `<data_dir>\host-bin\<write ticks>\<name>` so the running daemon never pins
/// the installed `SessionDeck.exe` open across updates, matching `HostManager.HostExe`.
pub fn stage_daemon_exe(src_exe: &Path, data_dir: &Path) -> Result<PathBuf> {
    let exe = staged_exe_path(src_exe, data_dir)?;
    if exe.is_file() {
        return Ok(exe);
    }
    let dst = exe.parent().ok_or_else(|| ClientError::DaemonUnavailable("invalid staged path".into()))?;
    let root = dst.parent().ok_or_else(|| ClientError::DaemonUnavailable("invalid host-bin root".into()))?;
    let stamp = dst.file_name().and_then(|s| s.to_str()).unwrap_or("0");
    let file = exe.file_name().ok_or_else(|| ClientError::DaemonUnavailable("invalid staged file".into()))?;
    std::fs::create_dir_all(root)?;
    let tmp = root.join(format!("{stamp}.{}.tmp", std::process::id()));
    if tmp.exists() {
        let _ = std::fs::remove_dir_all(&tmp);
    }
    std::fs::create_dir_all(&tmp)?;
    std::fs::copy(src_exe, tmp.join(file))?;
    match std::fs::rename(&tmp, dst) {
        Ok(()) => Ok(exe),
        Err(_) if exe.is_file() => {
            let _ = std::fs::remove_dir_all(&tmp);
            Ok(exe)
        }
        Err(e) => {
            let _ = std::fs::remove_dir_all(&tmp);
            Err(e.into())
        }
    }
}

/// True when `gateway.json` names a daemon running from a different path than the staged copy of
/// the current backend exe.
pub fn is_live_daemon_stale(data_dir: &Path, backend_exe_hint: Option<&Path>) -> bool {
    let Some(src) = locate_backend_exe(backend_exe_hint) else {
        return false;
    };
    let Ok(expected) = staged_exe_path(&src, data_dir) else {
        return false;
    };
    let Ok(Some(record)) = read_gateway_record(data_dir) else {
        return false;
    };
    should_replace_daemon(&record, &expected)
}

/// True when the recorded daemon is running from a different binary path than `target_exe`.
pub fn should_replace_daemon(record: &GatewayRecord, target_exe: &Path) -> bool {
    let full = |p: &Path| std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf()).to_string_lossy().to_lowercase();
    full(Path::new(&record.exe)) != full(target_exe)
}

/// Variables a running Claude or Codex session stamps on its children (`HostManager.InheritedSessionMarkers`).
/// The daemon's hosts would inherit them and their CLIs would believe they were nested.
pub fn is_session_marker(name: &OsStr) -> bool {
    let name = name.to_string_lossy().to_ascii_uppercase();
    matches!(name.as_str(), "CLAUDECODE" | "CLAUDE_PID" | "CLAUDE_EFFORT" | "CLAUDE_PLUGIN_DATA" | "CODEX_THREAD_ID")
        || name.starts_with("CLAUDE_CODE_")
}

/// Starts `<exe> --daemon` with no window and no stdio, from the user profile, and returns its pid.
pub fn spawn_daemon(exe: &Path, data_dir: &Path) -> Result<u32> {
    let mut cmd = Command::new(exe);
    cmd.arg("--daemon").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    if let Some(home) = std::env::var_os("USERPROFILE").filter(|h| !h.is_empty()) {
        cmd.current_dir(home);
    }
    for (name, _) in std::env::vars_os() {
        if is_session_marker(&name) {
            cmd.env_remove(name);
        }
    }
    // The daemon's instance mutex is keyed on SD_DATA_DIR being set at all, so it is set only for a
    // non-default folder; for the default one a daemon started here must share the deck's mutex.
    let default_dir = default_data_dir_from(std::env::var_os("APPDATA"));
    if default_dir.as_deref().is_some_and(|d| same_path(d, data_dir)) {
        cmd.env_remove("SD_DATA_DIR");
    } else {
        cmd.env("SD_DATA_DIR", data_dir);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP);
    }
    let child = cmd.spawn()?;
    Ok(child.id())
}

/// The live daemon for `data_dir`, starting a `host-bin`-staged copy when `gateway.json` is missing
/// or names a daemon that does not answer, and replacing one running from an older binary.
pub async fn ensure_daemon(data_dir: &Path, backend_exe_hint: Option<&Path>) -> Result<DaemonEndpoint> {
    let candidates: Vec<PathBuf> = match locate_backend_exe(backend_exe_hint) {
        Some(exe) => vec![stage_daemon_exe(&exe, data_dir).unwrap_or(exe)],
        None => backend_exe_candidates(backend_exe_hint),
    };
    ensure_daemon_with(data_dir, &candidates, DAEMON_START_TIMEOUT, spawn_daemon).await
}

/// [`ensure_daemon`] with the candidate list, the wait and the way to start the daemon given.
pub async fn ensure_daemon_with<F>(data_dir: &Path, candidates: &[PathBuf], timeout: Duration, spawn: F) -> Result<DaemonEndpoint>
where
    F: FnOnce(&Path, &Path) -> Result<u32>,
{
    let target = candidates.iter().find(|p| p.is_file());
    let mut replaced_pid = None;
    if let Some(record) = read_gateway_record(data_dir).ok().flatten()
        && let Some(endpoint) = DaemonEndpoint::from_record(&record)
        && probe_health(&endpoint).await
    {
        match target {
            Some(exe) if should_replace_daemon(&record, exe) => {
                replaced_pid = Some(endpoint.pid);
                let _ = stop_daemon(data_dir, REPLACE_QUIT_WAIT).await;
            }
            _ => return Ok(endpoint),
        }
    }
    let Some(exe) = target else {
        let looked: Vec<String> = candidates.iter().map(|p| p.display().to_string()).collect();
        return Err(ClientError::DaemonUnavailable(format!("no {BACKEND_EXE} found (looked at: {})", looked.join(", "))));
    };
    spawn(exe, data_dir)?;
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(record) = read_gateway_record(data_dir).ok().flatten()
            && let Some(endpoint) = DaemonEndpoint::from_record(&record)
            && replaced_pid.is_none_or(|old| endpoint.pid != old || !should_replace_daemon(&record, exe))
            && probe_health(&endpoint).await
        {
            return Ok(endpoint);
        }
        if Instant::now() >= deadline {
            if replaced_pid.is_none()
                && let Some(endpoint) = live_endpoint(data_dir).await
            {
                return Ok(endpoint);
            }
            return Err(ClientError::DaemonUnavailable(format!(
                "{} --daemon did not answer /health within {} ms",
                exe.display(),
                timeout.as_millis()
            )));
        }
        tokio::time::sleep(START_POLL).await;
    }
}
