//! `DesktopDaemonIntegrationTests.cs`: the daemon's two listeners end to end. The state, actions, usage, board,
//! upkeep, context and server are the real ones, composed by [`Daemon::compose`] exactly as `--daemon` composes
//! them, over a fake scan; every process, window, network and machine-wide side effect is faked or pointed at a
//! temporary folder.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Once};
use std::time::Duration;

use chrono::{DateTime, TimeZone, Utc};
use futures_util::future::BoxFuture;
use futures_util::{SinkExt, StreamExt};
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

use sd_daemon::account_scanner::AccountInfo;
use sd_daemon::auto_restart_ledger::AutoRestartLedger;
use sd_daemon::daemon_backend::{self, Daemon, DaemonSetup, ServerSetup};
use sd_daemon::desktop_actions::{ActionHooks, LaunchSpec};
use sd_daemon::desktop_handlers::DesktopContextOptions;
use sd_daemon::desktop_state::{DesktopStateHooks, DesktopStateOptions};
use sd_daemon::device_store::DeviceStore;
use sd_daemon::gateway_process::MobileSide;
use sd_daemon::host_manager;
use sd_daemon::phone_read_store::{self, PhoneReadStore};
use sd_daemon::pr_board_service::intervals_for;
use sd_daemon::pr_source::{PrSnapshot, PrSourceStatus};
use sd_daemon::settings_io;
use sd_daemon::types::{ScanResult, SessionInfo, SessionProvider, StartPlan};
use sd_daemon::usage_service::UsageDeps;
use sd_host::HostRecord;
use sd_host::agy_disk::AgyDisk;
use sd_host::agy_mcp::AgyMcpPaths;
use sd_protocol::{MachineLoad, RelayStatus, Settings};

const ADMIN: &str = "ADMINSECRET0123456789";
const EXTERNAL: &str = "11111111-1111-4111-8111-111111111111";
const INSIDE_PANE: &str = "22222222-2222-4222-8222-222222222222";
const COMPANION: &str = "33333333-3333-4333-8333-333333333333";
const LAN: &str = "192.0.2.10";

fn t0() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 18, 12, 0, 0).unwrap()
}

fn machine() -> MachineLoad {
    MachineLoad { cpu_percent: 12, memory_percent: 40, memory_used_gb: 51.2, memory_total_gb: 128.0, gpu_percent: 3, sampled_at_utc: t0().to_rfc3339() }
}

/// Every test in this binary shares these process-wide locators, all set to the same fake paths, so the command
/// builders never search the machine for an agent.
fn fake_locators() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        host_manager::CLAUDE_EXE_LOCATOR.set(Some(Arc::new(|| Some(r"C:\Tools\claude.exe".into()))));
        host_manager::CODEX_EXE_LOCATOR.set(Some(Arc::new(|| Some(r"C:\Tools\codex.exe".into()))));
        host_manager::AGY_EXE_LOCATOR.set(Some(Arc::new(|| Some(r"C:\Tools\agy.exe".into()))));
        host_manager::OPENCODE_EXE_LOCATOR.set(Some(Arc::new(|| Some(r"C:\Tools\opencode.exe".into()))));
    });
}

type Wait = Arc<dyn Fn() -> BoxFuture<'static, ()> + Send + Sync>;

fn no_wait() -> Wait {
    Arc::new(|| Box::pin(async {}))
}

#[derive(Default)]
struct World {
    hosts: Vec<HostRecord>,
    sessions: Vec<SessionInfo>,
    parents: HashMap<u32, u32>,
}

struct Rig {
    dir: tempfile::TempDir,
    world: Arc<Mutex<World>>,
    account: Arc<Mutex<AccountInfo>>,
    pr_fetched_at: Arc<Mutex<DateTime<Utc>>>,
    pr_fetches: Arc<AtomicUsize>,
    hosts_alive: Arc<AtomicBool>,
    kill_wait: Arc<Mutex<Wait>>,
    context_wait: Arc<Mutex<Wait>>,
    spawned: Arc<Mutex<Vec<StartPlan>>>,
    calls: Arc<Mutex<Vec<String>>>,
    killed_trees: Arc<Mutex<Vec<i32>>>,
    launched: Arc<Mutex<Vec<LaunchSpec>>>,
    activated: Arc<Mutex<Vec<SessionInfo>>>,
    d: Daemon,
}

impl Rig {
    async fn new(owned: bool, mobile_port: i32) -> Rig {
        Self::with_settings(owned, mobile_port, "{\"ReadAt\":{}}").await
    }

    async fn with_settings(owned: bool, mobile_port: i32, settings_json: &str) -> Rig {
        fake_locators();
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("accounts")).unwrap();
        std::fs::write(dir.path().join("settings.json"), settings_json).unwrap();

        let world: Arc<Mutex<World>> = Arc::default();
        let account = Arc::new(Mutex::new(AccountInfo {
            email: "a@example.com".into(),
            organization: "Org".into(),
            account_uuid: "u1".into(),
            ..AccountInfo::default()
        }));
        let pr_fetched_at = Arc::new(Mutex::new(t0()));
        let pr_fetches = Arc::new(AtomicUsize::new(0));
        let hosts_alive = Arc::new(AtomicBool::new(true));
        let kill_wait = Arc::new(Mutex::new(no_wait()));
        let context_wait = Arc::new(Mutex::new(no_wait()));
        let spawned: Arc<Mutex<Vec<StartPlan>>> = Arc::default();
        let calls: Arc<Mutex<Vec<String>>> = Arc::default();
        let killed_trees: Arc<Mutex<Vec<i32>>> = Arc::default();
        let launched: Arc<Mutex<Vec<LaunchSpec>>> = Arc::default();
        let activated: Arc<Mutex<Vec<SessionInfo>>> = Arc::default();

        let mut state_options = DesktopStateOptions::new(dir.path());
        state_options.desktop_owned = owned;
        let scan_world = world.clone();
        let mut state_hooks = DesktopStateHooks::new(
            Arc::new(move |_prune| {
                let w = scan_world.lock().unwrap();
                ScanResult { sessions: w.sessions.clone(), hosts: w.hosts.clone(), parents: w.parents.clone(), ..ScanResult::default() }
            }),
            Arc::new(daemon_backend::pair_scan),
        );
        state_hooks.log_error = Arc::new(|_| {});

        let action_hooks = {
            let (world, spawned, calls, calls2, calls3) = (world.clone(), spawned.clone(), calls.clone(), calls.clone(), calls.clone());
            let (alive, killed, launched, activated, kill_wait) =
                (hosts_alive.clone(), killed_trees.clone(), launched.clone(), activated.clone(), kill_wait.clone());
            let forget_world = world.clone();
            let n = Arc::new(AtomicUsize::new(0));
            let home = dir.path().to_string_lossy().into_owned();
            ActionHooks {
                spawn: Arc::new(move |plan: StartPlan| {
                    let i = n.fetch_add(1, Ordering::SeqCst) + 1;
                    let host = HostRecord {
                        id: format!("new{i}"),
                        port: 41000 + i as u16,
                        token: format!("NEWTOKEN{i}"),
                        kind: plan.kind.clone(),
                        provider: plan.provider.clone(),
                        session_id: plan.session_id.clone(),
                        cwd: plan.cwd.clone(),
                        protocol: HostRecord::CURRENT_PROTOCOL,
                        started_at: t0(),
                        ..HostRecord::default()
                    };
                    world.lock().unwrap().hosts.push(host.clone());
                    spawned.lock().unwrap().push(plan);
                    Ok(host)
                }),
                kill_host: Arc::new(move |h: &HostRecord| calls.lock().unwrap().push(format!("kill:{}", h.id))),
                forget_host: Arc::new(move |h: &HostRecord| {
                    calls2.lock().unwrap().push(format!("forget-host:{}", h.id));
                    forget_world.lock().unwrap().hosts.retain(|x| x.id != h.id);
                }),
                reload_host: Arc::new(|_| None),
                host_alive: Arc::new(move |_| alive.load(Ordering::SeqCst)),
                ensure_codex_current: Arc::new(|| Box::pin(async { true })),
                can_resume: Arc::new(|_, _| true),
                has_transcript: Arc::new(|_, _, _, _| true),
                wrapper_config_dirs: Arc::new(Vec::new),
                profile_of_config_dir: Arc::new(|_| String::new()),
                config_dir_for: Arc::new(|_| String::new()),
                heretic_available: Arc::new(|| false),
                accounts_root: dir.path().join("accounts").to_string_lossy().into_owned(),
                read_script: Arc::new(|_| Ok(String::new())),
                kill_process_tree: Arc::new(move |pid| {
                    killed.lock().unwrap().push(pid);
                    Ok(())
                }),
                file_exists: Arc::new(|_| true),
                folder_exists: Arc::new(|_| false),
                launch: Arc::new(move |spec: &LaunchSpec| {
                    launched.lock().unwrap().push(spec.clone());
                    Ok(())
                }),
                activate: Arc::new(move |s: &SessionInfo| {
                    activated.lock().unwrap().push(s.clone());
                    Ok(true)
                }),
                delay: Arc::new(move |_| {
                    let wait = kill_wait.lock().unwrap().clone();
                    wait()
                }),
                log: Arc::new(|_| {}),
                log_error: Arc::new(|_| {}),
                home_dir: home,
                forget_session: Arc::new(move |id: &str| calls3.lock().unwrap().push(format!("forget-session:{id}"))),
                ..daemon_backend::production_action_hooks(Arc::new(|_| {}))
            }
        };

        let usage = {
            let account = account.clone();
            let mut deps = UsageDeps::new(Arc::new(Vec::new));
            deps.is_cpa_configured = Arc::new(|| false);
            deps.fetch_cpa = Arc::new(|| Box::pin(async { None }));
            deps.fetch_api = Arc::new(|| Box::pin(async { None }));
            deps.read_account = Arc::new(move || account.lock().unwrap().clone());
            deps.utc_now = Arc::new(t0);
            deps.start_watcher = false;
            deps
        };

        let prs = {
            let (fetched_at, fetches) = (pr_fetched_at.clone(), pr_fetches.clone());
            Box::new(move |mut deps: sd_daemon::pr_board_service::PrBoardDeps| {
                deps.fetch_github = Arc::new(move || {
                    fetches.fetch_add(1, Ordering::SeqCst);
                    let at = *fetched_at.lock().unwrap();
                    Box::pin(async move {
                        PrSnapshot { status: PrSourceStatus::Ok, prs: Vec::new(), warnings: Vec::new(), error: String::new(), fetched_at: at }
                    })
                });
                deps.scan_worktrees = Arc::new(|_, _| (Vec::new(), HashMap::new()));
                deps.utc_now = Arc::new(t0);
                deps
            })
        };

        let upkeep = {
            let ledger = dir.path().join("auto-restarts.json");
            Box::new(move |mut deps: sd_daemon::upkeep_service::UpkeepDeps| {
                deps.ledger = Some(AutoRestartLedger::new(ledger));
                deps.installed_version_of = Arc::new(|_| String::new());
                deps.env_target_of = Arc::new(|_| "env-none".into());
                deps.versions_checked_at = Arc::new(t0);
                deps.refresh_versions = Arc::new(|| {});
                deps.codex_needs_update = Arc::new(|| false);
                deps.ensure_codex_current = Arc::new(|| Box::pin(async { true }));
                deps.refresh_environment = Arc::new(|| {});
                deps.utc_now = Arc::new(t0);
                deps
            })
        };

        let context_wait2 = context_wait.clone();
        let setup = DaemonSetup {
            state_options,
            state_hooks,
            action_hooks,
            usage,
            prs,
            upkeep,
            can_auto_resume: Arc::new(|_, _, _, _| true),
            devices: Arc::new(DeviceStore::new(dir.path().join("devices.json"))),
            folders: Arc::new(|_| vec![r"C:\work".to_string()]),
            server: ServerSetup {
                bind: IpAddr::V4(Ipv4Addr::LOCALHOST),
                mobile_port,
                desktop_port: 0,
                admin_token: ADMIN.into(),
                relay_key: String::new(),
            },
            context: Box::new(move |server| {
                let (port_of, listener) = (Arc::downgrade(server), Arc::downgrade(server));
                DesktopContextOptions {
                    machine: Arc::new(|| Some(machine())),
                    relay: Arc::new(|| {
                        Some(RelayStatus {
                            state: "connected".into(),
                            reason: None,
                            connected_since_utc: Some(t0().to_rfc3339()),
                            last_probe_utc: Some(t0().to_rfc3339()),
                        })
                    }),
                    mobile_port: Arc::new(move || port_of.upgrade().map(|s| s.port()).unwrap_or(0)),
                    lan_address: Arc::new(|| LAN.to_string()),
                    apply_gateway: Some(Arc::new(move |s: Settings| {
                        let server = listener.upgrade();
                        Box::pin(async move {
                            if let Some(server) = server {
                                let _ = server.set_mobile_listener(s.gateway.enabled, s.gateway.port, &s.gateway.relay.key).await;
                            }
                        })
                    })),
                    delay: Arc::new(move |_| {
                        let wait = context_wait2.lock().unwrap().clone();
                        wait()
                    }),
                }
            }),
        };
        let d = Daemon::compose(setup);
        d.server.hooks().machine = Some(Arc::new(|| Some(machine())));
        d.state.rebuild(true);
        d.server.start().await.unwrap();
        Rig {
            dir,
            world,
            account,
            pr_fetched_at,
            pr_fetches,
            hosts_alive,
            kill_wait,
            context_wait,
            spawned,
            calls,
            killed_trees,
            launched,
            activated,
            d,
        }
    }

    fn path(&self) -> &Path {
        self.dir.path()
    }

    fn settings_path(&self) -> PathBuf {
        self.path().join("settings.json")
    }

    fn live(&self, hosts: Vec<HostRecord>, sessions: Vec<SessionInfo>, parents: &[(u32, u32)]) {
        {
            let mut w = self.world.lock().unwrap();
            w.hosts = hosts;
            w.sessions = sessions;
            w.parents = parents.iter().copied().collect();
        }
        self.d.state.rebuild(true);
    }

    /// The host's process is gone and its record pruned, with no rebuild: only the next scan sees it.
    fn exit(&self, host_id: &str) {
        self.world.lock().unwrap().hosts.retain(|h| h.id != host_id);
    }

    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }

    fn desktop(&self) -> Http {
        Http::new(self.d.server.desktop_port(), Some(("X-Admin-Token", ADMIN.to_string())))
    }

    fn desktop_as(&self, token: Option<&str>) -> Http {
        Http::new(self.d.server.desktop_port(), token.map(|t| ("X-Admin-Token", t.to_string())))
    }

    fn mobile(&self) -> Http {
        Http::new(self.d.server.port(), None)
    }

    fn mobile_bearer(&self, token: &str) -> Http {
        Http::new(self.d.server.port(), Some(("Authorization", format!("Bearer {token}"))))
    }

    fn mobile_admin(&self) -> Http {
        Http::new(self.d.server.port(), Some(("X-Admin-Token", ADMIN.to_string())))
    }

    async fn events(&self) -> Ws {
        ws_connect(&format!("ws://127.0.0.1:{}/desktop/events?adminToken={ADMIN}", self.d.server.desktop_port()), &[]).await.expect("events socket")
    }

    async fn pair(&self) -> String {
        let code = self.d.devices.issue_pairing_code(Utc::now());
        let res = self.mobile().send(Method::POST, "/pair", Some(json!({ "code": code, "deviceName": "Test phone" }))).await;
        assert_eq!(StatusCode::OK, res.status);
        res.json()["token"].as_str().unwrap().to_string()
    }

    async fn close(self) {
        self.d.server.shutdown().await;
        self.d.dispose();
    }
}

struct Reply {
    status: StatusCode,
    body: String,
}

impl Reply {
    fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or_else(|e| panic!("{e}: {}", self.body))
    }
}

struct Http {
    base: String,
    header: Option<(&'static str, String)>,
    extra: Vec<(&'static str, String)>,
    client: reqwest::Client,
}

impl Http {
    fn new(port: u16, header: Option<(&'static str, String)>) -> Self {
        let client = reqwest::Client::builder().timeout(Duration::from_secs(10)).no_proxy().build().unwrap();
        Self { base: format!("http://127.0.0.1:{port}"), header, extra: Vec::new(), client }
    }

    fn with(mut self, name: &'static str, value: &str) -> Self {
        self.extra.push((name, value.to_string()));
        self
    }

    async fn try_send(&self, method: Method, path: &str, body: Option<Value>) -> reqwest::Result<Reply> {
        let mut req = self.client.request(method, format!("{}{path}", self.base));
        for (k, v) in self.header.iter().chain(self.extra.iter()) {
            req = req.header(*k, v);
        }
        req = match body {
            Some(b) => req.header("Content-Type", "application/json").body(b.to_string()),
            None => req.body(""),
        };
        let res = req.send().await?;
        let status = res.status();
        Ok(Reply { status, body: res.text().await.unwrap_or_default() })
    }

    async fn send(&self, method: Method, path: &str, body: Option<Value>) -> Reply {
        self.try_send(method, path, body).await.unwrap_or_else(|e| panic!("{path}: {e}"))
    }

    async fn raw(&self, method: Method, path: &str, body: &str) -> Reply {
        let mut req = self.client.request(method, format!("{}{path}", self.base)).header("Content-Type", "application/json").body(body.to_string());
        for (k, v) in self.header.iter().chain(self.extra.iter()) {
            req = req.header(*k, v);
        }
        let res = req.send().await.unwrap();
        let status = res.status();
        Reply { status, body: res.text().await.unwrap_or_default() }
    }

    async fn get(&self, path: &str) -> Reply {
        self.send(Method::GET, path, None).await
    }

    async fn post(&self, path: &str, body: Value) -> Reply {
        self.send(Method::POST, path, Some(body)).await
    }

    async fn post_empty(&self, path: &str) -> Reply {
        self.send(Method::POST, path, None).await
    }

    async fn put(&self, path: &str, body: Value) -> Reply {
        self.send(Method::PUT, path, Some(body)).await
    }

    async fn patch(&self, path: &str, body: Value) -> Reply {
        self.send(Method::PATCH, path, Some(body)).await
    }

    async fn delete(&self, path: &str) -> Reply {
        self.send(Method::DELETE, path, None).await
    }
}

type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;

async fn ws_connect(url: &str, headers: &[(&str, &str)]) -> Result<Ws, tokio_tungstenite::tungstenite::Error> {
    let mut request = url.into_client_request()?;
    for (k, v) in headers {
        request.headers_mut().insert(tokio_tungstenite::tungstenite::http::HeaderName::from_bytes(k.as_bytes()).unwrap(), v.parse().unwrap());
    }
    tokio::time::timeout(Duration::from_secs(10), tokio_tungstenite::connect_async(request)).await.expect("connect in time").map(|(ws, _)| ws)
}

async fn next_frame(ws: &mut Ws) -> Value {
    loop {
        match tokio::time::timeout(Duration::from_secs(10), ws.next()).await.expect("a frame in time") {
            Some(Ok(Message::Text(t))) => return serde_json::from_str(&t).unwrap(),
            Some(Ok(Message::Binary(b))) => return serde_json::from_slice(&b).unwrap(),
            Some(Ok(Message::Close(f))) => panic!("socket closed: {f:?}"),
            Some(Ok(_)) => continue,
            Some(Err(e)) => panic!("socket failed: {e}"),
            None => panic!("socket ended"),
        }
    }
}

async fn frame_of(ws: &mut Ws, kind: &str, matches: impl Fn(&Value) -> bool) -> Value {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while tokio::time::Instant::now() < deadline {
        let frame = next_frame(ws).await;
        if frame["type"] == kind && matches(&frame) {
            return frame;
        }
    }
    panic!("no {kind} frame");
}

async fn first_six(ws: &mut Ws) -> Vec<Value> {
    let mut frames = Vec::new();
    for _ in 0..6 {
        frames.push(next_frame(ws).await);
    }
    frames
}

async fn wait_until(cond: impl Fn() -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !cond() {
        assert!(tokio::time::Instant::now() < deadline, "condition not met within 10 s");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn free_port() -> u16 {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    l.local_addr().unwrap().port()
}

fn host(id: &str, session_id: &str) -> HostRecord {
    host_with(id, session_id, "Claude", 0, 0, "idle")
}

fn host_with(id: &str, session_id: &str, provider: &str, host_pid: u32, child_pid: u32, status: &str) -> HostRecord {
    HostRecord {
        id: id.into(),
        session_id: session_id.into(),
        provider: provider.into(),
        port: 5555,
        token: format!("HOSTTOKEN{id}"),
        agent_status: status.into(),
        last_event: "Stop".into(),
        status_at: Some(t0()),
        protocol: HostRecord::CURRENT_PROTOCOL,
        started_at: t0() - chrono::Duration::minutes(60),
        host_pid,
        child_pid,
        cwd: r"C:\work".into(),
        ..HostRecord::default()
    }
}

fn info(session_id: &str, name: &str) -> SessionInfo {
    info_with(session_id, name, 0, SessionProvider::Claude, "interactive")
}

fn info_with(session_id: &str, name: &str, pid: u32, provider: SessionProvider, kind: &str) -> SessionInfo {
    SessionInfo {
        session_id: session_id.into(),
        status: "idle".into(),
        kind: kind.into(),
        name: name.into(),
        provider,
        pid,
        cwd: r"C:\work".into(),
        status_updated_at: Some(t0()),
        updated_at: Some(t0()),
        model: "claude-opus-5".into(),
        transcript_path: r"C:\work\t.jsonl".into(),
        ..SessionInfo::default()
    }
}

/// One deck host (h1 running s1 as pid 501 under its pane 500), a terminal elsewhere, a CLI inside the deck's pane,
/// and a headless companion.
fn standard(rig: &Rig) {
    rig.live(
        vec![host_with("h1", "s1", "Claude", 400, 500, "idle")],
        vec![
            info_with("s1", "deck one", 501, SessionProvider::Claude, "interactive"),
            info_with(EXTERNAL, "elsewhere", 900, SessionProvider::Claude, "interactive"),
            info_with(INSIDE_PANE, "inside a pane", 502, SessionProvider::Claude, "interactive"),
            info_with(COMPANION, "companion", 950, SessionProvider::Codex, "companion"),
        ],
        &[(501, 500), (502, 500), (500, 400)],
    );
}

fn entry<'a>(list: &'a Value, host_id: &str) -> &'a Value {
    list.as_array().unwrap().iter().find(|e| e["hostId"] == host_id).unwrap_or_else(|| panic!("no {host_id} in {list}"))
}

// ---------------- listeners ----------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_desktop_listener_needs_the_admin_token_and_the_phone_listener_never_serves_desktop_routes() {
    let rig = Rig::new(false, 0).await;
    standard(&rig);
    let (port, desktop_port) = (rig.d.server.port(), rig.d.server.desktop_port());
    assert!(port > 0 && desktop_port > 0 && port != desktop_port);

    let anon = rig.desktop_as(None);
    assert_eq!(StatusCode::NO_CONTENT, anon.get("/health").await.status);
    assert_eq!(StatusCode::UNAUTHORIZED, anon.get("/desktop/snapshot").await.status);
    assert_eq!(StatusCode::UNAUTHORIZED, anon.get(&format!("/desktop/snapshot?adminToken={ADMIN}")).await.status);
    assert_eq!(StatusCode::UNAUTHORIZED, anon.get("/devices").await.status);
    assert_eq!(StatusCode::UNAUTHORIZED, rig.desktop_as(Some("WRONG")).get("/desktop/snapshot").await.status);
    let proxied = rig.desktop().with("X-Forwarded-For", "203.0.113.9");
    assert_eq!(StatusCode::FORBIDDEN, proxied.get("/desktop/snapshot").await.status);

    let desktop = rig.desktop();
    let snapshot = desktop.get("/desktop/snapshot").await.json();
    for key in ["sessions", "external", "externalCount", "groups", "deck", "settings", "usage", "prs", "machine", "relay", "profiles", "folders", "devices"] {
        assert!(snapshot.get(key).is_some(), "{key}");
    }
    let h1 = entry(&snapshot["sessions"], "h1");
    assert_eq!("HOSTTOKENh1", h1["token"]);
    assert_eq!(5555, h1["port"]);
    assert_eq!(2, snapshot["externalCount"]);
    assert_eq!(StatusCode::OK, desktop.get("/devices").await.status);
    assert_eq!(StatusCode::OK, desktop.post_empty("/admin/pair-code").await.status);
    assert_eq!(StatusCode::NOT_FOUND, desktop.get("/desktop/nope").await.status);
    assert_eq!(StatusCode::METHOD_NOT_ALLOWED, desktop.delete("/desktop/snapshot").await.status);

    let phone_admin = rig.mobile_admin();
    for path in ["/desktop/snapshot", "/desktop", "/desktop/profiles", "/DESKTOP/snapshot"] {
        assert_eq!(StatusCode::NOT_FOUND, phone_admin.get(path).await.status, "{path}");
    }
    assert_eq!(StatusCode::NOT_FOUND, phone_admin.post_empty("/desktop/read-all").await.status);
    let list = phone_admin.get("/sessions").await.body;
    assert!(list.contains("\"hostId\":\"h1\""), "{list}");
    assert!(!list.contains("HOSTTOKEN"), "{list}");

    assert!(ws_connect(&format!("ws://127.0.0.1:{port}/desktop/events?adminToken={ADMIN}"), &[]).await.is_err());
    assert!(ws_connect(&format!("ws://127.0.0.1:{desktop_port}/desktop/events?adminToken=WRONG"), &[]).await.is_err());
    let origin = format!("http://127.0.0.1:{desktop_port}");
    assert!(ws_connect(&format!("ws://127.0.0.1:{desktop_port}/desktop/events?adminToken={ADMIN}"), &[("Origin", &origin)]).await.is_err());
    assert_eq!(0, rig.d.server.desktop_subscribers());
    assert!(!rig.d.state.desktop_owned());
    rig.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn with_phones_off_only_the_loopback_listener_runs_and_serves_the_desktop() {
    let rig = Rig::new(false, -1).await;
    standard(&rig);
    assert_eq!(0, rig.d.server.port());
    assert!(rig.d.server.desktop_port() > 0);

    let desktop = rig.desktop();
    let snapshot = desktop.get("/desktop/snapshot").await.json();
    assert_eq!("h1", snapshot["sessions"][0]["hostId"]);

    let mut ws = rig.events().await;
    assert_eq!("sessions", next_frame(&mut ws).await["type"]);
    assert_eq!(1, rig.d.server.desktop_subscribers());
    assert_eq!(0, rig.d.server.subscribers());

    let code = desktop.post_empty("/desktop/pair-code").await.json();
    assert_eq!(8, code["code"].as_str().unwrap().len());
    assert!(code["qrPayload"].is_null());
    assert!(code["lanBase"].is_null());
    ws.close(None).await.unwrap();
    rig.close().await;
}

// ---------------- events ----------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn desktop_events_send_the_state_at_once_and_then_every_change() {
    let rig = Rig::new(false, 0).await;
    standard(&rig);
    let mut ws = rig.events().await;
    let types: Vec<String> = first_six(&mut ws).await.iter().map(|f| f["type"].as_str().unwrap().to_string()).collect();
    assert_eq!(vec!["sessions", "usage", "prs", "machine", "relay", "settings"], types);
    assert!(rig.d.state.desktop_owned());

    rig.live(
        vec![host_with("h1", "s1", "Claude", 400, 500, "idle"), host("h2", "s2")],
        vec![info_with("s1", "deck one", 501, SessionProvider::Claude, "interactive"), info("s2", "deck two")],
        &[(501, 500)],
    );
    let sessions = frame_of(&mut ws, "sessions", |f| f["sessions"].as_array().map(Vec::len) == Some(2)).await;
    entry(&sessions["sessions"], "h2");

    rig.account.lock().unwrap().email = "b@example.com".into();
    rig.d.usage.refresh(true).await;
    let usage = frame_of(&mut ws, "usage", |f| f["usage"]["email"] == "b@example.com").await;
    assert_eq!("b@example.com", usage["usage"]["email"]);

    let desktop = rig.desktop();
    let visible = json!({ "visible": true, "focused": true, "activeHostId": "h1", "hasPrPane": true });
    assert_eq!(StatusCode::NO_CONTENT, desktop.post("/desktop/visibility", visible).await.status);
    let prs = frame_of(&mut ws, "prs", |f| f["board"]["status"] == "ok").await;
    assert_eq!(0, prs["board"]["total"]);

    *rig.pr_fetched_at.lock().unwrap() = t0() + chrono::Duration::minutes(1);
    assert_eq!(StatusCode::ACCEPTED, desktop.post_empty("/desktop/prs/refresh").await.status);
    let fetched = frame_of(&mut ws, "prsFetched", |_| true).await;
    let at = DateTime::parse_from_rfc3339(fetched["fetchedAt"].as_str().unwrap()).unwrap().with_timezone(&Utc);
    assert_eq!(t0() + chrono::Duration::minutes(1), at);

    assert_eq!(StatusCode::OK, desktop.patch("/desktop/settings", json!({ "theme": "Light" })).await.status);
    let settings = frame_of(&mut ws, "settings", |f| f["settings"]["theme"] == "Light").await;
    assert_eq!("Light", settings["settings"]["theme"]);

    let restart = desktop.post("/desktop/sessions/h2/restart", json!({})).await;
    assert_eq!(StatusCode::OK, restart.status, "{}", restart.body);
    let result = restart.json();
    let new_id = result["newHostId"].as_str().unwrap().to_string();
    assert_eq!("h2", result["oldHostId"]);
    let replaced = frame_of(&mut ws, "hostReplaced", |_| true).await;
    assert_eq!("h2", replaced["oldHostId"]);
    assert_eq!(new_id, replaced["newHostId"]);
    assert_eq!(new_id, replaced["host"]["hostId"]);
    let calls = rig.calls();
    assert!(calls.contains(&"kill:h2".to_string()), "{calls:?}");
    assert!(calls.contains(&"forget-host:h2".to_string()), "{calls:?}");

    ws.close(None).await.unwrap();
    let server = rig.d.server.clone();
    wait_until(|| server.desktop_subscribers() == 0).await;
    rig.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn machine_and_relay_changes_reach_desktop_subscribers() {
    let rig = Rig::new(false, 0).await;
    let mut ws = rig.events().await;
    first_six(&mut ws).await;
    rig.d.server.machine_changed();
    assert_eq!(12, frame_of(&mut ws, "machine", |_| true).await["machine"]["cpuPercent"]);
    let down = RelayStatus { state: "down".into(), reason: Some("no key file".into()), connected_since_utc: None, last_probe_utc: None };
    rig.d.server.relay_changed(Some(&down));
    assert_eq!("down", frame_of(&mut ws, "relay", |_| true).await["relay"]["state"]);
    rig.d.server.relay_changed(None);
    assert!(frame_of(&mut ws, "relay", |_| true).await["relay"].is_null());
    rig.close().await;
}

// ---------------- security ----------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn adopt_acts_only_on_a_session_the_daemon_found_outside_the_deck_by_its_own_pid() {
    let rig = Rig::new(false, 0).await;
    standard(&rig);
    let desktop = rig.desktop();
    for id in ["s1", INSIDE_PANE, "44444444-4444-4444-8444-444444444444", ""] {
        let body = json!({ "sessionId": id, "pid": 501, "provider": "Claude", "cwd": r"C:\" });
        assert_eq!(StatusCode::NOT_FOUND, desktop.post("/desktop/sessions/adopt", body).await.status, "{id}");
    }
    assert_eq!(StatusCode::CONFLICT, desktop.post("/desktop/sessions/adopt", json!({ "sessionId": COMPANION })).await.status);
    assert_eq!(StatusCode::BAD_REQUEST, desktop.raw(Method::POST, "/desktop/sessions/adopt", "nope").await.status);
    assert!(rig.killed_trees.lock().unwrap().is_empty());
    assert!(rig.spawned.lock().unwrap().is_empty());

    let adopted = desktop.post("/desktop/sessions/adopt", json!({ "sessionId": EXTERNAL, "pid": 4, "provider": "Codex", "cwd": r"C:\Windows" })).await;
    assert_eq!(StatusCode::CREATED, adopted.status, "{}", adopted.body);
    assert!(adopted.json()["hostId"].as_str().unwrap().starts_with("new"));
    assert_eq!(vec![900], *rig.killed_trees.lock().unwrap());
    let spawned = rig.spawned.lock().unwrap().clone();
    assert_eq!(1, spawned.len());
    assert_eq!(EXTERNAL, spawned[0].session_id);
    assert_eq!("Claude", spawned[0].provider);
    assert_eq!(r"C:\work", spawned[0].cwd);
    rig.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn focus_external_never_reaches_a_deck_hosted_session_or_one_inside_a_deck_pane() {
    let rig = Rig::new(false, 0).await;
    standard(&rig);
    let desktop = rig.desktop();
    for id in ["s1", INSIDE_PANE, "nope"] {
        assert_eq!(StatusCode::NOT_FOUND, desktop.post("/desktop/focus-external", json!({ "sessionId": id })).await.status, "{id}");
    }
    assert!(rig.activated.lock().unwrap().is_empty());

    let res = desktop.post("/desktop/focus-external", json!({ "sessionId": EXTERNAL, "pid": 501 })).await;
    assert_eq!(StatusCode::OK, res.status);
    assert_eq!(true, res.json()["focused"]);
    let activated = rig.activated.lock().unwrap().clone();
    assert_eq!(vec![900], activated.iter().map(|s| s.pid).collect::<Vec<_>>());
    rig.close().await;
}

// ---------------- ownership ----------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn until_a_desktop_client_claims_it_the_daemon_writes_no_settings_and_follows_the_file() {
    let rig = Rig::new(false, 0).await;
    standard(&rig);
    let before = std::fs::read(rig.settings_path()).unwrap();
    PhoneReadStore::new(rig.path().join(phone_read_store::FILE_NAME)).mark("s1", Utc::now());
    rig.d.state.rebuild(true);
    assert!(rig.d.state.mobile_catalog()[0].read_at_ms > 0);
    let desktop = rig.desktop();
    assert_eq!(StatusCode::OK, desktop.get("/desktop/snapshot").await.status);
    assert_eq!(StatusCode::OK, desktop.get("/desktop/profiles").await.status);
    assert!(!rig.d.state.desktop_owned());
    assert_eq!(before, std::fs::read(rig.settings_path()).unwrap());

    std::fs::write(rig.settings_path(), "{\"ReadAt\":{},\"SessionGroups\":[{\"Name\":\"Window group\",\"Members\":[\"s1\"]}]}").unwrap();
    rig.d.state.rebuild(true);
    assert_eq!("Window group", rig.d.state.mobile_catalog()[0].group);

    assert_eq!(StatusCode::NO_CONTENT, desktop.post("/desktop/read", json!({ "sessionId": "s1" })).await.status);
    assert!(rig.d.state.desktop_owned());
    let saved = std::fs::read_to_string(rig.settings_path()).unwrap();
    assert!(saved.contains("\"s1\""), "{saved}");
    assert!(saved.contains("Window group"), "{saved}");
    rig.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn connecting_to_desktop_events_claims_the_files() {
    let rig = Rig::new(false, 0).await;
    assert!(!rig.d.state.desktop_owned());
    let mut ws = rig.events().await;
    next_frame(&mut ws).await;
    assert!(rig.d.state.desktop_owned());
    rig.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_last_desktop_socket_to_close_releases_the_files_and_the_next_one_claims_them_as_they_are_on_disk() {
    let rig = Rig::new(false, 0).await;
    standard(&rig);
    let mut first = rig.events().await;
    next_frame(&mut first).await;
    assert!(rig.d.state.desktop_owned());

    let mut second = rig.events().await;
    next_frame(&mut second).await;
    let server = rig.d.server.clone();
    wait_until(|| server.desktop_claimants() == 2).await;

    drop(first);
    wait_until(|| server.desktop_claimants() == 1).await;
    assert!(rig.d.state.desktop_owned());

    second.close(None).await.unwrap();
    let state = rig.d.state.clone();
    wait_until(|| !state.desktop_owned()).await;
    assert_eq!(0, server.desktop_claimants());

    let before = std::fs::read(rig.settings_path()).unwrap();
    assert!(rig.d.state.mark_read("s1", Some(Utc::now() + chrono::Duration::minutes(1))));
    assert_eq!(before, std::fs::read(rig.settings_path()).unwrap());
    std::fs::write(rig.settings_path(), "{\"ReadAt\":{},\"SessionGroups\":[{\"Name\":\"Window group\",\"Members\":[\"s1\"]}]}").unwrap();
    rig.d.state.rebuild(true);
    assert_eq!("Window group", rig.d.state.mobile_catalog()[0].group);

    std::fs::write(rig.settings_path(), "{\"ReadAt\":{},\"Theme\":\"Light\",\"SessionGroups\":[{\"Name\":\"Later group\",\"Members\":[\"s1\"]}]}").unwrap();
    let mut third = rig.events().await;
    let settings = frame_of(&mut third, "settings", |_| true).await;
    assert!(rig.d.state.desktop_owned());
    assert_eq!("Later group", settings["settings"]["sessionGroups"][0]["name"]);
    assert_eq!("Light", settings["settings"]["theme"]);
    rig.close().await;
}

// ---------------- routes ----------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn read_marks_groups_and_layout_round_trip() {
    let rig = Rig::new(false, 0).await;
    rig.live(vec![host("h1", "s1"), host("h2", "s2")], vec![info("s1", "one"), info("s2", "two")], &[]);
    let desktop = rig.desktop();
    let read_at = |id: &str| rig.d.state.desktop_sessions().sessions.iter().find(|e| e.host_id == id).unwrap().read_at_ms;

    assert_eq!(StatusCode::BAD_REQUEST, desktop.post("/desktop/read", json!({})).await.status);
    assert_eq!(StatusCode::NO_CONTENT, desktop.post("/desktop/read", json!({ "sessionId": "s1" })).await.status);
    assert!(read_at("h1") > 0);
    assert_eq!(1, desktop.post_empty("/desktop/read-all").await.json()["count"]);
    assert!(read_at("h2") > 0);
    assert_eq!(0, desktop.post_empty("/desktop/read-all").await.json()["count"]);

    let groups = desktop.put("/desktop/groups", json!({ "groups": [{ "name": "Work", "collapsed": true, "members": ["s2"] }] })).await;
    assert_eq!(StatusCode::OK, groups.status);
    assert_eq!("Work", groups.json()["groups"][0]["name"]);
    assert_eq!("Work", rig.d.state.desktop_sessions().sessions.iter().find(|e| e.host_id == "h2").unwrap().group);
    assert_eq!(StatusCode::BAD_REQUEST, desktop.put("/desktop/groups", json!({ "groups": [{ "name": "A" }, { "name": "A" }] })).await.status);
    assert_eq!(StatusCode::BAD_REQUEST, desktop.put("/desktop/groups", json!({ "nope": 1 })).await.status);

    let layout = json!({ "columns": [{ "hosts": ["h1", "h2"], "sessions": ["s1", "s2"], "active": "h2", "fraction": 0.5 }], "focused": 0 });
    assert_eq!(StatusCode::NO_CONTENT, desktop.put("/desktop/layout", layout).await.status);
    let deck = &desktop.get("/desktop/snapshot").await.json()["deck"];
    assert_eq!("h2", deck["columns"][0]["active"]);
    assert!(std::fs::read_to_string(rig.settings_path()).unwrap().contains("\"h2\""));
    rig.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn patching_the_gateway_settings_starts_and_stops_the_phone_listener_without_dropping_the_desktop_socket() {
    let rig = Rig::new(false, -1).await;
    let desktop = rig.desktop();
    let mut ws = rig.events().await;
    first_six(&mut ws).await;
    assert_eq!(0, rig.d.server.port());

    assert_eq!(StatusCode::BAD_REQUEST, desktop.patch("/desktop/settings", json!({ "theme": 5 })).await.status);

    let port = free_port();
    let on = desktop.patch("/desktop/settings", json!({ "gateway": { "enabled": true, "port": port } })).await;
    assert_eq!(StatusCode::OK, on.status, "{}", on.body);
    assert_eq!(true, on.json()["gateway"]["enabled"]);
    assert_eq!(port, rig.d.server.port());
    assert_eq!(StatusCode::NO_CONTENT, rig.mobile().get("/health").await.status);
    let token = rig.pair().await;
    assert_eq!(StatusCode::NOT_FOUND, rig.mobile_bearer(&token).get("/desktop/snapshot").await.status);

    let code = desktop.post_empty("/desktop/pair-code").await.json();
    let issued = code["code"].as_str().unwrap();
    assert_eq!(format!("sessiondeck://pair?host={LAN}&port={port}&code={issued}"), code["qrPayload"]);
    assert_eq!(format!("http://{LAN}:{port}"), code["lanBase"]);

    assert_eq!(StatusCode::OK, desktop.patch("/desktop/settings", json!({ "gateway": { "enabled": false } })).await.status);
    assert_eq!(0, rig.d.server.port());
    let gone = Http::new(port, None).try_send(Method::GET, "/health", None).await;
    assert!(gone.is_err(), "the phone listener still answers");

    assert_eq!(StatusCode::OK, desktop.patch("/desktop/settings", json!({ "theme": "Light" })).await.status);
    frame_of(&mut ws, "settings", |f| f["settings"]["theme"] == "Light").await;
    assert_eq!(1, rig.d.server.desktop_subscribers());
    rig.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn patching_the_desktop_layout_fields_saves_and_broadcasts_them_and_null_clears_the_chat_column_width() {
    let rig = Rig::new(false, 0).await;
    let mut ws = rig.events().await;
    let first = first_six(&mut ws).await;
    assert!(rig.d.state.desktop_owned());
    let initial = &first.iter().find(|f| f["type"] == "settings").unwrap()["settings"];
    assert_eq!(0.0, initial["sidebarWidth"].as_f64().unwrap());
    assert_eq!(1.0, initial["chatZoom"].as_f64().unwrap());
    assert!(initial["chatColumnWidth"].is_null());

    let desktop = rig.desktop();
    let set = desktop.patch("/desktop/settings", json!({ "sidebarWidth": 288.5, "chatZoom": 1.15, "chatColumnWidth": 1024 })).await;
    assert_eq!(StatusCode::OK, set.status, "{}", set.body);
    let body = set.json();
    let triple = |v: &Value| (v["sidebarWidth"].as_f64().unwrap(), v["chatZoom"].as_f64().unwrap(), v["chatColumnWidth"].as_f64());
    assert_eq!((288.5, 1.15, Some(1024.0)), triple(&body));
    let frame = frame_of(&mut ws, "settings", |f| f["settings"]["chatColumnWidth"].is_number()).await;
    assert_eq!((288.5, 1.15, Some(1024.0)), triple(&frame["settings"]));
    let saved = settings_io::peek(&rig.settings_path());
    assert_eq!((288.5, 1.15, Some(1024.0)), (saved.sidebar_width, saved.chat_zoom, saved.chat_column_width));

    let reset = desktop.patch("/desktop/settings", json!({ "chatColumnWidth": null })).await;
    assert_eq!(StatusCode::OK, reset.status);
    assert!(reset.json()["chatColumnWidth"].is_null());
    let cleared = frame_of(&mut ws, "settings", |f| f["settings"]["chatColumnWidth"].is_null()).await;
    assert_eq!((288.5, 1.15, None), triple(&cleared["settings"]));
    let saved = settings_io::peek(&rig.settings_path());
    assert_eq!((288.5, 1.15, None), (saved.sidebar_width, saved.chat_zoom, saved.chat_column_width));

    assert_eq!(StatusCode::BAD_REQUEST, desktop.patch("/desktop/settings", json!({ "chatZoom": null })).await.status);
    assert_eq!(1.15, settings_io::peek(&rig.settings_path()).chat_zoom);
    rig.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn visibility_and_pull_request_routes_drive_the_board() {
    let rig = Rig::new(false, 0).await;
    let desktop = rig.desktop();
    let hidden = json!({ "visible": false, "focused": false, "hasPrPane": true });
    assert_eq!(StatusCode::NO_CONTENT, desktop.post("/desktop/visibility", hidden).await.status);
    assert_eq!(intervals_for(false), rig.d.prs.current_intervals());
    let fetches = rig.pr_fetches.clone();
    wait_until(|| fetches.load(Ordering::SeqCst) >= 1).await;
    let shown = json!({ "visible": true, "focused": true, "activeHostId": "h1", "hasPrPane": true });
    assert_eq!(StatusCode::NO_CONTENT, desktop.post("/desktop/visibility", shown).await.status);
    assert_eq!(intervals_for(true), rig.d.prs.current_intervals());

    let before = fetches.load(Ordering::SeqCst);
    assert_eq!(StatusCode::ACCEPTED, desktop.post_empty("/desktop/prs/refresh").await.status);
    wait_until(|| fetches.load(Ordering::SeqCst) > before).await;

    let section = desktop.post("/desktop/prs/toggle-section", json!({ "name": "Draft" })).await;
    assert_eq!(StatusCode::OK, section.status);
    assert!(section.json().get("board").is_some());
    assert!(rig.d.state.settings_snapshot().pr_collapsed_sections.contains(&"Draft".to_string()));
    let series = desktop.post("/desktop/prs/toggle-series", json!({ "key": "owner/repo:ship" })).await;
    assert_eq!(StatusCode::OK, series.status);
    assert!(rig.d.state.settings_snapshot().pr_expanded_series.contains(&"owner/repo:ship".to_string()));
    assert_eq!(StatusCode::BAD_REQUEST, desktop.post("/desktop/prs/toggle-series", json!({})).await.status);
    rig.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sessions_start_end_and_are_removed_through_the_desktop_routes() {
    let rig = Rig::new(false, 0).await;
    standard(&rig);
    let desktop = rig.desktop();
    let dir = rig.path().to_string_lossy().into_owned();

    assert_eq!(StatusCode::BAD_REQUEST, desktop.post("/desktop/sessions", json!({ "cwd": dir })).await.status);
    assert_eq!(StatusCode::BAD_REQUEST, desktop.post("/desktop/sessions", json!({ "provider": "vim", "cwd": dir })).await.status);
    let started = desktop.post("/desktop/sessions", json!({ "provider": "Claude", "cwd": dir, "name": "fresh" })).await;
    assert_eq!(StatusCode::CREATED, started.status, "{}", started.body);
    let launched = started.json();
    assert!(launched["hostId"].as_str().unwrap().starts_with("new"));
    assert!(launched["token"].as_str().unwrap().starts_with("NEWTOKEN"));
    assert_eq!(Some(&dir), rig.d.state.settings_snapshot().recent_folders.first());

    assert_eq!(StatusCode::NOT_FOUND, desktop.post_empty("/desktop/sessions/nohost/end").await.status);
    assert_eq!(StatusCode::NO_CONTENT, desktop.post_empty("/desktop/sessions/h1/end").await.status);
    let calls = rig.calls();
    assert!(calls.contains(&"forget-session:s1".to_string()), "{calls:?}");
    assert!(calls.contains(&"kill:h1".to_string()), "{calls:?}");

    assert_eq!(StatusCode::CONFLICT, desktop.delete("/desktop/sessions/h1").await.status);
    rig.hosts_alive.store(false, Ordering::SeqCst);
    assert_eq!(StatusCode::NO_CONTENT, desktop.delete("/desktop/sessions/h1").await.status);
    assert!(rig.calls().contains(&"forget-host:h1".to_string()));
    assert_eq!(StatusCode::NOT_FOUND, desktop.post_empty("/desktop/sessions/nohost/restart").await.status);
    assert_eq!(StatusCode::METHOD_NOT_ALLOWED, desktop.get("/desktop/sessions/h1/end").await.status);
    rig.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ending_an_exited_host_forgets_its_record_and_drops_it_from_the_list() {
    let rig = Rig::new(false, 0).await;
    let mut exited = host("h1", "s1");
    exited.exit_code = Some(1);
    rig.live(vec![exited], vec![info("s1", "deck one")], &[]);
    assert!(rig.d.state.desktop_sessions().sessions.iter().any(|e| e.host_id == "h1"));

    assert_eq!(StatusCode::NO_CONTENT, rig.desktop().post_empty("/desktop/sessions/h1/end").await.status);
    let calls = rig.calls();
    assert!(calls.contains(&"forget-session:s1".to_string()), "{calls:?}");
    assert!(calls.contains(&"forget-host:h1".to_string()), "{calls:?}");
    assert!(!calls.contains(&"kill:h1".to_string()), "{calls:?}");
    let state = rig.d.state.clone();
    wait_until(|| state.desktop_sessions().sessions.iter().all(|e| e.host_id != "h1")).await;
    rig.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ending_a_live_host_rebuilds_the_list_once_the_host_has_exited() {
    let rig = Rig::new(false, 0).await;
    standard(&rig);
    let (exited_tx, exited_rx) = tokio::sync::watch::channel(false);
    let waits = Arc::new(AtomicUsize::new(0));
    {
        let waits = waits.clone();
        *rig.context_wait.lock().unwrap() = Arc::new(move || {
            waits.fetch_add(1, Ordering::SeqCst);
            let mut rx = exited_rx.clone();
            Box::pin(async move {
                let _ = rx.wait_for(|done| *done).await;
            })
        });
    }

    assert_eq!(StatusCode::NO_CONTENT, rig.desktop().post_empty("/desktop/sessions/h1/end").await.status);
    assert!(rig.calls().contains(&"kill:h1".to_string()));
    let w = waits.clone();
    wait_until(|| w.load(Ordering::SeqCst) == 1).await;
    assert!(rig.d.state.desktop_sessions().sessions.iter().any(|e| e.host_id == "h1"));

    rig.exit("h1");
    rig.hosts_alive.store(false, Ordering::SeqCst);
    exited_tx.send(true).unwrap();
    let state = rig.d.state.clone();
    wait_until(|| state.desktop_sessions().sessions.iter().all(|e| e.host_id != "h1")).await;
    assert_eq!(1, waits.load(Ordering::SeqCst));
    rig.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_desktop_listener_serves_swarm_mcp_and_device_revocation_with_the_admin_token() {
    let rig = Rig::new(false, 0).await;
    let agy = "44444444-4444-4444-4444-444444444444";
    rig.live(vec![host_with("a1", agy, "Agy", 0, 0, "idle")], vec![info_with(agy, "agy one", 0, SessionProvider::Agy, "interactive")], &[]);
    rig.d.server.set_swarm_disk(AgyDisk::new(Some(rig.path().join("brain"))));
    rig.d.server.set_mcp_paths(AgyMcpPaths {
        global_config: rig.path().join("mcp.json"),
        global_plugins_dir: rig.path().join("plugins"),
        app_data_dir: rig.path().join("appdata"),
    });
    rig.d.server.hooks().mcp_command_exists = Some(Arc::new(|_, _| false));
    let desktop = rig.desktop();
    let anon = rig.desktop_as(None);

    let board = desktop.get("/sessions/a1/swarm").await;
    assert_eq!(StatusCode::OK, board.status, "{}", board.body);
    assert_eq!(false, board.json()["exists"]);
    assert_eq!(StatusCode::UNAUTHORIZED, anon.get("/sessions/a1/swarm").await.status);

    let mcp = desktop.get("/sessions/a1/mcp?probe=0").await;
    assert_eq!(StatusCode::OK, mcp.status, "{}", mcp.body);
    assert!(mcp.json().is_object());
    assert_eq!(StatusCode::UNAUTHORIZED, anon.get("/sessions/a1/mcp?probe=0").await.status);

    let code = rig.d.devices.issue_pairing_code(Utc::now());
    let (_, paired) = rig.d.devices.redeem(&code, "phone", Utc::now()).unwrap();
    let path = format!("/devices/{}", paired.id);
    assert_eq!(StatusCode::UNAUTHORIZED, anon.delete(&path).await.status);
    assert_eq!(StatusCode::NO_CONTENT, desktop.delete(&path).await.status);
    assert!(rig.d.devices.devices().is_empty());
    assert_eq!(StatusCode::NOT_FOUND, desktop.delete(&path).await.status);
    rig.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn paired_devices_are_listed_and_each_pairing_and_revocation_reaches_desktop_subscribers() {
    let rig = Rig::new(false, 0).await;
    standard(&rig);
    let desktop = rig.desktop();
    assert_eq!(0, desktop.get("/desktop/devices").await.json()["devices"].as_array().unwrap().len());
    assert_eq!(StatusCode::METHOD_NOT_ALLOWED, desktop.post_empty("/desktop/devices").await.status);
    assert_eq!(StatusCode::UNAUTHORIZED, rig.desktop_as(None).get("/desktop/devices").await.status);
    assert_eq!(StatusCode::NOT_FOUND, rig.mobile_admin().get("/desktop/devices").await.status);

    let mut ws = rig.events().await;
    let initial: Vec<Value> = first_six(&mut ws).await;
    assert!(!initial.iter().any(|f| f["type"] == "devices"));

    let intruder = rig.mobile().post("/pair", json!({ "code": "WRONGCODE", "deviceName": "Intruder" })).await;
    assert_eq!(StatusCode::FORBIDDEN, intruder.status);
    rig.pair().await;
    let paired = frame_of(&mut ws, "devices", |_| true).await;
    let devices = paired["devices"].as_array().unwrap();
    assert_eq!(1, devices.len());
    let device = &devices[0];
    assert_eq!("Test phone", device["name"]);
    assert!(device.get("pairedAtUtc").is_some());
    assert!(device.get("lastSeenUtc").is_some());
    assert!(device.get("tokenHash").is_none());
    let id = device["id"].as_str().unwrap().to_string();

    let listed = desktop.get("/desktop/devices").await.json();
    assert_eq!(id, listed["devices"][0]["id"]);

    assert_eq!(StatusCode::NO_CONTENT, desktop.delete(&format!("/devices/{id}")).await.status);
    assert_eq!(0, frame_of(&mut ws, "devices", |_| true).await["devices"].as_array().unwrap().len());
    assert_eq!(0, desktop.get("/desktop/devices").await.json()["devices"].as_array().unwrap().len());

    assert_eq!(StatusCode::NOT_FOUND, desktop.delete(&format!("/devices/{id}")).await.status);
    assert_eq!(StatusCode::OK, desktop.patch("/desktop/settings", json!({ "theme": "Light" })).await.status);
    loop {
        let kind = next_frame(&mut ws).await["type"].as_str().unwrap().to_string();
        assert_ne!("devices", kind, "a failed revocation announced the devices");
        if kind == "settings" {
            break;
        }
    }
    rig.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_second_restart_of_a_host_mid_restart_is_a_conflict() {
    let rig = Rig::new(false, 0).await;
    standard(&rig);
    let (killing_tx, mut killing_rx) = tokio::sync::watch::channel(false);
    let (release_tx, release_rx) = tokio::sync::watch::channel(false);
    let killing_tx = Arc::new(killing_tx);
    *rig.kill_wait.lock().unwrap() = Arc::new(move || {
        let _ = killing_tx.send(true);
        let mut rx = release_rx.clone();
        Box::pin(async move {
            let _ = rx.wait_for(|go| *go).await;
        })
    });

    let first = {
        let desktop = rig.desktop();
        tokio::spawn(async move { desktop.post_empty("/desktop/sessions/h1/restart").await.status })
    };
    tokio::time::timeout(Duration::from_secs(5), killing_rx.wait_for(|k| *k)).await.expect("the first restart reached its kill").unwrap();
    let second = rig.desktop().post_empty("/desktop/sessions/h1/restart").await;
    assert_eq!(StatusCode::CONFLICT, second.status);
    assert!(second.json()["error"].as_str().unwrap().contains("already restarting"), "{}", second.body);

    release_tx.send(true).unwrap();
    assert_eq!(StatusCode::OK, first.await.unwrap());
    assert_eq!(1, rig.spawned.lock().unwrap().len());
    rig.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_auth_starts_an_agy_terminal_only_for_an_agy_host() {
    let rig = Rig::new(false, 0).await;
    rig.live(vec![host_with("agy1", "c1", "Agy", 0, 0, "idle"), host("cl1", "c2")], Vec::new(), &[]);
    let desktop = rig.desktop();
    assert_eq!(StatusCode::NOT_FOUND, desktop.post("/desktop/sessions/mcp-auth", json!({ "hostId": "cl1" })).await.status);
    assert_eq!(StatusCode::NOT_FOUND, desktop.post("/desktop/sessions/mcp-auth", json!({ "hostId": "missing" })).await.status);
    let res = desktop.post("/desktop/sessions/mcp-auth", json!({ "hostId": "agy1", "server": "suno" })).await;
    assert_eq!(StatusCode::CREATED, res.status, "{}", res.body);
    let spawned = rig.spawned.lock().unwrap().clone();
    assert_eq!(1, spawned.len());
    assert_eq!("Agy", spawned[0].provider);
    assert_eq!("/mcp", spawned[0].prompt);
    rig.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn links_profiles_and_the_firewall_go_through_the_action_service() {
    let rig = Rig::new(false, 0).await;
    let desktop = rig.desktop();
    let link = desktop.post("/desktop/open-link", json!({ "uri": "https://example.com/x" })).await.json();
    assert_eq!("web", link["action"]);
    assert_eq!(true, link["opened"]);
    assert_eq!(StatusCode::BAD_REQUEST, desktop.post("/desktop/open-link", json!({})).await.status);

    let profiles = desktop.get("/desktop/profiles").await.json();
    assert_eq!(false, profiles["hereticAvailable"]);
    assert_eq!(0, profiles["accounts"].as_array().unwrap().len());

    let firewall = desktop.post("/desktop/firewall", json!({ "port": 7421 })).await.json();
    assert_eq!(true, firewall["ok"]);
    let launched = rig.launched.lock().unwrap().clone();
    assert_eq!(2, launched.len());
    assert!(launched.last().unwrap().verb.contains("runas"));
    rig.close().await;
}

// ---------------- phones through the daemon ----------------

/// A host's attach socket: says a snapshot, then records every text frame it is sent.
struct FakeHost {
    record: HostRecord,
    received: Arc<Mutex<Vec<String>>>,
}

impl FakeHost {
    async fn start() -> FakeHost {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let record = HostRecord {
            id: "fakehost0001".into(),
            session_id: "s1".into(),
            provider: "Claude".into(),
            kind: "chat".into(),
            protocol: HostRecord::CURRENT_PROTOCOL,
            port: listener.local_addr().unwrap().port(),
            token: "FAKETOKEN".into(),
            host_pid: std::process::id(),
            started_at: t0(),
            cwd: r"C:\work".into(),
            ..HostRecord::default()
        };
        let received: Arc<Mutex<Vec<String>>> = Arc::default();
        let sink = received.clone();
        tokio::spawn(async move {
            let Ok((tcp, _)) = listener.accept().await else { return };
            let Ok(mut ws) = tokio_tungstenite::accept_async(tcp).await else { return };
            if ws.send(Message::text(json!({ "type": "snapshot", "chat": 7 }).to_string())).await.is_err() {
                return;
            }
            while let Some(Ok(m)) = ws.next().await {
                if let Message::Text(t) = m {
                    sink.lock().unwrap().push(t.to_string());
                }
            }
        });
        FakeHost { record, received }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn phones_keep_their_list_events_read_marks_and_relayed_chat_controls() {
    let rig = Rig::new(false, 0).await;
    let host = FakeHost::start().await;
    rig.live(vec![host.record.clone()], vec![info("s1", "phone chat")], &[]);
    let token = rig.pair().await;
    let phone = rig.mobile_bearer(&token);

    let list = phone.get("/sessions").await.body;
    assert!(list.contains(&format!("\"hostId\":\"{}\"", host.record.id)), "{list}");
    assert!(!list.contains("FAKETOKEN"), "{list}");

    let port = rig.d.server.port();
    let mut events = ws_connect(&format!("ws://127.0.0.1:{port}/events?token={token}"), &[]).await.unwrap();
    assert_eq!("sessions", next_frame(&mut events).await["type"]);
    assert_eq!(1, rig.d.server.subscribers());
    assert_eq!(0, rig.d.server.desktop_subscribers());

    let marked = Arc::new(Mutex::new(String::new()));
    {
        let marked = marked.clone();
        rig.d.server.hooks().mark_read = Some(Arc::new(move |id: &str| {
            *marked.lock().unwrap() = id.to_string();
            true
        }));
    }
    assert_eq!(StatusCode::NO_CONTENT, phone.post("/read", json!({ "sessionId": "s1" })).await.status);
    assert_eq!("s1", *marked.lock().unwrap());

    rig.live(vec![host.record.clone()], vec![info("s1", "renamed chat")], &[]);
    let second = frame_of(&mut events, "sessions", |f| f["sessions"][0]["name"] == "renamed chat").await;
    assert_eq!("renamed chat", second["sessions"][0]["name"]);

    let mut attach = ws_connect(&format!("ws://127.0.0.1:{port}/sessions/{}/attach?token={token}&after=0", host.record.id), &[]).await.unwrap();
    assert_eq!("snapshot", next_frame(&mut attach).await["type"]);
    let btw = "{\"type\":\"btw\",\"request\":\"b1\",\"question\":\"what changed?\"}";
    attach.send(Message::text("{\"type\":\"resize\",\"cols\":1,\"rows\":1}")).await.unwrap();
    attach.send(Message::text(btw)).await.unwrap();
    let received = host.received.clone();
    wait_until(|| !received.lock().unwrap().is_empty()).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(vec![btw.to_string()], *received.lock().unwrap());
    rig.close().await;
}

// ---------------- upkeep and shutdown ----------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn upkeep_restarts_only_idle_resumable_hosts_with_no_subagent_running() {
    let rig = Rig::new(false, 0).await;
    let mut busy_agents = info("s2", "agents");
    busy_agents.subagents_active = 1;
    rig.live(
        vec![host("h1", "s1"), host("h2", "s2"), host("h3", "s3"), host_with("sh1", "", "Shell", 0, 0, "idle")],
        vec![info("s1", "idle"), busy_agents, info("s3", "no transcript")],
        &[],
    );
    let seen = Mutex::new(Vec::<String>::new());
    let candidates = rig.d.context.upkeep_candidates(&|_, id: &str, _: &str, _| {
        seen.lock().unwrap().push(id.to_string());
        id != "s3"
    });
    let can = |id: &str| candidates.iter().find(|c| c.host_id == id).unwrap_or_else(|| panic!("no {id}")).can_restart;
    assert!(can("h1"));
    assert!(!can("h2"));
    assert!(!can("h3"));
    assert!(!candidates.iter().any(|c| c.host_id == "sh1"));
    assert!(!seen.lock().unwrap().contains(&"s2".to_string()));
    rig.close().await;
}

#[cfg(windows)]
#[test]
fn the_hidden_window_freezes_the_registry_when_windows_asks_to_end_the_session() {
    use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::SendMessageW;

    let frozen = Arc::new(AtomicUsize::new(0));
    let counter = frozen.clone();
    let freeze = sd_daemon::shutdown_freeze::ShutdownFreeze::new(Arc::new(move || {
        counter.fetch_add(1, Ordering::SeqCst);
    }));
    assert!(freeze.start());
    let hwnd = HWND(freeze.window() as *mut _);
    assert!(!hwnd.0.is_null());
    let answer = unsafe { SendMessageW(hwnd, 0x0011, Some(WPARAM(0)), Some(LPARAM(0))) };
    assert_eq!(1, answer.0);
    assert_eq!(1, frozen.load(Ordering::SeqCst));
    unsafe { SendMessageW(hwnd, 0x0016, Some(WPARAM(0)), Some(LPARAM(0))) };
    assert_eq!(1, frozen.load(Ordering::SeqCst));
    unsafe { SendMessageW(hwnd, 0x0016, Some(WPARAM(1)), Some(LPARAM(0))) };
    assert_eq!(2, frozen.load(Ordering::SeqCst));
    freeze.dispose();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mobile_side_writes_where_both_listeners_are_and_turns_phones_on_and_off() {
    let rig = Rig::new(false, -1).await;
    let records: Arc<Mutex<Vec<(u16, u16)>>> = Arc::default();
    let relay_asked: Arc<Mutex<Vec<u16>>> = Arc::default();
    let side = {
        let (records, relay_asked) = (records.clone(), relay_asked.clone());
        MobileSide::new(
            rig.d.server.clone(),
            rig.path(),
            Arc::new(move |_, port, _| {
                relay_asked.lock().unwrap().push(port);
                None
            }),
            Arc::new(move |m, d| records.lock().unwrap().push((m, d))),
        )
    };

    let mut on = Settings::default();
    on.gateway.enabled = true;
    on.gateway.port = free_port();
    side.apply(&on).await;
    let desktop_port = rig.d.server.desktop_port();
    let relay_port = rig.d.server.relay_port();
    assert_ne!(0, relay_port);
    assert_ne!(on.gateway.port, relay_port);
    assert_eq!(Some(&(on.gateway.port, desktop_port)), records.lock().unwrap().last());
    assert_eq!(vec![relay_port], *relay_asked.lock().unwrap());

    let mut off = Settings::default();
    off.gateway.enabled = false;
    side.apply(&off).await;
    assert_eq!(0, rig.d.server.relay_port());
    assert_eq!(Some(&(0, desktop_port)), records.lock().unwrap().last());
    assert_eq!(1, relay_asked.lock().unwrap().len());
    assert!(side.relay_status().is_none());
    rig.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn admin_quit_on_the_desktop_listener_reaches_the_quit_hook_only_with_the_token() {
    let rig = Rig::new(false, 0).await;
    let quits = Arc::new(AtomicUsize::new(0));
    {
        let quits = quits.clone();
        rig.d.server.hooks().quit_requested = Some(Arc::new(move || {
            quits.fetch_add(1, Ordering::SeqCst);
        }));
    }
    let anon = rig.desktop_as(None).post_empty("/admin/quit").await;
    assert_eq!(StatusCode::UNAUTHORIZED, anon.status);
    assert_eq!(0, quits.load(Ordering::SeqCst));
    let ok = rig.desktop().post_empty("/admin/quit").await;
    assert!(ok.status.is_success(), "{}", ok.status);
    let q = quits.clone();
    wait_until(|| q.load(Ordering::SeqCst) == 1).await;
    rig.close().await;
}
