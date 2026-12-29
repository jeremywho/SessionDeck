//! The gateway as a process (`Gateway/GatewayProcess.cs`): `SessionDeck.exe --gateway` (or `--daemon`) runs
//! from a stamped copy like a host, so an app update never finds its exe in use. The deck starts one when
//! none is alive and replaces one that runs an older copy; the gateway outlives the deck window.
//! `gateway.json` beside the settings says where it listens and with which admin token.

use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use chrono::Utc;
use sd_host::HostRecord;
use sd_host::liveness;
use sd_protocol::{GatewayRecord, RelayStatus, Settings};
use tokio::task::JoinHandle;

use crate::agy_scanner;
use crate::atomic_file;
use crate::claude_profiles;
use crate::codex_scanner;
use crate::daemon_backend::{self, Daemon, HostCommands, ServerSetup};
use crate::desktop_handlers::{ApplyGateway, DesktopContextOptions};
use crate::desktop_state::DesktopState;
use crate::device_store::DeviceStore;
use crate::gateway_server::GatewayServer;
use crate::host_manager;
use crate::machine_load::MachineLoadMonitor;
use crate::mini_http::Cancel;
use crate::native;
use crate::orphan_restore::{self, Exclusive};
use crate::paths;
use crate::phone_end_store::{self, PhoneEndStore};
use crate::phone_page;
use crate::phone_read_store::{self, PhoneReadStore};
use crate::relay_tunnel::{self, Publish, RelayTunnel};
use crate::session_registry::SessionRegistry;
use crate::session_scanner;
use crate::session_starter;
use crate::settings_io;
use crate::shutdown_freeze::ShutdownFreeze;
use crate::types::{SavedSession, StartRequest};

pub fn record_path() -> PathBuf {
    paths::gateway_record_path()
}

pub fn log(line: &str) {
    paths::log_gateway(line);
}

// ---------------- the record ----------------

pub fn read_record() -> Option<GatewayRecord> {
    read_record_from(&record_path())
}

/// `None` for a missing or damaged record.
pub fn read_record_from(path: &Path) -> Option<GatewayRecord> {
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(text.trim_start_matches('\u{feff}')).ok()
}

pub fn write_record(r: &GatewayRecord) -> bool {
    write_record_to(&record_path(), r)
}

pub fn write_record_to(path: &Path, r: &GatewayRecord) -> bool {
    serde_json::to_string_pretty(r).is_ok_and(|json| atomic_file::write(path, &json))
}

/// This process as the record names it.
pub fn own_record(mobile_port: u16, desktop_port: u16, admin_token: &str) -> GatewayRecord {
    let pid = std::process::id();
    GatewayRecord {
        pid: i32::try_from(pid).unwrap_or(0),
        start_ticks: native::process_start_ticks(pid).unwrap_or(0),
        port: mobile_port,
        exe: std::env::current_exe().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default(),
        admin_token: admin_token.to_string(),
        desktop_port,
    }
}

/// The recorded process still runs and is the one that wrote the record (a reused pid has another start time).
pub fn is_alive(r: &GatewayRecord) -> bool {
    let Ok(pid) = u32::try_from(r.pid) else { return false };
    if pid == 0 || !native::is_process_alive(pid) {
        return false;
    }
    let name = native::name_in(&native::build_process_table(), pid);
    liveness::alive(r.start_ticks, native::process_start_ticks(pid), &name, liveness::boot_ticks_utc())
}

/// A live gateway from another copy of the exe is one an update left behind.
pub fn should_replace(r: &GatewayRecord, current_exe: &Path) -> bool {
    let full = |p: &Path| std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf()).to_string_lossy().to_lowercase();
    full(Path::new(&r.exe)) != full(current_exe)
}

/// The stamped copy a gateway runs from.
pub fn spawnable() -> Result<PathBuf, String> {
    host_manager::host_exe().map(PathBuf::from)
}

/// A gateway that is still starting holds the mutex before it writes `gateway.json`.
pub fn is_mutex_held() -> bool {
    #[cfg(windows)]
    {
        native::named_mutex_exists(&paths::gateway_mutex_name())
    }
    #[cfg(not(windows))]
    {
        false
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Kept,
    Started,
    Replaced,
}

static ENSURE_GATE: Mutex<()> = Mutex::new(());

/// Called by the deck at startup and by its watchdog: start a gateway when none runs; replace one from an older exe.
pub fn ensure_running(log_on_start: Option<&str>) -> Outcome {
    let _gate = ENSURE_GATE.lock().unwrap_or_else(|e| e.into_inner());
    match ensure_production() {
        Ok(outcome) => {
            if outcome == Outcome::Started
                && let Some(line) = log_on_start.filter(|l| !l.is_empty())
            {
                log(line);
            }
            outcome
        }
        Err(e) => {
            paths::log_error(&format!("gateway ensure-running: {e}"));
            Outcome::Kept
        }
    }
}

fn ensure_production() -> Result<Outcome, String> {
    let exe = spawnable()?;
    ensure_running_with(read_record().as_ref(), &exe, &is_alive, &is_mutex_held, &mut ask_to_quit, &mut |exe| spawn(exe).map(drop), Duration::from_secs(5))
}

/// Called when the gateway settings change: stops a live gateway and, when enabled, starts a fresh one under the
/// watchdog's gate.
pub fn restart(enabled: bool) {
    let _gate = ENSURE_GATE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(record) = read_record().filter(is_alive) {
        ask_to_quit(&record);
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && is_alive(&record) {
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    if enabled && let Err(e) = ensure_production() {
        paths::log_error(&format!("gateway restart: {e}"));
    }
}

/// The decision itself, with every outside effect handed in.
pub fn ensure_running_with(
    record: Option<&GatewayRecord>,
    exe: &Path,
    is_alive: &dyn Fn(&GatewayRecord) -> bool,
    is_mutex_held: &dyn Fn() -> bool,
    ask_to_quit: &mut dyn FnMut(&GatewayRecord),
    spawn: &mut dyn FnMut(&Path) -> Result<(), String>,
    quit_wait: Duration,
) -> Result<Outcome, String> {
    if let Some(record) = record.filter(|r| is_alive(r)) {
        if !should_replace(record, exe) {
            return Ok(Outcome::Kept);
        }
        ask_to_quit(record);
        let deadline = Instant::now() + quit_wait;
        while Instant::now() < deadline && is_alive(record) {
            std::thread::sleep(Duration::from_millis(20));
        }
        spawn(exe)?;
        return Ok(Outcome::Replaced);
    }
    if is_mutex_held() {
        return Ok(Outcome::Kept);
    }
    spawn(exe)?;
    Ok(Outcome::Started)
}

/// `POST /admin/quit` to the gateway's own listener, best effort, two seconds at most each way.
pub fn ask_to_quit(r: &GatewayRecord) {
    let port = r.admin_port();
    if port == 0 {
        return;
    }
    let address = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);
    let Ok(mut stream) = TcpStream::connect_timeout(&address, Duration::from_secs(2)) else { return };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    let request = format!(
        "POST /admin/quit HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Admin-Token: {}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        r.admin_token
    );
    if stream.write_all(request.as_bytes()).is_ok() {
        let mut answer = [0u8; 256];
        let _ = stream.read(&mut answer);
    }
}

/// `exe --gateway`, windowless, in the home folder, without the variables a session stamps on its children.
pub fn spawn(exe: &Path) -> Result<Child, String> {
    let mut command = Command::new(exe);
    command.arg("--gateway").current_dir(paths::user_home()).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    let names: Vec<String> = std::env::vars_os().filter_map(|(k, _)| k.into_string().ok()).collect();
    for marker in host_manager::inherited_session_markers(names.iter().map(String::as_str)) {
        command.env_remove(marker);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(native::CREATE_NO_WINDOW);
    }
    command.spawn().map_err(|e| format!("could not start the gateway: {e}"))
}

// ---------------- the relay and the phone side ----------------

pub type StartRelay = Arc<dyn Fn(&Settings, u16, Publish) -> Option<Arc<RelayTunnel>> + Send + Sync>;
pub type WriteRecord = Arc<dyn Fn(u16, u16) + Send + Sync>;

/// The tunnel to the VPS, when the settings turn it on and hold a key. Its status lands in `relay.json`, in the
/// log when it changes, and in `on_status`.
pub fn start_relay(settings: &Settings, gateway_port: u16, data_dir: &Path, on_status: Option<Publish>) -> Option<RelayTunnel> {
    let relay = &settings.gateway.relay;
    if !relay.enabled || relay.key.trim().is_empty() {
        log("relay off");
        return None;
    }
    let dir = data_dir.to_path_buf();
    let last = Arc::new(Mutex::new(String::new()));
    let publish: Publish = Arc::new(move |status: RelayStatus| {
        if !relay_tunnel::write_status(&dir, &status) {
            paths::log_error("relay: could not write relay.json");
        }
        let line = match &status.reason {
            None => status.state.clone(),
            Some(reason) => format!("{}: {reason}", status.state),
        };
        {
            let mut last = last.lock().unwrap_or_else(|e| e.into_inner());
            if *last != line {
                log(&format!("relay {line}"));
                *last = line;
            }
        }
        if let Some(f) = &on_status {
            f(status);
        }
    });
    Some(RelayTunnel::new(
        relay.clone(),
        gateway_port,
        data_dir,
        Arc::new(relay_tunnel::start_ssh),
        relay_tunnel::http_probe(&relay.public_url),
        publish,
    ))
}

struct RelayRun {
    relay: Arc<RelayTunnel>,
    stop: Cancel,
    task: JoinHandle<()>,
}

/// The phone side of the daemon: its listener, the relay that fronts it, and the record that says where both
/// are. Applied at startup and on every change to the gateway settings, one change at a time, never touching
/// the desktop listener.
pub struct MobileSide {
    server: Arc<GatewayServer>,
    data_dir: PathBuf,
    start_relay: StartRelay,
    write_record: WriteRecord,
    switch: tokio::sync::Mutex<Option<RelayRun>>,
    status: Arc<RwLock<Option<RelayStatus>>>,
}

impl MobileSide {
    pub fn new(server: Arc<GatewayServer>, data_dir: impl Into<PathBuf>, start_relay: StartRelay, write_record: WriteRecord) -> Arc<Self> {
        Arc::new(Self {
            server,
            data_dir: data_dir.into(),
            start_relay,
            write_record,
            switch: tokio::sync::Mutex::new(None),
            status: Arc::new(RwLock::new(None)),
        })
    }

    pub fn relay_status(&self) -> Option<RelayStatus> {
        self.status.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// A port that cannot be bound leaves phones off, logged, rather than taking the desktop listener down too.
    pub async fn apply(&self, settings: &Settings) {
        let mut run = self.switch.lock().await;
        self.stop_relay_locked(&mut run).await;
        let gateway = &settings.gateway;
        if let Err(e) = self.server.set_mobile_listener(gateway.enabled, gateway.port, &gateway.relay.key).await {
            log(&format!("listen failed on port {}: {e}", gateway.port));
        }
        let port = self.server.port();
        (self.write_record)(port, self.server.desktop_port());
        let relay_port = self.server.relay_port();
        if port == 0 || relay_port == 0 {
            return;
        }
        let (status, server) = (self.status.clone(), Arc::downgrade(&self.server));
        let publish: Publish = Arc::new(move |s: RelayStatus| {
            *status.write().unwrap_or_else(|e| e.into_inner()) = Some(s.clone());
            if let Some(server) = server.upgrade() {
                server.relay_changed(Some(&s));
            }
        });
        if let Some(relay) = (self.start_relay)(settings, relay_port, publish) {
            let stop = Cancel::new();
            let (r, c) = (relay.clone(), stop.clone());
            let task = tokio::spawn(async move { r.run(&c).await });
            *run = Some(RelayRun { relay, stop, task });
        }
    }

    pub async fn stop_relay(&self) {
        let mut run = self.switch.lock().await;
        self.stop_relay_locked(&mut run).await;
    }

    async fn stop_relay_locked(&self, run: &mut Option<RelayRun>) {
        let Some(RelayRun { relay, stop, task }) = run.take() else { return };
        stop.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(5), task).await;
        relay.kill_child();
        drop(relay);
        let _ = std::fs::remove_file(relay_tunnel::status_path(&self.data_dir));
        *self.status.write().unwrap_or_else(|e| e.into_inner()) = None;
        self.server.relay_changed(None);
    }

    /// For `DesktopContextOptions.apply_gateway`.
    pub fn applier(self: &Arc<Self>) -> ApplyGateway {
        let me = Arc::downgrade(self);
        Arc::new(move |settings: Settings| {
            let me = me.clone();
            Box::pin(async move {
                if let Some(side) = me.upgrade() {
                    side.apply(&settings).await;
                }
            })
        })
    }
}

// ---------------- what a phone may ask ----------------

fn rebuild_after(state: &Arc<DesktopState>, wait: Duration) {
    let state = Arc::downgrade(state);
    let _ = std::thread::Builder::new().name("phone-rebuild".into()).spawn(move || {
        if !wait.is_zero() {
            std::thread::sleep(wait);
        }
        if let Some(state) = state.upgrade() {
            state.rebuild(true);
        }
    });
}

/// Mark read, end and start for phones, beside the list they already read.
pub fn wire_phone(server: &GatewayServer, state: &Arc<DesktopState>, phone_read: Arc<PhoneReadStore>, phone_ended: Arc<PhoneEndStore>, data_dir: &Path) {
    let mut hooks = server.hooks();
    let refresh = Arc::downgrade(state);
    hooks.subscriber_connected = Some(Arc::new(move || {
        if let Some(s) = refresh.upgrade() {
            s.debounced_refresh();
        }
    }));
    let folders = Arc::downgrade(state);
    hooks.folders = Some(Arc::new(move || folders.upgrade().map(|s| session_starter::folders(&s.settings_snapshot())).unwrap_or_default()));
    let page_file = data_dir.join(phone_page::FILE_NAME);
    hooks.pages = Some(Arc::new(move || daemon_backend::phone_pages(&page_file)));
    hooks.lan_address = Some(Arc::new(crate::device_store::qr_payload::lan_address));

    let marked = state.clone();
    hooks.mark_read = Some(Arc::new(move |session_id: &str| {
        // Through the shared store, not the ledger: the window folds the file in, and the ledger is the window's
        // until a desktop client claims it.
        if phone_read.mark(session_id, Utc::now()) {
            rebuild_after(&marked, Duration::ZERO);
        }
        true
    }));

    let ended = state.clone();
    hooks.end_session = Some(Arc::new(move |host_id: &str| {
        let Some(host) = ended.host_by_id(host_id) else { return false };
        // Written before the host is told: the deck forgets the session even if the gateway goes away now.
        phone_ended.mark(&host.id, &host.session_id, Utc::now());
        if host.hibernated {
            host_manager::forget(&host);
        } else if !host.has_exited() {
            host_manager::kill(&host);
        }
        log(&format!("a phone ended host {}", host.id));
        rebuild_after(&ended, Duration::from_millis(1500));
        true
    }));

    let started = state.clone();
    hooks.start_session = Some(Arc::new(move |request: StartRequest| {
        let plan = match session_starter::plan(&request, &started.settings_snapshot()) {
            Ok(Some(plan)) => plan,
            Ok(None) => return None,
            Err(e) => {
                log(&format!("a phone asked for a session that cannot be started: {e}"));
                return None;
            }
        };
        match session_starter::start(&plan) {
            Ok(host) => {
                log(&format!("started {} host {} in {} for a phone", plan.provider, host.id, plan.cwd));
                rebuild_after(&started, Duration::from_millis(1500));
                Some(host.id)
            }
            Err(e) => {
                log(&format!("a phone's {} session did not start: {e}", plan.provider));
                None
            }
        }
    }));
}

// ---------------- sessions a reboot took ----------------

fn running_hosts() -> Vec<HostRecord> {
    host_manager::discover(true)
        .into_iter()
        .filter(|h| h.hibernated || (!h.has_exited() && host_manager::is_alive(h)))
        .collect()
}

fn hosted_and_children(running: &[HostRecord]) -> (Vec<String>, Vec<String>) {
    let table = native::build_process_table();
    let agy = |h: &HostRecord| {
        let pid = agy_scanner::agy_pid_under(h.child_pid, &table);
        (pid != 0).then(|| agy_scanner::conversation_for(pid))
    };
    (orphan_restore::hosted_conversations(running, &agy), orphan_restore::child_conversations(running))
}

/// The saved sessions live nowhere now: not in the scan, not held by a running host, not ended from a phone.
pub fn compute_orphaned(registry: &SessionRegistry, data_dir: &Path) -> Vec<SavedSession> {
    let saved = registry.load_all();
    if saved.is_empty() {
        return Vec::new();
    }
    // Agy has no registry of its own: a conversation is live while a host of this app still runs it.
    let running = running_hosts();
    let (hosted, children) = hosted_and_children(&running);
    let scanned = session_scanner::scan();
    let live = orphan_restore::live_ids(
        scanned.iter().map(|s| s.session_id.as_str()),
        hosted.iter().map(String::as_str),
        children.iter().map(String::as_str),
    );
    let ended = orphan_restore::ended_by_phone(&phone_end_store::read(&data_dir.join(phone_end_store::FILE_NAME)));
    // Codex has no registry to scan, and the probe thread does not exist yet, so each saved thread is asked about alone.
    orphan_restore::compute_orphaned(&saved, &live, &codex_scanner::is_thread_live, Utc::now().timestamp_millis(), Some(&ended))
}

/// Whether a running host already holds this conversation: asked again right before each spawn.
pub fn hosted_now(session_id: &str) -> bool {
    let (hosted, children) = hosted_and_children(&running_hosts());
    orphan_restore::live_ids(std::iter::empty(), hosted.iter().map(String::as_str), children.iter().map(String::as_str))
        .contains(&session_id.to_lowercase())
}

/// Sessions a reboot or crash took, when this process is the one to bring them back.
fn orphans_to_resume(daemon: bool, registry: &SessionRegistry, data_dir: &Path) -> Vec<SavedSession> {
    let wpf = daemon && orphan_restore::wpf_deck_running(&orphan_restore::mutex_exists);
    let disable = std::env::var(orphan_restore::DISABLE_VARIABLE).ok();
    if !orphan_restore::daemon_should_resume(daemon, disable.as_deref(), wpf) {
        if daemon {
            let why = if disable.as_deref() == Some("1") {
                format!("{}=1", orphan_restore::DISABLE_VARIABLE)
            } else {
                "the WPF deck is running and resumes its own".to_string()
            };
            log(&format!("auto-resume off ({why})"));
        }
        return Vec::new();
    }
    let orphans = compute_orphaned(registry, data_dir);
    log(&format!("auto-resume: {} saved session(s) not live", orphans.len()));
    orphans
}

/// Starts a host (or writes a dormant hibernated record for stale chats) for each orphan, on this
/// thread: the resume lock is owned by the thread that takes it.
fn resume_orphans(orphans: &[SavedSession], settings: &Settings) {
    if orphans.is_empty() {
        return;
    }
    let home = paths::user_home().to_string_lossy().into_owned();
    let commands = HostCommands;
    let now = Utc::now();
    let now_ms = now.timestamp_millis();
    let can_resume_saved = |s: &SavedSession| -> bool {
        let cwd = if s.cwd.trim().is_empty() { home.as_str() } else { s.cwd.as_str() };
        match s.provider {
            crate::types::SessionProvider::Agy => sd_host::agy_disk::AgyDisk::default_has_transcript(&s.id),
            crate::types::SessionProvider::OpenCode | crate::types::SessionProvider::Aeh => !s.id.is_empty(),
            crate::types::SessionProvider::Codex => codex_scanner::has_rollout(&s.id),
            crate::types::SessionProvider::Claude => {
                session_scanner::has_transcript(&s.id, cwd, true, &claude_profiles::config_dir_for(&s.profile))
            }
        }
    };
    let mut to_spawn = Vec::new();
    let mut hibernated = 0usize;
    for s in orphans {
        if orphan_restore::should_restore_hibernated(s, settings, now_ms, &can_resume_saved) {
            let guard = match orphan_restore::resume_lock() {
                Ok(g) => g,
                Err(e) => {
                    log(&format!("auto-resume hibernate lock failed session={}: {e}", s.id));
                    continue;
                }
            };
            if !hosted_now(&s.id) {
                let cwd = if s.cwd.trim().is_empty() { home.as_str() } else { s.cwd.as_str() };
                let transcript = match s.provider {
                    crate::types::SessionProvider::Claude => {
                        session_scanner::transcript_path_for_config(&s.id, cwd, &claude_profiles::config_dir_for(&s.profile))
                    }
                    crate::types::SessionProvider::Codex => codex_scanner::rollout_path_for(&s.id),
                    _ => String::new(),
                };
                let dormant = orphan_restore::hibernated_host_for(s, settings, &home, &commands, &transcript, now);
                if let Err(e) = host_manager::write_hibernated_record(&dormant, now) {
                    log(&format!("auto-resume hibernate failed session={}: {e}", s.id));
                } else {
                    hibernated += 1;
                }
            }
            drop(guard);
        } else {
            to_spawn.push(s.clone());
        }
    }
    if hibernated > 0 {
        let msg = format!("auto-resume after reboot/crash restored {hibernated} idle chat(s) hibernated");
        log(&msg);
        paths::log_perf(&msg);
    }
    if to_spawn.is_empty() {
        return;
    }
    let mut plan = |s: &SavedSession| {
        orphan_restore::plan_resume(s, settings, &home, &commands, &session_scanner::has_transcript, &claude_profiles::command_for)
    };
    let mut spawn = |plan: crate::types::StartPlan| session_starter::start(&plan);
    let mut hosted = |id: &str| hosted_now(id);
    let mut write = |line: String| {
        log(&line);
        paths::log_perf(&line);
    };
    let mut failed = |s: &SavedSession, e: String| log(&format!("auto-resume failed session={}: {e}", s.id));
    let mut exclusive = || orphan_restore::resume_lock().map(|l| Box::new(l) as Exclusive);
    orphan_restore::resume_all(&to_spawn, &mut plan, &mut spawn, &mut hosted, &mut write, &mut failed, Some(&mut exclusive));
}

// ---------------- the process ----------------

fn new_admin_token() -> String {
    uuid::Uuid::new_v4().simple().to_string().to_uppercase()
}

/// The `--gateway` / `--daemon` entry point: serve until asked to quit, and return the exit code. The loopback
/// desktop listener always runs; the phone listener and the relay run while the settings turn the gateway on.
pub fn run(daemon: bool) -> i32 {
    #[cfg(windows)]
    let _mutex = match native::NamedMutex::create(&paths::gateway_mutex_name(), true) {
        Some((mutex, true)) => mutex,
        _ => {
            log("another gateway holds the mutex; exiting");
            return 0;
        }
    };
    let data_dir = paths::data_dir();
    let settings = settings_io::peek(&paths::settings_path());
    let registry = Arc::new(SessionRegistry::at_data_dir());
    // Read before anything scans: the first owned scan rewrites active-sessions.json without what a reboot took.
    // Started before the first list too, so the deck's first snapshot has them.
    resume_orphans(&orphans_to_resume(daemon, &registry, &data_dir), &settings);

    let runtime = match tokio::runtime::Builder::new_multi_thread().worker_threads(4).thread_name("gateway").enable_all().build() {
        Ok(rt) => rt,
        Err(e) => {
            log(&format!("no runtime: {e}"));
            return 1;
        }
    };
    let code = runtime.block_on(serve(settings, registry, data_dir));
    runtime.shutdown_timeout(Duration::from_secs(2));
    code
}

async fn serve(settings: Settings, registry: Arc<SessionRegistry>, data_dir: PathBuf) -> i32 {
    let devices = Arc::new(DeviceStore::new(data_dir.join("devices.json")));
    let phone_read = Arc::new(PhoneReadStore::new(data_dir.join(phone_read_store::FILE_NAME)));
    let phone_ended = Arc::new(PhoneEndStore::new(data_dir.join(phone_end_store::FILE_NAME)));
    let machine = Arc::new(MachineLoadMonitor::new(None, None));
    let admin_token = new_admin_token();
    let quit = Arc::new(tokio::sync::Notify::new());
    let mobile_slot: Arc<std::sync::OnceLock<Arc<MobileSide>>> = Arc::new(std::sync::OnceLock::new());

    let server_setup = ServerSetup { relay_key: settings.gateway.relay.key.clone(), ..ServerSetup::desktop_only(admin_token.clone()) };
    let (m, slot) = (machine.clone(), mobile_slot.clone());
    let context = Box::new(move |server: &Arc<GatewayServer>| {
        let port = Arc::downgrade(server);
        let relay = slot.clone();
        let applier = slot.clone();
        DesktopContextOptions {
            machine: Arc::new(move || m.latest()),
            relay: Arc::new(move || relay.get().and_then(|side| side.relay_status())),
            mobile_port: Arc::new(move || port.upgrade().map_or(0, |s| s.port())),
            lan_address: Arc::new(crate::device_store::qr_payload::lan_address),
            apply_gateway: Some(Arc::new(move |s: Settings| {
                let side = applier.get().cloned();
                Box::pin(async move {
                    if let Some(side) = side {
                        side.apply(&s).await;
                    }
                })
            })),
            ..DesktopContextOptions::default()
        }
    });
    let setup = daemon_backend::production_setup(&data_dir, registry.clone(), phone_read.clone(), devices, server_setup, context);
    let daemon = Daemon::compose(setup);
    let server = daemon.server.clone();
    let state = daemon.state.clone();

    let token = admin_token.clone();
    let mobile = MobileSide::new(
        server.clone(),
        data_dir.clone(),
        {
            let dir = data_dir.clone();
            Arc::new(move |s: &Settings, port: u16, publish: Publish| start_relay(s, port, &dir, Some(publish)).map(Arc::new))
        },
        Arc::new(move |mobile_port: u16, desktop_port: u16| {
            if !write_record(&own_record(mobile_port, desktop_port, &token)) {
                log("could not write gateway.json");
            }
        }),
    );
    let _ = mobile_slot.set(mobile.clone());

    wire_phone(&server, &state, phone_read, phone_ended, &data_dir);
    {
        let mut hooks = server.hooks();
        let m = machine.clone();
        hooks.machine = Some(Arc::new(move || m.latest()));
        let q = quit.clone();
        hooks.quit_requested = Some(Arc::new(move || q.notify_one()));
        let wake_ctx = daemon.context.clone();
        let wake_state = state.clone();
        hooks.wake_session = Some(Arc::new(move |host_id: String| {
            let ctx = wake_ctx.clone();
            let st = wake_state.clone();
            Box::pin(async move {
                let res = ctx.wake_host(&host_id, "").await.ok()?;
                st.host_by_id(&res.new_host_id).or_else(|| {
                    Some(HostRecord {
                        id: res.new_host_id,
                        port: res.port,
                        token: res.token,
                        kind: res.kind,
                        provider: res.provider,
                        protocol: HostRecord::CURRENT_PROTOCOL,
                        ..Default::default()
                    })
                })
            })
        }));
    }

    let freeze: Arc<Mutex<Option<ShutdownFreeze>>> = Arc::new(Mutex::new(None));
    {
        let (freeze, registry) = (freeze.clone(), registry.clone());
        state.on_ownership_taken(move || {
            log("a desktop client took ownership of settings and the session registry");
            let mut slot = freeze.lock().unwrap_or_else(|e| e.into_inner());
            let registry = registry.clone();
            let f = slot.get_or_insert_with(|| ShutdownFreeze::new(Arc::new(move || registry.freeze())));
            if !f.start() {
                log("shutdown listener did not start");
            }
        });
        state.on_ownership_released(|| log("all desktop clients disconnected; releasing ownership of settings and the session registry"));
    }

    // A fast first list from host records, before the slow Codex handle probe, so both listeners answer at once.
    {
        let s = state.clone();
        if let Err(e) = tokio::task::spawn_blocking(move || s.rebuild(false)).await {
            log(&format!("initial fast catalog build failed: {e}"));
        }
    }
    if let Err(e) = server.start().await {
        log(&format!("desktop listen failed: {e}"));
        daemon.dispose();
        return 1;
    }
    mobile.apply(&settings).await;
    let phones = if server.port() > 0 { format!("port {}", server.port()) } else { "off".to_string() };
    log(&format!("listening: desktop 127.0.0.1:{}, phones {phones}", server.desktop_port()));

    state.register_shutdown_handler();
    let wrapper_sessions: Vec<PathBuf> = claude_profiles::wrapper_config_dirs().into_iter().map(|d| PathBuf::from(d).join("sessions")).collect();
    state.start_watchers(None, None, &wrapper_sessions);
    state.start_polling(None);
    state.start_codex_probe(None, Arc::new(|| drop(codex_scanner::probe())));
    daemon.usage.start();
    daemon.prs.start();
    daemon.upkeep.start();

    let machine_watch = {
        let (machine, server) = (machine.clone(), Arc::downgrade(&server));
        tokio::spawn(async move {
            let mut last = String::new();
            let mut tick = tokio::time::interval(Duration::from_secs(5));
            tick.tick().await;
            loop {
                tick.tick().await;
                let signature = machine.signature();
                if signature == last {
                    continue;
                }
                last = signature;
                let Some(server) = server.upgrade() else { return };
                server.catalog_changed();
                server.machine_changed();
            }
        })
    };

    tokio::select! {
        () = quit.notified() => log("quit requested"),
        _ = tokio::signal::ctrl_c() => log("ctrl+c"),
    }

    machine_watch.abort();
    daemon.upkeep.dispose();
    daemon.prs.dispose();
    daemon.usage.dispose();
    if let Some(f) = freeze.lock().unwrap_or_else(|e| e.into_inner()).take() {
        f.dispose();
    }
    mobile.stop_relay().await;
    server.shutdown().await;
    daemon.state.dispose();
    if read_record().is_some_and(|r| u32::try_from(r.pid).ok() == Some(std::process::id())) {
        let _ = std::fs::remove_file(record_path());
    }
    0
}
