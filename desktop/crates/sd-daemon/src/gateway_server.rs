//! What a paired phone and the desktop talk to (`Gateway/GatewayServer.cs`): the session list, a live feed of it,
//! a relayed terminal per host, the web pages, and on a loopback-only listener the `/desktop/*` routes. Every phone
//! request carries a device token (or the relay key); a WebSocket from a web view cannot send a header, so upgrades
//! take the token in the query and must come from no origin (a native client) or this gateway's own.
//!
//! Everything owned by another part of the daemon (paired devices, the catalog, hosts, phone pages, starting and
//! ending sessions) is injected, so the server runs and is tested on its own.

use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicU16, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock, Weak};
use std::time::Duration;

use chrono::{DateTime, Utc};
use futures_util::{SinkExt, StreamExt};
use regex::Regex;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::task::JoinHandle;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::Role;

use sd_host::HostRecord;
use sd_host::agy_disk::AgyDisk;
use sd_host::agy_mcp::{self, AgyMcpPaths, ProbeFuture};
use sd_host::agy_swarm_board;
use sd_protocol::{DesktopSessionEntry, DeviceInfo, MachineLoad, RelayStatus, UsageSnapshot};

use crate::attach_relay;
use crate::desktop_handlers::DesktopFrames;
use crate::mini_http::{self, Cancel, Request, fixed_time_eq, utc_text};
use crate::types::{BoxFuture, CatalogEntry, DesktopApi, PairedDevice, PrBoardUpdate, StartRequest};

const MAX_BODY: usize = 64 * 1024;
const MAX_SHARE_BODY: usize = 30 * 1024 * 1024;
const MAX_STAGED_SHARES: usize = 8;
const SHARE_TTL: chrono::Duration = chrono::Duration::minutes(15);
const MAX_DESKTOP_BODY: usize = 4 * 1024 * 1024;
const MAX_MOBILE_CONNECTIONS: usize = 64;
const MAX_RELAY_CONNECTIONS: usize = 64;
const REVOKED_CLOSE: u16 = 4401;
const GOING_AWAY: u16 = 1001;
const KEEP_ALIVE: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ListenerKind {
    Mobile,
    Relay,
    Desktop,
}

/// The one device that is a key in the settings rather than a row in `devices.json`: the phone build that comes in
/// through the relay.
pub const RELAY_DEVICE_ID: &str = "relay";

/// What a phone may start, in the order the app lists them (`SessionStarter.Providers`).
pub const PROVIDERS: [&str; 7] = ["Claude", "Heretic", "Codex", "Agy", "OpenCode", "Aeh", "Shell"];

/// The paired phones (`Gateway/DeviceStore.cs`).
pub trait DeviceRegistry: Send + Sync {
    fn devices(&self) -> Vec<PairedDevice>;
    fn issue_pairing_code(&self, now: DateTime<Utc>) -> String;
    fn code_expires_utc(&self) -> Option<DateTime<Utc>>;
    /// The new device's token and record, or `None` for a wrong or expired code.
    fn redeem(&self, code: &str, device_name: &str, now: DateTime<Utc>) -> Option<(String, PairedDevice)>;
    fn authenticate(&self, token: Option<&str>, now: DateTime<Utc>) -> Option<PairedDevice>;
    fn revoke(&self, device_id: &str) -> bool;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PageAnswer {
    pub status: u16,
    pub content_type: String,
    pub body: Vec<u8>,
}

/// One dashboard a phone may open (`Gateway/PhonePage.cs`): relayed read-only from loopback, or a direct HTTPS page.
pub trait PhonePageSource: Send + Sync {
    fn id(&self) -> String;
    fn name(&self) -> String;
    fn icon(&self) -> String;
    fn is_direct(&self) -> bool;
    fn url(&self) -> String;
    fn auth_path(&self) -> Option<String>;
    fn auth_token(&self) -> Option<String>;
    fn is_interactive(&self) -> bool {
        false
    }
    fn read<'a>(&'a self, request_path: &'a str) -> BoxFuture<'a, PageAnswer>;
    fn post<'a>(&'a self, _request_path: &'a str, _headers: &'a [(String, String)], _body: &'a [u8]) -> BoxFuture<'a, PageAnswer> {
        Box::pin(async move {
            PageAnswer {
                status: 405,
                content_type: "text/plain; charset=utf-8".into(),
                body: b"This page is read-only.".to_vec(),
            }
        })
    }
}

pub type CatalogFn = Arc<dyn Fn() -> Vec<CatalogEntry> + Send + Sync>;
pub type HostByIdFn = Arc<dyn Fn(&str) -> Option<HostRecord> + Send + Sync>;
pub type EmbeddedFn = Arc<dyn Fn(&str) -> Option<Vec<u8>> + Send + Sync>;
pub type StartSessionFn = Arc<dyn Fn(StartRequest) -> Option<String> + Send + Sync>;
pub type IdFn = Arc<dyn Fn(&str) -> bool + Send + Sync>;
pub type FoldersFn = Arc<dyn Fn() -> Vec<String> + Send + Sync>;
pub type MachineFn = Arc<dyn Fn() -> Option<MachineLoad> + Send + Sync>;
pub type PageFn = Arc<dyn Fn() -> Option<Arc<dyn PhonePageSource>> + Send + Sync>;
pub type PagesFn = Arc<dyn Fn() -> Vec<Arc<dyn PhonePageSource>> + Send + Sync>;
pub type LanAddressFn = Arc<dyn Fn() -> String + Send + Sync>;
pub type McpProbeFn = Arc<dyn Fn(String) -> ProbeFuture + Send + Sync>;
pub type McpCommandFn = Arc<dyn Fn(&str, &str) -> bool + Send + Sync>;
pub type HookFn = Arc<dyn Fn() + Send + Sync>;
pub type AsyncHookFn = Arc<dyn Fn() -> BoxFuture<'static, ()> + Send + Sync>;
pub type WakeSessionFn = Arc<dyn Fn(String) -> BoxFuture<'static, Option<HostRecord>> + Send + Sync>;

/// What the process plugs in after construction; every field may change while the server runs.
#[derive(Clone, Default)]
pub struct GatewayHooks {
    /// Starts a session for a phone and returns its host id; `None` when the request cannot be honoured. Unset is 501.
    pub start_session: Option<StartSessionFn>,
    /// A phone has a session in view. Unset is 501.
    pub mark_read: Option<IdFn>,
    /// A phone closed a session and ended it, by host id; false when there is no such host. Unset is 501.
    pub end_session: Option<IdFn>,
    /// Wakes a hibernated host on demand when a phone opens its attach socket.
    pub wake_session: Option<WakeSessionFn>,
    pub folders: Option<FoldersFn>,
    pub machine: Option<MachineFn>,
    /// The one page of this machine a phone may read, when `pages` is unset.
    pub page: Option<PageFn>,
    /// All dashboards a phone may open; the first non-direct one is also the legacy `/page`.
    pub pages: Option<PagesFn>,
    /// This machine's LAN address, for `/meta`'s `lan`; empty or unset when none is known.
    pub lan_address: Option<LanAddressFn>,
    pub mcp_probe: Option<McpProbeFn>,
    pub mcp_command_exists: Option<McpCommandFn>,
    pub quit_requested: Option<HookFn>,
    pub subscriber_connected: Option<HookFn>,
    /// Runs after a socket is authenticated and before it is registered, where a revoke used to slip through.
    pub before_register_for_tests: Option<AsyncHookFn>,
}

pub struct GatewayConfig {
    pub bind: IpAddr,
    /// The phone listener's port; below 0 starts none (see [`GatewayServer::set_mobile_listener`]).
    pub port: i32,
    /// The desktop listener's port, always on loopback; below 0 starts none.
    pub desktop_port: i32,
    pub devices: Arc<dyn DeviceRegistry>,
    pub catalog: CatalogFn,
    pub host_by_id: HostByIdFn,
    pub embedded: EmbeddedFn,
    pub admin_token: String,
    pub relay_key: String,
}

impl GatewayConfig {
    pub fn new(devices: Arc<dyn DeviceRegistry>, catalog: CatalogFn, host_by_id: HostByIdFn, admin_token: impl Into<String>) -> Self {
        Self {
            bind: IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            port: -1,
            desktop_port: -1,
            devices,
            catalog,
            host_by_id,
            embedded: Arc::new(|name| crate::wwwroot::get(name).map(<[u8]>::to_vec)),
            admin_token: admin_token.into(),
            relay_key: String::new(),
        }
    }
}

struct Connection {
    device_id: String,
    desktop: bool,
    events: Option<UnboundedSender<String>>,
    cancel: Cancel,
}

struct StaticAsset {
    content_type: &'static str,
    etag: String,
    raw: Vec<u8>,
    gzip: Vec<u8>,
}

struct StagedShare {
    id: String,
    created: DateTime<Utc>,
    text: String,
    files: Vec<(String, String, String)>,
}

struct Listening {
    cancel: Cancel,
    task: JoinHandle<()>,
}

pub struct GatewayServer {
    me: Weak<GatewayServer>,
    bind: IpAddr,
    requested_port: i32,
    requested_desktop_port: i32,
    devices: Arc<dyn DeviceRegistry>,
    catalog: CatalogFn,
    host_by_id: HostByIdFn,
    embedded: EmbeddedFn,
    admin_token: String,
    relay_key: RwLock<String>,
    hooks: RwLock<GatewayHooks>,
    desktop: RwLock<Option<Arc<dyn DesktopApi>>>,
    swarm_disk: RwLock<AgyDisk>,
    mcp_paths: RwLock<AgyMcpPaths>,
    connections: Mutex<HashMap<u64, Arc<Connection>>>,
    next_connection: AtomicU64,
    desktop_frames: Mutex<()>,
    desktop_claims: Mutex<i32>,
    mobile_switch: tokio::sync::Mutex<()>,
    shares: Mutex<Vec<StagedShare>>,
    static_cache: Mutex<HashMap<String, Arc<StaticAsset>>>,
    mobile_slots: Arc<Semaphore>,
    relay_slots: Arc<Semaphore>,
    /// Maps old host ids replaced by wake/restart to their successor so already-open mobile pages
    /// can keep reconnecting and calling `/swarm`, `/mcp`, and `/end`.
    host_redirects: Mutex<HashMap<String, String>>,
    /// Single-flight guard for concurrent mobile `/attach` wakes of the same hibernated host.
    waking: Mutex<HashMap<String, Arc<tokio::sync::watch::Receiver<Option<Result<HostRecord, ()>>>>>>,
    stop: Cancel,
    mobile: Mutex<Option<Listening>>,
    relay_listener: Mutex<Option<Listening>>,
    desktop_listener: Mutex<Option<Listening>>,
    port: AtomicU16,
    relay_port: AtomicU16,
    desktop_port: AtomicU16,
}

impl GatewayServer {
    pub fn new(config: GatewayConfig) -> Arc<Self> {
        Arc::new_cyclic(|me| Self {
            me: me.clone(),
            bind: config.bind,
            requested_port: config.port,
            requested_desktop_port: config.desktop_port,
            devices: config.devices,
            catalog: config.catalog,
            host_by_id: config.host_by_id,
            embedded: config.embedded,
            admin_token: config.admin_token,
            relay_key: RwLock::new(config.relay_key.trim().to_string()),
            hooks: RwLock::new(GatewayHooks::default()),
            desktop: RwLock::new(None),
            swarm_disk: RwLock::new(agy_swarm_board::default_disk()),
            mcp_paths: RwLock::new(agy_mcp::default_paths()),
            connections: Mutex::new(HashMap::new()),
            next_connection: AtomicU64::new(1),
            desktop_frames: Mutex::new(()),
            desktop_claims: Mutex::new(0),
            mobile_switch: tokio::sync::Mutex::new(()),
            shares: Mutex::new(Vec::new()),
            static_cache: Mutex::new(HashMap::new()),
            mobile_slots: Arc::new(Semaphore::new(MAX_MOBILE_CONNECTIONS)),
            relay_slots: Arc::new(Semaphore::new(MAX_RELAY_CONNECTIONS)),
            host_redirects: Mutex::new(HashMap::new()),
            waking: Mutex::new(HashMap::new()),
            stop: Cancel::new(),
            mobile: Mutex::new(None),
            relay_listener: Mutex::new(None),
            desktop_listener: Mutex::new(None),
            port: AtomicU16::new(0),
            relay_port: AtomicU16::new(0),
            desktop_port: AtomicU16::new(0),
        })
    }

    pub async fn start(&self) -> io::Result<()> {
        if self.requested_port >= 0 {
            self.start_mobile(self.requested_port as u16).await?;
        }
        if self.requested_desktop_port >= 0 {
            let listener = TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), self.requested_desktop_port as u16)).await?;
            self.desktop_port.store(listener.local_addr()?.port(), Ordering::SeqCst);
            let cancel = self.stop.child();
            let task = tokio::spawn(accept_loop(self.me.clone(), listener, ListenerKind::Desktop, cancel.clone()));
            *lock(&self.desktop_listener) = Some(Listening { cancel, task });
        }
        Ok(())
    }

    /// The phone listener's port; 0 while it is off.
    pub fn port(&self) -> u16 {
        self.port.load(Ordering::SeqCst)
    }

    /// The loopback-only relay listener's port; 0 while the phone side is off.
    pub fn relay_port(&self) -> u16 {
        self.relay_port.load(Ordering::SeqCst)
    }

    /// The loopback desktop listener's port; 0 when there is none.
    pub fn desktop_port(&self) -> u16 {
        self.desktop_port.load(Ordering::SeqCst)
    }

    pub fn subscribers(&self) -> usize {
        lock(&self.connections).values().filter(|c| c.events.is_some() && !c.desktop).count()
    }

    pub fn desktop_subscribers(&self) -> usize {
        lock(&self.connections).values().filter(|c| c.events.is_some() && c.desktop).count()
    }

    /// Desktop event sockets whose handshake completed and that have not closed.
    pub fn desktop_claimants(&self) -> i32 {
        *lock(&self.desktop_claims)
    }

    pub fn hooks(&self) -> std::sync::RwLockWriteGuard<'_, GatewayHooks> {
        self.hooks.write().unwrap_or_else(|e| e.into_inner())
    }

    fn hook(&self) -> GatewayHooks {
        self.hooks.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// What the desktop listener serves under `/desktop/`; `None` serves nothing there.
    pub fn set_desktop(&self, api: Option<Arc<dyn DesktopApi>>) {
        *self.desktop.write().unwrap_or_else(|e| e.into_inner()) = api;
    }

    fn desktop_api(&self) -> Option<Arc<dyn DesktopApi>> {
        self.desktop.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn set_swarm_disk(&self, disk: AgyDisk) {
        *self.swarm_disk.write().unwrap_or_else(|e| e.into_inner()) = disk;
    }

    pub fn set_mcp_paths(&self, paths: AgyMcpPaths) {
        *self.mcp_paths.write().unwrap_or_else(|e| e.into_inner()) = paths;
    }

    async fn start_mobile(&self, port: u16) -> io::Result<()> {
        let relay = TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)).await?;
        let listener = TcpListener::bind(SocketAddr::new(self.bind, port)).await?;
        self.port.store(listener.local_addr()?.port(), Ordering::SeqCst);
        self.relay_port.store(relay.local_addr()?.port(), Ordering::SeqCst);
        let cancel = self.stop.child();
        let mobile_task = tokio::spawn(accept_loop(self.me.clone(), listener, ListenerKind::Mobile, cancel.clone()));
        let relay_task = tokio::spawn(accept_loop(self.me.clone(), relay, ListenerKind::Relay, cancel.clone()));
        *lock(&self.mobile) = Some(Listening { cancel: cancel.clone(), task: mobile_task });
        *lock(&self.relay_listener) = Some(Listening { cancel, task: relay_task });
        Ok(())
    }

    async fn stop_mobile(&self) {
        let listening = lock(&self.mobile).take();
        let relay = lock(&self.relay_listener).take();
        self.port.store(0, Ordering::SeqCst);
        self.relay_port.store(0, Ordering::SeqCst);
        for c in self.connections_where(|c| !c.desktop) {
            c.cancel.cancel_with_close(GOING_AWAY, "gateway moving");
        }
        for l in [listening, relay].into_iter().flatten() {
            l.cancel.cancel_with_close(GOING_AWAY, "gateway moving");
            let _ = l.task.await;
        }
    }

    /// Turns the phone listener on, off, or onto another port, with the relay key it should accept. Phones on the
    /// old listener are cut and reconnect; the desktop listener and its sockets are untouched.
    pub async fn set_mobile_listener(&self, enabled: bool, port: u16, relay_key: &str) -> io::Result<()> {
        let _switch = self.mobile_switch.lock().await;
        self.stop_mobile().await;
        *self.relay_key.write().unwrap_or_else(|e| e.into_inner()) = relay_key.trim().to_string();
        if enabled && !self.stop.is_cancelled() {
            self.start_mobile(port).await?;
        }
        Ok(())
    }

    fn relay_key(&self) -> String {
        self.relay_key.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn connections_where(&self, keep: impl Fn(&Connection) -> bool) -> Vec<Arc<Connection>> {
        lock(&self.connections).values().filter(|c| keep(c)).cloned().collect()
    }

    fn register(&self, conn: Connection) -> (u64, Arc<Connection>) {
        let id = self.next_connection.fetch_add(1, Ordering::SeqCst);
        let conn = Arc::new(conn);
        lock(&self.connections).insert(id, conn.clone());
        (id, conn)
    }

    fn unregister(&self, id: u64) {
        lock(&self.connections).remove(&id);
    }

    /// Tells every listening phone the list now.
    pub fn catalog_changed(&self) {
        let frame = self.events_frame();
        for c in self.connections_where(|c| !c.desktop) {
            if let Some(tx) = &c.events {
                let _ = tx.send(frame.clone());
            }
        }
    }

    /// Each frame is built under one lock with the initial frames of a socket that connects, so a socket never ends
    /// on an older state than it was sent. `frame` must not broadcast.
    fn broadcast_desktop(&self, frame: impl FnOnce() -> String) {
        let _frames = lock(&self.desktop_frames);
        let targets = self.connections_where(|c| c.desktop && c.events.is_some());
        if targets.is_empty() {
            return;
        }
        let text = frame();
        for c in targets {
            if let Some(tx) = &c.events {
                let _ = tx.send(text.clone());
            }
        }
    }

    pub fn desktop_sessions_changed(&self) {
        if let Some(d) = self.desktop_api() {
            self.broadcast_desktop(|| d.sessions_frame());
        }
    }

    pub fn settings_changed(&self) {
        if let Some(d) = self.desktop_api() {
            self.broadcast_desktop(|| d.settings_frame());
        }
    }

    pub fn devices_changed(&self) {
        if let Some(d) = self.desktop_api() {
            self.broadcast_desktop(|| d.devices_frame());
        }
    }

    pub fn usage_changed(&self, usage: &UsageSnapshot) {
        self.broadcast_desktop(|| DesktopFrames::usage(usage));
    }

    pub fn pr_board_changed(&self, update: &PrBoardUpdate) {
        self.broadcast_desktop(|| DesktopFrames::prs(update));
    }

    pub fn machine_changed(&self) {
        let machine = self.machine();
        self.broadcast_desktop(|| DesktopFrames::machine(machine.as_ref()));
    }

    pub fn relay_changed(&self, status: Option<&RelayStatus>) {
        self.broadcast_desktop(|| DesktopFrames::relay(status));
    }

    fn record_redirect(&self, old_host_id: &str, new_host_id: &str) {
        if old_host_id.is_empty() || new_host_id.is_empty() || old_host_id.eq_ignore_ascii_case(new_host_id) {
            return;
        }
        let mut map = lock(&self.host_redirects);
        if map.len() >= 512 {
            map.clear();
        }
        map.insert(old_host_id.to_ascii_lowercase(), new_host_id.to_string());
    }

    fn resolve_host_id(&self, host_id: &str) -> String {
        let map = lock(&self.host_redirects);
        let mut cur = host_id.to_string();
        for _ in 0..8 {
            let Some(next) = map.get(&cur.to_ascii_lowercase()) else {
                break;
            };
            cur = next.clone();
        }
        cur
    }

    fn lookup_host(&self, host_id: &str) -> Option<HostRecord> {
        if let Some(h) = (self.host_by_id)(host_id) {
            return Some(h);
        }
        let resolved = self.resolve_host_id(host_id);
        if !resolved.eq_ignore_ascii_case(host_id) {
            return (self.host_by_id)(&resolved);
        }
        None
    }

    pub fn host_replaced(&self, old_host_id: &str, new_host_id: &str, host: Option<&DesktopSessionEntry>) {
        self.record_redirect(old_host_id, new_host_id);
        self.broadcast_desktop(|| DesktopFrames::host_replaced(old_host_id, new_host_id, host));
    }

    /// Forgets a device and cuts every socket it holds, so a revoked phone cannot keep typing.
    pub fn revoke(&self, device_id: &str) -> bool {
        if device_id == RELAY_DEVICE_ID {
            return false;
        }
        let removed = self.devices.revoke(device_id);
        for c in self.connections_where(|c| c.device_id == device_id) {
            c.cancel.cancel_with_close(REVOKED_CLOSE, "revoked");
        }
        if removed {
            self.devices_changed();
        }
        removed
    }

    /// Closes every socket and all listeners.
    pub async fn shutdown(&self) {
        for c in self.connections_where(|_| true) {
            c.cancel.cancel_with_close(GOING_AWAY, "gateway stopping");
        }
        self.stop.cancel();
        let mobile = lock(&self.mobile).take();
        let relay = lock(&self.relay_listener).take();
        let desktop = lock(&self.desktop_listener).take();
        for l in [mobile, relay, desktop].into_iter().flatten() {
            let _ = l.task.await;
        }
        self.port.store(0, Ordering::SeqCst);
        self.relay_port.store(0, Ordering::SeqCst);
    }

    fn machine(&self) -> Option<MachineLoad> {
        self.hook().machine.and_then(|m| m())
    }

    fn events_frame(&self) -> String {
        json!({ "type": "sessions", "sessions": (self.catalog)(), "machine": self.machine() }).to_string()
    }

    fn configured_pages(&self) -> Vec<Arc<dyn PhonePageSource>> {
        let hooks = self.hook();
        match hooks.pages {
            Some(pages) => pages(),
            None => hooks.page.and_then(|p| p()).into_iter().collect(),
        }
    }

    fn is_admin(&self, r: &Request) -> bool {
        token_matches(r.header("X-Admin-Token"), &self.admin_token)
    }

    async fn serve(
        self: Arc<Self>,
        mut tcp: TcpStream,
        remote: Option<SocketAddr>,
        kind: ListenerKind,
        listener_cancel: Cancel,
        _permit: Option<OwnedSemaphorePermit>,
    ) {
        let _ = tcp.set_nodelay(true);
        let Some(r) = mini_http::read_request_timeout(&mut tcp, mini_http::HEAD_TIMEOUT, &listener_cancel).await else { return };
        let _ = match kind {
            ListenerKind::Desktop => self.route_desktop(tcp, r, remote, &listener_cancel).await,
            ListenerKind::Mobile => self.route_mobile(tcp, r, remote, false, &listener_cancel).await,
            ListenerKind::Relay => self.route_mobile(tcp, r, remote, true, &listener_cancel).await,
        };
    }

    /// The phone side never reaches a desktop route, whatever it presents.
    async fn route_mobile(&self, mut s: TcpStream, r: Request, remote: Option<SocketAddr>, from_relay: bool, listener_cancel: &Cancel) -> io::Result<()> {
        if is_desktop_path(&r.path) {
            return mini_http::write_status_cancel(&mut s, 404, "Not Found", "", listener_cancel).await;
        }
        self.route(s, r, remote, from_relay, listener_cancel).await
    }

    /// Loopback peers with the admin token only: the token in the header, or for a WebSocket upgrade in the query,
    /// since a client library may not set headers on one. A native client sends no Origin; a browser page does, and
    /// is refused.
    async fn route_desktop(&self, mut s: TcpStream, r: Request, remote: Option<SocketAddr>, listener_cancel: &Cancel) -> io::Result<()> {
        if !remote_is_loopback(remote) || forwarded(&r) {
            return mini_http::write_status_cancel(&mut s, 403, "Forbidden", "", listener_cancel).await;
        }
        if r.method == "GET" && r.path == "/health" {
            return mini_http::write_status_cancel(&mut s, 204, "No Content", "", listener_cancel).await;
        }
        let admin = self.is_admin(&r) || (r.is_websocket_upgrade() && token_matches(r.query_value("adminToken").unwrap_or(""), &self.admin_token));
        if !admin {
            return mini_http::write_status_cancel(&mut s, 401, "Unauthorized", "", listener_cancel).await;
        }
        if r.is_websocket_upgrade() {
            if !r.header("Origin").is_empty() {
                return mini_http::write_status_cancel(&mut s, 403, "Forbidden", "", listener_cancel).await;
            }
            if r.path == "/desktop/events"
                && let Some(api) = self.desktop_api()
            {
                self.desktop_events(s, r, api, listener_cancel).await;
                return Ok(());
            }
            return mini_http::write_status_cancel(&mut s, 404, "Not Found", "", listener_cancel).await;
        }
        if is_desktop_path(&r.path) {
            let Some(api) = self.desktop_api() else {
                return mini_http::write_status_cancel(&mut s, 404, "Not Found", "", listener_cancel).await;
            };
            let Some(body) = mini_http::read_body_timeout(&mut s, &r, MAX_DESKTOP_BODY, mini_http::BODY_TIMEOUT, listener_cancel).await else {
                return Ok(());
            };
            let answer = api.handle_async(&r.method, &r.path, body).await;
            return match answer.json {
                None => mini_http::write_status_cancel(&mut s, answer.status, reason(answer.status), "", listener_cancel).await,
                Some(json) => mini_http::write_json_cancel(&mut s, answer.status, reason(answer.status), &json, listener_cancel).await,
            };
        }
        self.route(s, r, remote, false, listener_cancel).await
    }

    /// The first desktop socket claims the files and the last one to close releases them. Ownership changes raise
    /// the state service's events, which reach [`Self::broadcast_desktop`], so the claims lock is taken first and
    /// never while holding another.
    async fn desktop_events(&self, mut s: TcpStream, r: Request, api: Arc<dyn DesktopApi>, listener_cancel: &Cancel) {
        if mini_http::write_upgrade_cancel(&mut s, r.websocket_key(), listener_cancel).await.is_err() {
            return;
        }
        let ws = WebSocketStream::from_partially_read(s, r.leftover, Role::Server, None).await;
        let (tx, rx) = unbounded_channel();
        {
            let mut claims = lock(&self.desktop_claims);
            api.claim();
            *claims += 1;
        }
        let release = ReleaseOnDrop { server: self, api: api.clone() };
        let (id, conn) = {
            let _frames = lock(&self.desktop_frames);
            let registered = self.register(Connection { device_id: String::new(), desktop: true, events: Some(tx.clone()), cancel: self.stop.child() });
            for frame in api.initial_frames() {
                let _ = tx.send(frame);
            }
            registered
        };
        drop(tx);
        pump(ws, &conn, rx).await;
        self.unregister(id);
        drop(release);
    }

    async fn route(&self, mut s: TcpStream, r: Request, remote: Option<SocketAddr>, from_relay: bool, listener_cancel: &Cancel) -> io::Result<()> {
        let now = Utc::now();
        let is_forwarded = from_relay || forwarded(&r);
        let is_loopback = remote_is_loopback(remote);
        if r.method == "GET" && r.path == "/health" {
            return mini_http::write_status_cancel(&mut s, 204, "No Content", "", listener_cancel).await;
        }
        if r.method == "GET" && r.path == "/identity" {
            return mini_http::write_status_cancel(&mut s, 404, "Not Found", "", listener_cancel).await;
        }
        if is_forwarded && (r.path == "/pair" || r.path.starts_with("/admin/")) {
            return mini_http::write_status_cancel(&mut s, 404, "Not Found", "", listener_cancel).await;
        }
        match (r.method.as_str(), r.path.as_str()) {
            ("POST", "/pair") => return self.pair(&mut s, &r, now, listener_cancel).await,
            ("POST", "/admin/pair-code") => {
                if !is_loopback {
                    return mini_http::write_status_cancel(&mut s, 403, "Forbidden", "", listener_cancel).await;
                }
                if !self.is_admin(&r) {
                    return mini_http::write_status_cancel(&mut s, 401, "Unauthorized", "", listener_cancel).await;
                }
                let code = self.devices.issue_pairing_code(now);
                let body = json!({ "code": code, "expiresAtUtc": self.devices.code_expires_utc().map(utc_text) });
                return mini_http::write_json_cancel(&mut s, 200, "OK", &body.to_string(), listener_cancel).await;
            }
            ("POST", "/admin/quit") => {
                if !is_loopback {
                    return mini_http::write_status_cancel(&mut s, 403, "Forbidden", "", listener_cancel).await;
                }
                if !self.is_admin(&r) {
                    return mini_http::write_status_cancel(&mut s, 401, "Unauthorized", "", listener_cancel).await;
                }
                mini_http::write_status_cancel(&mut s, 204, "No Content", "", listener_cancel).await?;
                if let Some(quit) = self.hook().quit_requested {
                    quit();
                }
                return Ok(());
            }
            _ => {}
        }

        if r.method == "GET"
            && let Some(file) = r.path.strip_prefix("/mobile/")
        {
            return self.serve_static(&mut s, &r, file, listener_cancel).await;
        }

        let presented = bearer_token(&r);
        let (device, presented_relay_key) = if from_relay && key_matches(presented.as_deref().unwrap_or(""), &self.relay_key()) {
            (Some(relay_device()), presented.as_deref().map(|k| k.trim().to_string()))
        } else {
            (self.devices.authenticate(presented.as_deref(), now), None)
        };
        let admin = !is_forwarded && is_loopback && self.is_admin(&r);
        if r.is_websocket_upgrade() {
            let Some(device) = device else {
                return mini_http::write_status_cancel(&mut s, 401, "Unauthorized", "", listener_cancel).await;
            };
            if !origin_allowed_for(&r, from_relay) {
                return mini_http::write_status_cancel(&mut s, 403, "Forbidden", "", listener_cancel).await;
            }
            if r.path == "/events" {
                self.events(s, r, device, presented_relay_key, listener_cancel).await;
                return Ok(());
            }
            if let Some(c) = re(&ATTACH, r"^/sessions/([A-Za-z0-9]+)/attach$").captures(&r.path) {
                let host_id = c[1].to_string();
                return self.attach(s, r, device, presented_relay_key, &host_id, listener_cancel).await;
            }
            return mini_http::write_status_cancel(&mut s, 404, "Not Found", "", listener_cancel).await;
        }

        if device.is_none() && !admin {
            return mini_http::write_status_cancel(&mut s, 401, "Unauthorized", "", listener_cancel).await;
        }
        match (r.method.as_str(), r.path.as_str()) {
            ("GET", "/sessions") => {
                let list = serde_json::to_string(&(self.catalog)()).unwrap_or_else(|_| "[]".into());
                return mini_http::write_json_cancel(&mut s, 200, "OK", &list, listener_cancel).await;
            }
            ("GET", "/meta") => {
                let include_direct = from_relay || (is_loopback && !is_forwarded);
                return mini_http::write_json_cancel(&mut s, 200, "OK", &self.meta_json(is_forwarded, include_direct), listener_cancel).await;
            }
            ("POST", "/sessions") => return self.start_session(&mut s, &r, listener_cancel).await,
            ("POST", "/read") => return self.read(&mut s, &r, listener_cancel).await,
            ("POST", "/share") => return self.stage_share(&mut s, &r, listener_cancel).await,
            ("GET", "/share/latest") => return self.take_share(&mut s, None, listener_cancel).await,
            ("GET", "/devices") => {
                let list: Vec<DeviceInfo> = DesktopFrames::device_list(&self.devices.devices());
                return mini_http::write_json_cancel(&mut s, 200, "OK", &serde_json::to_string(&list).unwrap_or_else(|_| "[]".into()), listener_cancel).await;
            }
            _ => {}
        }
        if r.path == "/page" || r.path.starts_with("/page/") {
            let Some(page) = self.configured_pages().into_iter().find(|p| !p.is_direct()) else {
                if r.method != "GET" && r.method != "POST" {
                    return mini_http::write_status_cancel(&mut s, 405, "Method Not Allowed", "", listener_cancel).await;
                }
                return mini_http::write_status_cancel(&mut s, 404, "Not Found", "", listener_cancel).await;
            };
            return serve_page(&mut s, &r, &*page, listener_cancel).await;
        }
        if let Some(c) = re(&PAGES, r"^/pages/([a-z0-9-]+)(?:/.*)?$").captures(&r.path) {
            let page_id = &c[1];
            let Some(page) = self.configured_pages().into_iter().find(|p| !p.is_direct() && p.id() == page_id) else {
                if r.method != "GET" && r.method != "POST" {
                    return mini_http::write_status_cancel(&mut s, 405, "Method Not Allowed", "", listener_cancel).await;
                }
                return mini_http::write_status_cancel(&mut s, 404, "Not Found", "", listener_cancel).await;
            };
            return serve_page(&mut s, &r, &*page, listener_cancel).await;
        }
        if let Some(c) = re(&SWARM, r"^/sessions/([A-Za-z0-9]+)/swarm(?:/(member))?$").captures(&r.path) {
            let member = c.get(2).is_some();
            let host_id = c[1].to_string();
            return self.swarm(&mut s, &r, &host_id, member, listener_cancel).await;
        }
        if let Some(c) = re(&MCP, r"^/sessions/([A-Za-z0-9]+)/mcp$").captures(&r.path) {
            let host_id = c[1].to_string();
            return self.mcp(&mut s, &r, &host_id, listener_cancel).await;
        }
        if r.method == "POST"
            && let Some(c) = re(&END, r"^/sessions/([A-Za-z0-9]+)/end$").captures(&r.path)
        {
            let Some(end) = self.hook().end_session else {
                return mini_http::write_status_cancel(&mut s, 501, "Not Implemented", "", listener_cancel).await;
            };
            let target = self.resolve_host_id(&c[1]);
            return if end(&c[1]) || (!target.eq_ignore_ascii_case(&c[1]) && end(&target)) {
                mini_http::write_status_cancel(&mut s, 204, "No Content", "", listener_cancel).await
            } else {
                mini_http::write_status_cancel(&mut s, 404, "Not Found", "", listener_cancel).await
            };
        }
        if r.method == "GET"
            && let Some(c) = re(&SHARE, r"^/share/([A-Za-z0-9-]+)$").captures(&r.path)
        {
            return self.take_share(&mut s, Some(&c[1]), listener_cancel).await;
        }
        if r.method == "DELETE"
            && let Some(c) = re(&DEVICE, r"^/devices/([A-Za-z0-9]+)$").captures(&r.path)
        {
            return if self.revoke(&c[1]) {
                mini_http::write_status_cancel(&mut s, 204, "No Content", "", listener_cancel).await
            } else {
                mini_http::write_status_cancel(&mut s, 404, "Not Found", "", listener_cancel).await
            };
        }
        mini_http::write_status_cancel(&mut s, 404, "Not Found", "", listener_cancel).await
    }

    fn meta_json(&self, is_forwarded: bool, include_direct_tokens: bool) -> String {
        let hooks = self.hook();
        let pages = self.configured_pages();
        let legacy = pages.iter().find(|p| !p.is_direct());
        let listed: Option<Vec<Value>> = (!pages.is_empty()).then(|| {
            pages
                .iter()
                .map(|p| {
                    let mut obj = json!({
                        "id": p.id(),
                        "name": p.name(),
                        "icon": p.icon(),
                        "url": p.is_direct().then(|| p.url()),
                        "authPath": include_direct_tokens.then(|| p.auth_path()).flatten(),
                        "token": include_direct_tokens.then(|| p.auth_token()).flatten(),
                    });
                    if p.is_interactive() {
                        obj["interactive"] = json!(true);
                    }
                    obj
                })
                .collect()
        });
        json!({
            "folders": hooks.folders.map(|f| f()).unwrap_or_default(),
            "providers": PROVIDERS,
            "machine": hooks.machine.and_then(|m| m()),
            "lan": if is_forwarded { None } else { self.lan_base(hooks.lan_address.as_ref()) },
            "page": legacy.map(|p| json!({ "name": p.name() })),
            "pages": listed,
        })
        .to_string()
    }

    fn lan_base(&self, lan_address: Option<&LanAddressFn>) -> Option<String> {
        let port = self.port();
        if port == 0 {
            return None;
        }
        let address = lan_address.map(|f| f()).unwrap_or_default();
        if address.trim().is_empty() || address.starts_with("127.") {
            return None;
        }
        Some(format!("http://{address}:{port}"))
    }

    async fn start_session(&self, s: &mut TcpStream, r: &Request, listener_cancel: &Cancel) -> io::Result<()> {
        let Some(start) = self.hook().start_session else {
            return mini_http::write_json_cancel(s, 501, "Not Implemented", r#"{"error":"starting sessions is off"}"#, listener_cancel).await;
        };
        let Some(body) = mini_http::read_body_timeout(s, r, MAX_BODY, mini_http::BODY_TIMEOUT, listener_cancel).await else {
            return Ok(());
        };
        let request = match serde_json::from_slice::<Value>(&body) {
            Ok(v @ Value::Object(_)) => serde_json::from_value::<StartRequest>(v).ok(),
            _ => None,
        };
        let Some(request) = request.filter(|q| !q.provider.trim().is_empty()) else {
            return mini_http::write_json_cancel(s, 400, "Bad Request", r#"{"error":"provider and cwd are required"}"#, listener_cancel).await;
        };
        match start(request) {
            None => mini_http::write_json_cancel(s, 400, "Bad Request", r#"{"error":"unknown provider or folder"}"#, listener_cancel).await,
            Some(host_id) => mini_http::write_json_cancel(s, 201, "Created", &json!({ "hostId": host_id }).to_string(), listener_cancel).await,
        }
    }

    /// `POST /read {"sessionId": "..."}`: the phone opened that session, so it is read on every screen.
    async fn read(&self, s: &mut TcpStream, r: &Request, listener_cancel: &Cancel) -> io::Result<()> {
        let Some(mark) = self.hook().mark_read else {
            return mini_http::write_status_cancel(s, 501, "Not Implemented", "", listener_cancel).await;
        };
        let Some(body) = mini_http::read_body_timeout(s, r, MAX_BODY, mini_http::BODY_TIMEOUT, listener_cancel).await else {
            return Ok(());
        };
        let session_id = match serde_json::from_slice::<Value>(&body) {
            Ok(Value::Object(o)) => o.get("sessionId").and_then(Value::as_str).unwrap_or("").to_string(),
            _ => String::new(),
        };
        if session_id.is_empty() || session_id.chars().count() > 128 {
            return mini_http::write_status_cancel(s, 400, "Bad Request", "", listener_cancel).await;
        }
        mark(&session_id);
        mini_http::write_status_cancel(s, 204, "No Content", "", listener_cancel).await
    }

    /// `POST /share`: stages shared files and text from the iOS share extension so the app can attach them to the
    /// most recent chat.
    async fn stage_share(&self, s: &mut TcpStream, r: &Request, listener_cancel: &Cancel) -> io::Result<()> {
        if r.header("Content-Length").trim().parse::<u64>().is_ok_and(|l| l > MAX_SHARE_BODY as u64) {
            return mini_http::write_json_cancel(s, 413, "Payload Too Large", r#"{"error":"share payload too large"}"#, listener_cancel).await;
        }
        let Some(body) = mini_http::read_body_timeout(s, r, MAX_SHARE_BODY, mini_http::BODY_TIMEOUT, listener_cancel).await else {
            return Ok(());
        };
        let root = match serde_json::from_slice::<Value>(&body) {
            Ok(Value::Object(o)) => o,
            _ => return mini_http::write_status_cancel(s, 400, "Bad Request", "", listener_cancel).await,
        };
        let text = root.get("text").and_then(Value::as_str).unwrap_or("").trim().to_string();
        let mut files = Vec::new();
        if let Some(Value::Array(list)) = root.get("files") {
            for item in list {
                let Value::Object(item) = item else { continue };
                let field = |k: &str| item.get(k).and_then(Value::as_str).unwrap_or("").to_string();
                let (name, media_type, data) = (field("name").trim().to_string(), field("mediaType").trim().to_string(), field("data"));
                if !media_type.is_empty() && !data.is_empty() {
                    files.push((name, media_type, data));
                }
            }
        }
        if text.is_empty() && files.is_empty() {
            return mini_http::write_json_cancel(s, 400, "Bad Request", r#"{"error":"nothing to share"}"#, listener_cancel).await;
        }
        let id = uuid::Uuid::new_v4().simple().to_string();
        let now = Utc::now();
        {
            let mut shares = lock(&self.shares);
            shares.retain(|x| now - x.created <= SHARE_TTL);
            while shares.len() >= MAX_STAGED_SHARES {
                shares.remove(0);
            }
            shares.push(StagedShare { id: id.clone(), created: now, text, files });
        }
        mini_http::write_json_cancel(s, 201, "Created", &json!({ "id": id }).to_string(), listener_cancel).await
    }

    async fn take_share(&self, s: &mut TcpStream, id: Option<&str>, listener_cancel: &Cancel) -> io::Result<()> {
        let now = Utc::now();
        let found = {
            let mut shares = lock(&self.shares);
            shares.retain(|x| now - x.created <= SHARE_TTL);
            let idx = match id {
                None => shares.len().checked_sub(1),
                Some(id) => shares.iter().position(|x| x.id.eq_ignore_ascii_case(id)),
            };
            idx.map(|i| shares.remove(i))
        };
        let Some(found) = found else {
            return if id.is_none() {
                mini_http::write_status_cancel(s, 204, "No Content", "", listener_cancel).await
            } else {
                mini_http::write_status_cancel(s, 404, "Not Found", "", listener_cancel).await
            };
        };
        let files: Vec<Value> = found.files.iter().map(|(n, m, d)| json!({ "name": n, "mediaType": m, "data": d })).collect();
        mini_http::write_json_cancel(s, 200, "OK", &json!({ "id": found.id, "text": found.text, "files": files }).to_string(), listener_cancel).await
    }

    async fn pair(&self, s: &mut TcpStream, r: &Request, now: DateTime<Utc>, listener_cancel: &Cancel) -> io::Result<()> {
        let Some(body) = mini_http::read_body_timeout(s, r, MAX_BODY, mini_http::BODY_TIMEOUT, listener_cancel).await else {
            return Ok(());
        };
        let (mut code, mut name) = (String::new(), String::new());
        if let Ok(Value::Object(o)) = serde_json::from_slice::<Value>(&body) {
            code = o.get("code").and_then(Value::as_str).unwrap_or("").to_string();
            name = o.get("deviceName").and_then(Value::as_str).unwrap_or("").to_string();
        }
        let Some((token, device)) = self.devices.redeem(&code, &name, now) else {
            return mini_http::write_json_cancel(s, 403, "Forbidden", r#"{"error":"bad code"}"#, listener_cancel).await;
        };
        self.devices_changed();
        mini_http::write_json_cancel(s, 200, "OK", &json!({ "token": token, "deviceId": device.id }).to_string(), listener_cancel).await
    }

    async fn serve_static(&self, s: &mut TcpStream, r: &Request, file: &str, listener_cancel: &Cancel) -> io::Result<()> {
        if !re(&SAFE_FILE, r"^[A-Za-z0-9._-]+$").is_match(file) {
            return mini_http::write_status_cancel(s, 404, "Not Found", "", listener_cancel).await;
        }
        let Some(asset) = self.static_asset(file) else {
            return mini_http::write_status_cancel(s, 404, "Not Found", "", listener_cancel).await;
        };
        let common = format!("ETag: {}\r\nCache-Control: no-cache\r\nVary: Accept-Encoding\r\n", asset.etag);
        if etag_matches(r.header("If-None-Match"), &asset.etag) {
            return mini_http::write_status_cancel(s, 304, "Not Modified", &common, listener_cancel).await;
        }
        let gzip = accepts_gzip(r.header("Accept-Encoding")) && asset.gzip.len() < asset.raw.len();
        let (payload, extra) = if gzip { (&asset.gzip, format!("{common}Content-Encoding: gzip\r\n")) } else { (&asset.raw, common) };
        mini_http::write_body_cancel(s, 200, "OK", asset.content_type, payload, &extra, listener_cancel).await
    }

    fn static_asset(&self, file: &str) -> Option<Arc<StaticAsset>> {
        if let Some(cached) = lock(&self.static_cache).get(file) {
            return Some(cached.clone());
        }
        let raw = (self.embedded)(file)?;
        let digest = Sha256::digest(&raw);
        let etag = format!("\"{}\"", hex_lower(&digest[..8]));
        let gzip = {
            use std::io::Write;
            let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
            enc.write_all(&raw).ok()?;
            enc.finish().ok()?
        };
        let ext = file.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
        let content_type = match ext.as_str() {
            "html" => "text/html; charset=utf-8",
            "js" => "text/javascript; charset=utf-8",
            "css" => "text/css; charset=utf-8",
            _ => "application/octet-stream",
        };
        let built = Arc::new(StaticAsset { content_type, etag, raw, gzip });
        Some(lock(&self.static_cache).entry(file.to_string()).or_insert(built).clone())
    }

    async fn swarm(&self, s: &mut TcpStream, r: &Request, host_id: &str, member: bool, listener_cancel: &Cancel) -> io::Result<()> {
        if r.method != "GET" {
            return mini_http::write_status_cancel(s, 405, "Method Not Allowed", "", listener_cancel).await;
        }
        let Some(host) = self.lookup_host(host_id).filter(|h| h.provider.eq_ignore_ascii_case("Agy")) else {
            return mini_http::write_status_cancel(s, 404, "Not Found", "", listener_cancel).await;
        };
        let etag = r.query_value("etag").map(str::to_string);
        let disk = self.swarm_disk.read().unwrap_or_else(|e| e.into_inner()).clone();
        if member {
            let conversation = r.query_value("conversation").unwrap_or("").to_string();
            let read = tokio::task::spawn_blocking(move || agy_swarm_board::read_member(&disk, &host.session_id, &conversation, etag.as_deref()));
            return match read.await.ok().flatten() {
                None => mini_http::write_status_cancel(s, 404, "Not Found", "", listener_cancel).await,
                Some(json) => mini_http::write_json_cancel(s, 200, "OK", &json, listener_cancel).await,
            };
        }
        let read = tokio::task::spawn_blocking(move || agy_swarm_board::read_board(&disk, &host.session_id, etag.as_deref()));
        let board = read.await.unwrap_or_else(|_| "{}".into());
        mini_http::write_json_cancel(s, 200, "OK", &board, listener_cancel).await
    }

    async fn mcp(&self, s: &mut TcpStream, r: &Request, host_id: &str, listener_cancel: &Cancel) -> io::Result<()> {
        if r.method != "GET" && r.method != "POST" {
            return mini_http::write_status_cancel(s, 405, "Method Not Allowed", "", listener_cancel).await;
        }
        let Some(host) = self.lookup_host(host_id).filter(|h| h.provider.eq_ignore_ascii_case("Agy")) else {
            return mini_http::write_status_cancel(s, 404, "Not Found", "", listener_cancel).await;
        };
        let do_probe = r.query_value("probe") != Some("0");
        let paths = self.mcp_paths.read().unwrap_or_else(|e| e.into_inner()).clone();
        if r.method == "POST" {
            let Some(raw) = mini_http::read_body_timeout(s, r, MAX_BODY, mini_http::BODY_TIMEOUT, listener_cancel).await else {
                return Ok(());
            };
            let body = String::from_utf8_lossy(&raw).into_owned();
            let (p, cwd) = (paths.clone(), host.cwd.clone());
            let (ok, error, _) = tokio::task::spawn_blocking(move || agy_mcp::mutate(&p, &cwd, &body))
                .await
                .unwrap_or_else(|e| (false, e.to_string(), String::new()));
            if !ok {
                return mini_http::write_json_cancel(s, 400, "Bad Request", &json!({ "error": error }).to_string(), listener_cancel).await;
            }
        }
        let hooks = self.hook();
        let probe = hooks.mcp_probe.as_deref().map(|p| p as &(dyn Fn(String) -> ProbeFuture + Send + Sync));
        let exists = hooks.mcp_command_exists.as_deref().map(|c| c as &(dyn Fn(&str, &str) -> bool + Send + Sync));
        let snapshot = tokio::select! {
            biased;
            _ = listener_cancel.cancelled() => return Ok(()),
            snap = agy_mcp::read_snapshot_async(&paths, &host.cwd, do_probe, probe, exists) => snap,
        };
        mini_http::write_json_cancel(s, 200, "OK", &snapshot, listener_cancel).await
    }

    async fn events(&self, mut s: TcpStream, r: Request, device: PairedDevice, presented_relay_key: Option<String>, listener_cancel: &Cancel) {
        if listener_cancel.is_cancelled() || mini_http::write_upgrade_cancel(&mut s, r.websocket_key(), listener_cancel).await.is_err() {
            return;
        }
        let mut ws = WebSocketStream::from_partially_read(s, r.leftover, Role::Server, None).await;
        let (tx, rx) = unbounded_channel();
        if let Some(before) = self.hook().before_register_for_tests {
            before().await;
        }
        let (id, conn) = self.register(Connection { device_id: device.id, desktop: false, events: Some(tx.clone()), cancel: listener_cancel.child() });
        if self.still_paired(&conn, presented_relay_key.as_deref(), &mut ws).await {
            let _ = tx.send(self.events_frame());
            drop(tx);
            if let Some(connected) = self.hook().subscriber_connected {
                connected();
            }
            pump(ws, &conn, rx).await;
        }
        self.unregister(id);
    }

    async fn wake_single_flight(&self, host_id: &str) -> Option<HostRecord> {
        struct WakingGuard<'a> {
            map: &'a Mutex<HashMap<String, Arc<tokio::sync::watch::Receiver<Option<Result<HostRecord, ()>>>>>>,
            key: String,
        }
        impl Drop for WakingGuard<'_> {
            fn drop(&mut self) {
                lock(self.map).remove(&self.key);
            }
        }

        enum WakeRole<'a> {
            Wait(tokio::sync::watch::Receiver<Option<Result<HostRecord, ()>>>),
            Lead(tokio::sync::watch::Sender<Option<Result<HostRecord, ()>>>, WakingGuard<'a>),
        }

        let key = host_id.to_ascii_lowercase();
        let role = {
            let mut map = lock(&self.waking);
            if let Some(rx_arc) = map.get(&key) {
                WakeRole::Wait((**rx_arc).clone())
            } else {
                let (tx, rx) = tokio::sync::watch::channel(None);
                map.insert(key.clone(), Arc::new(rx));
                WakeRole::Lead(tx, WakingGuard { map: &self.waking, key })
            }
        };
        let (tx, _guard) = match role {
            WakeRole::Wait(mut rx) => {
                let _ = rx.wait_for(|v| v.is_some()).await;
                return rx.borrow().clone().and_then(Result::ok);
            }
            WakeRole::Lead(tx, guard) => (tx, guard),
        };
        let Some(wake) = self.hook().wake_session else {
            let _ = tx.send(Some(Err(())));
            return None;
        };
        let woken = wake(host_id.to_string()).await.filter(|w| !w.has_exited() && w.port > 0);
        if let Some(ref w) = woken {
            self.record_redirect(host_id, &w.id);
        }
        let _ = tx.send(Some(woken.clone().ok_or(())));
        woken
    }

    async fn attach(
        &self,
        mut s: TcpStream,
        r: Request,
        device: PairedDevice,
        presented_relay_key: Option<String>,
        host_id: &str,
        listener_cancel: &Cancel,
    ) -> io::Result<()> {
        let mut host = match self.lookup_host(host_id) {
            Some(h) if !h.has_exited() => h,
            _ => return mini_http::write_status_cancel(&mut s, 404, "Not Found", "", listener_cancel).await,
        };
        if host.hibernated {
            if self.hook().wake_session.is_none() {
                return mini_http::write_json_cancel(&mut s, 503, "Service Unavailable", r#"{"error":"session is hibernated"}"#, listener_cancel)
                    .await;
            }
            host = match self.wake_single_flight(&host.id).await {
                Some(woken) => woken,
                None => {
                    return mini_http::write_json_cancel(
                        &mut s,
                        503,
                        "Service Unavailable",
                        r#"{"error":"could not wake hibernated session"}"#,
                        listener_cancel,
                    )
                    .await;
                }
            };
        }
        if host.protocol < 4 {
            return mini_http::write_json_cancel(&mut s, 409, "Conflict", r#"{"error":"restart from the desktop to open here"}"#, listener_cancel).await;
        }
        if listener_cancel.is_cancelled() {
            return Ok(());
        }
        let after = r.query_value("after").and_then(|a| a.parse::<i64>().ok()).unwrap_or(0);
        mini_http::write_upgrade_cancel(&mut s, r.websocket_key(), listener_cancel).await?;
        let mut ws = WebSocketStream::from_partially_read(s, r.leftover, Role::Server, None).await;
        if let Some(before) = self.hook().before_register_for_tests {
            before().await;
        }
        let (id, conn) = self.register(Connection { device_id: device.id, desktop: false, events: None, cancel: listener_cancel.child() });
        if self.still_paired(&conn, presented_relay_key.as_deref(), &mut ws).await {
            let _ = attach_relay::run(ws, &host, after, &conn.cancel).await;
        }
        self.unregister(id);
        Ok(())
    }

    /// A revoke, relay-key rotation, or mobile-listener stop between authentication and registration would miss this
    /// socket; checked again once it is registered.
    async fn still_paired(&self, conn: &Connection, presented_relay_key: Option<&str>, ws: &mut WebSocketStream<TcpStream>) -> bool {
        let paired = if conn.device_id == RELAY_DEVICE_ID {
            presented_relay_key.is_some_and(|k| key_matches(k, &self.relay_key()))
        } else {
            self.devices.devices().iter().any(|d| d.id == conn.device_id)
        };
        if !paired {
            attach_relay::close_socket(ws, REVOKED_CLOSE, "revoked").await;
            return false;
        }
        if conn.cancel.is_cancelled() {
            let (code, reason) = conn.cancel.close_frame().unwrap_or((GOING_AWAY, "gateway moving".into()));
            attach_relay::close_socket(ws, code, &reason).await;
            return false;
        }
        true
    }
}

impl Drop for GatewayServer {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

struct ReleaseOnDrop<'a> {
    server: &'a GatewayServer,
    api: Arc<dyn DesktopApi>,
}

impl Drop for ReleaseOnDrop<'_> {
    fn drop(&mut self) {
        let mut claims = lock(&self.server.desktop_claims);
        *claims -= 1;
        if *claims == 0 {
            self.api.release();
        }
    }
}

async fn accept_loop(server: Weak<GatewayServer>, listener: TcpListener, kind: ListenerKind, cancel: Cancel) {
    loop {
        let accepted = tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            a = listener.accept() => a,
        };
        let Ok((tcp, remote)) = accepted else { continue };
        let Some(server) = server.upgrade() else { break };
        let permit = match kind {
            ListenerKind::Desktop => None,
            ListenerKind::Mobile => {
                let Ok(permit) = server.mobile_slots.clone().try_acquire_owned() else {
                    drop(tcp);
                    continue;
                };
                Some(permit)
            }
            ListenerKind::Relay => {
                let Ok(permit) = server.relay_slots.clone().try_acquire_owned() else {
                    drop(tcp);
                    continue;
                };
                Some(permit)
            }
        };
        tokio::spawn(server.serve(tcp, Some(remote), kind, cancel.clone(), permit));
    }
}

/// Sends what is queued for the socket until either side closes; what the client sends is read and dropped.
async fn pump(mut ws: WebSocketStream<TcpStream>, conn: &Connection, mut rx: UnboundedReceiver<String>) {
    let mut keep_alive = tokio::time::interval_at(tokio::time::Instant::now() + KEEP_ALIVE, KEEP_ALIVE);
    loop {
        tokio::select! {
            biased;
            _ = conn.cancel.cancelled() => break,
            frame = rx.recv() => match frame {
                Some(frame) => if ws.send(Message::text(frame)).await.is_err() { return },
                None => break,
            },
            incoming = ws.next() => match incoming {
                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                Some(Ok(_)) => {}
            },
            _ = keep_alive.tick() => if ws.send(Message::Pong(Default::default())).await.is_err() { return },
        }
    }
    let (code, reason) = conn.cancel.close_frame().unwrap_or((1000, "bye".into()));
    attach_relay::close_socket(&mut ws, code, &reason).await;
}

async fn serve_page(s: &mut TcpStream, r: &Request, page: &dyn PhonePageSource, listener_cancel: &Cancel) -> io::Result<()> {
    match r.method.as_str() {
        "GET" => {
            let answer = tokio::select! {
                biased;
                _ = listener_cancel.cancelled() => return Ok(()),
                a = page.read(&r.path) => a,
            };
            write_page(s, &answer, listener_cancel).await
        }
        "POST" => {
            if !page.is_interactive() {
                return mini_http::write_status_cancel(s, 405, "Method Not Allowed", "", listener_cancel).await;
            }
            if r.header("Content-Length")
                .trim()
                .parse::<usize>()
                .is_ok_and(|n| n > crate::phone_page::MOST_BYTES)
            {
                return mini_http::write_status_cancel(s, 413, "Payload Too Large", "", listener_cancel).await;
            }
            let Some(body) = mini_http::read_body_timeout(s, r, crate::phone_page::MOST_BYTES, mini_http::BODY_TIMEOUT, listener_cancel).await else {
                return Ok(());
            };
            let answer = tokio::select! {
                biased;
                _ = listener_cancel.cancelled() => return Ok(()),
                a = page.post(&r.path, r.headers(), &body) => a,
            };
            write_page(s, &answer, listener_cancel).await
        }
        _ => mini_http::write_status_cancel(s, 405, "Method Not Allowed", "", listener_cancel).await,
    }
}

async fn write_page(s: &mut TcpStream, answer: &PageAnswer, listener_cancel: &Cancel) -> io::Result<()> {
    let reason = match answer.status {
        200 => "OK",
        201 => "Created",
        202 => "Accepted",
        204 => "No Content",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        413 => "Payload Too Large",
        422 => "Unprocessable Entity",
        _ => "Bad Gateway",
    };
    mini_http::write_body_cancel(s, answer.status, reason, &answer.content_type, &answer.body, "", listener_cancel).await
}

fn relay_device() -> PairedDevice {
    PairedDevice {
        id: RELAY_DEVICE_ID.into(),
        name: "Relay".into(),
        token_hash: String::new(),
        paired_at_utc: DateTime::UNIX_EPOCH,
        last_seen_utc: DateTime::UNIX_EPOCH,
    }
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        202 => "Accepted",
        204 => "No Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        _ => "Error",
    }
}

pub fn is_desktop_path(path: &str) -> bool {
    path.eq_ignore_ascii_case("/desktop") || path.get(..9).is_some_and(|p| p.eq_ignore_ascii_case("/desktop/"))
}

fn bearer_token(r: &Request) -> Option<String> {
    let auth = r.header("Authorization");
    if auth.get(..7).is_some_and(|p| p.eq_ignore_ascii_case("Bearer ")) {
        return Some(auth[7..].trim().to_string());
    }
    r.query_value("token").map(str::to_string)
}

/// Compared in constant time; an empty token on either side never matches.
fn token_matches(presented: &str, expected: &str) -> bool {
    fixed_time_eq(presented.as_bytes(), expected.as_bytes())
}

/// The relay key compared in constant time after trimming; an empty key on either side never matches.
pub fn key_matches(presented: &str, key: &str) -> bool {
    fixed_time_eq(presented.trim().as_bytes(), key.trim().as_bytes())
}

fn remote_is_loopback(remote: Option<SocketAddr>) -> bool {
    remote.is_some_and(|a| a.ip().to_canonical().is_loopback())
}

/// Caddy on the relay adds this; nothing on the LAN does.
pub fn forwarded(r: &Request) -> bool {
    !r.header("X-Forwarded-For").is_empty()
}

/// A page may only open sockets to the host it was served from; behind the relay that host speaks https, which the
/// proxy says in `X-Forwarded-Proto`.
pub fn origin_allowed(r: &Request) -> bool {
    origin_allowed_for(r, false)
}

fn origin_allowed_for(r: &Request, from_relay: bool) -> bool {
    let origin = r.header("Origin");
    if origin.is_empty() {
        return true;
    }
    let proto = r.header("X-Forwarded-Proto");
    let scheme = if proto.is_empty() {
        if from_relay { "https" } else { "http" }
    } else {
        proto
    };
    origin.eq_ignore_ascii_case(&format!("{scheme}://{}", r.header("Host")))
}

pub fn etag_matches(header: &str, etag: &str) -> bool {
    header.split(',').map(str::trim).filter(|t| !t.is_empty()).any(|raw| raw == "*" || raw.strip_prefix("W/").map_or(raw, str::trim) == etag)
}

pub fn accepts_gzip(header: &str) -> bool {
    for part in header.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        let (encoding, params) = match part.split_once(';') {
            Some((e, p)) => (e.trim(), Some(p)),
            None => (part, None),
        };
        if !encoding.eq_ignore_ascii_case("gzip") {
            continue;
        }
        let Some(params) = params else { return true };
        for param in params.split(';').map(str::trim).filter(|p| !p.is_empty()) {
            if param.get(..2).is_some_and(|p| p.eq_ignore_ascii_case("q="))
                && param[2..].trim().parse::<f64>().is_ok_and(|q| q <= 0.0)
            {
                return false;
            }
        }
        return true;
    }
    false
}

/// Lower-case hex HMAC-SHA256 of the nonce under the trimmed key; the phone computes the same.
pub fn proof(nonce: &str, key: &str) -> String {
    hex_lower(&hmac_sha256(key.trim().as_bytes(), nonce.as_bytes()))
}

fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
    const BLOCK: usize = 64;
    let mut k = [0u8; BLOCK];
    if key.len() > BLOCK {
        k[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        k[..key.len()].copy_from_slice(key);
    }
    let mut inner = Sha256::new();
    inner.update(k.map(|b| b ^ 0x36));
    inner.update(message);
    let inner = inner.finalize();
    let mut outer = Sha256::new();
    outer.update(k.map(|b| b ^ 0x5c));
    outer.update(inner);
    outer.finalize().into()
}

fn hex_lower(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes.iter().fold(String::with_capacity(bytes.len() * 2), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

static ATTACH: OnceLock<Regex> = OnceLock::new();
static PAGES: OnceLock<Regex> = OnceLock::new();
static SWARM: OnceLock<Regex> = OnceLock::new();
static MCP: OnceLock<Regex> = OnceLock::new();
static END: OnceLock<Regex> = OnceLock::new();
static SHARE: OnceLock<Regex> = OnceLock::new();
static DEVICE: OnceLock<Regex> = OnceLock::new();
static SAFE_FILE: OnceLock<Regex> = OnceLock::new();

fn re(cell: &'static OnceLock<Regex>, pattern: &str) -> &'static Regex {
    cell.get_or_init(|| Regex::new(pattern).expect("valid regex"))
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::collections::HashMap;
    use std::sync::Mutex;
    use std::time::Duration;

    use chrono::{DateTime, Utc};
    use futures_util::StreamExt;
    use tokio::net::TcpStream;
    use tokio_tungstenite::tungstenite::Message;
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

    use super::DeviceRegistry;
    use crate::types::PairedDevice;

    /// An in-memory stand-in for `DeviceStore`: eight-character codes that live five minutes, one token per device.
    #[derive(Default)]
    pub struct FakeDevices {
        state: Mutex<FakeState>,
    }

    #[derive(Default)]
    struct FakeState {
        code: Option<(String, DateTime<Utc>)>,
        devices: Vec<PairedDevice>,
        tokens: HashMap<String, String>,
    }

    impl DeviceRegistry for FakeDevices {
        fn devices(&self) -> Vec<PairedDevice> {
            self.state.lock().unwrap().devices.clone()
        }

        fn issue_pairing_code(&self, now: DateTime<Utc>) -> String {
            let code: String = uuid::Uuid::new_v4().simple().to_string().to_uppercase().chars().take(8).collect();
            self.state.lock().unwrap().code = Some((code.clone(), now));
            code
        }

        fn code_expires_utc(&self) -> Option<DateTime<Utc>> {
            self.state.lock().unwrap().code.as_ref().map(|(_, at)| *at + chrono::Duration::minutes(5))
        }

        fn redeem(&self, code: &str, device_name: &str, now: DateTime<Utc>) -> Option<(String, PairedDevice)> {
            let mut s = self.state.lock().unwrap();
            match &s.code {
                Some((c, at)) if c == code && now - *at < chrono::Duration::minutes(5) => {}
                _ => return None,
            }
            s.code = None;
            let id: String = uuid::Uuid::new_v4().simple().to_string().chars().take(12).collect();
            let token = uuid::Uuid::new_v4().simple().to_string();
            let device = PairedDevice { id: id.clone(), name: device_name.into(), token_hash: "hash".into(), paired_at_utc: now, last_seen_utc: now };
            s.devices.push(device.clone());
            s.tokens.insert(token.clone(), id);
            Some((token, device))
        }

        fn authenticate(&self, token: Option<&str>, _now: DateTime<Utc>) -> Option<PairedDevice> {
            let s = self.state.lock().unwrap();
            let id = s.tokens.get(token?)?;
            s.devices.iter().find(|d| &d.id == id).cloned()
        }

        fn revoke(&self, device_id: &str) -> bool {
            let mut s = self.state.lock().unwrap();
            let before = s.devices.len();
            s.devices.retain(|d| d.id != device_id);
            s.tokens.retain(|_, id| id != device_id);
            s.devices.len() != before
        }
    }

    pub type Client = WebSocketStream<MaybeTlsStream<TcpStream>>;

    pub async fn ws_connect(url: &str, headers: &[(&str, &str)]) -> Result<Client, tokio_tungstenite::tungstenite::Error> {
        let mut request = url.into_client_request()?;
        for (k, v) in headers {
            request.headers_mut().insert(tokio_tungstenite::tungstenite::http::HeaderName::from_bytes(k.as_bytes()).unwrap(), v.parse().unwrap());
        }
        tokio::time::timeout(Duration::from_secs(10), tokio_tungstenite::connect_async(request)).await.expect("connect in time").map(|(ws, _)| ws)
    }

    /// The next text frame, or `<close CODE>` when the socket closes.
    pub async fn next_text(ws: &mut Client) -> String {
        loop {
            match tokio::time::timeout(Duration::from_secs(10), ws.next()).await.expect("a frame in time") {
                Some(Ok(Message::Text(t))) => return t.to_string(),
                Some(Ok(Message::Close(f))) => return format!("<close {}>", f.map(|f| u16::from(f.code)).unwrap_or(1005)),
                Some(Ok(_)) => continue,
                Some(Err(_)) | None => return "<close 1006>".into(),
            }
        }
    }

    pub async fn wait_until(cond: impl Fn() -> bool) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while !cond() && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(cond(), "condition not met in time");
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicBool;
    use std::time::Duration;

    use futures_util::SinkExt;
    use reqwest::StatusCode;

    use super::test_support::*;
    use super::*;
    use crate::attach_relay::fake_host::FakeHost;

    const ADMIN: &str = "ADMINSECRET";
    const RELAY_KEY: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    struct Rig {
        server: Arc<GatewayServer>,
        devices: Arc<FakeDevices>,
        catalog: Arc<Mutex<Vec<CatalogEntry>>>,
        hosts: Arc<Mutex<HashMap<String, HostRecord>>>,
        dir: tempfile::TempDir,
        http: reqwest::Client,
    }

    fn entry() -> CatalogEntry {
        CatalogEntry {
            host_id: "h1".into(),
            session_id: "s1".into(),
            provider: "Claude".into(),
            name: "alpha".into(),
            model_chip: "Opus 5".into(),
            state: "Working".into(),
            state_since_ms: 1,
            cwd: r"C:\x".into(),
            mobile_ready: true,
            ..Default::default()
        }
    }

    impl Rig {
        async fn new(relay_key: &str) -> Self {
            Self::with(relay_key, 0, -1).await
        }

        async fn with(relay_key: &str, port: i32, desktop_port: i32) -> Self {
            let devices = Arc::new(FakeDevices::default());
            let catalog = Arc::new(Mutex::new(vec![entry()]));
            let hosts: Arc<Mutex<HashMap<String, HostRecord>>> = Default::default();
            let (c, h) = (catalog.clone(), hosts.clone());
            let mut config = GatewayConfig::new(
                devices.clone(),
                Arc::new(move || c.lock().unwrap().clone()),
                Arc::new(move |id| h.lock().unwrap().get(id).cloned()),
                ADMIN,
            );
            config.bind = IpAddr::V4(Ipv4Addr::LOCALHOST);
            config.port = port;
            config.desktop_port = desktop_port;
            config.relay_key = relay_key.into();
            let server = GatewayServer::new(config);
            server.start().await.unwrap();
            let http = reqwest::Client::builder().timeout(Duration::from_secs(10)).build().unwrap();
            Self { server, devices, catalog, hosts, dir: tempfile::tempdir().unwrap(), http }
        }

        fn url(&self, path: &str) -> String {
            format!("http://127.0.0.1:{}{path}", self.server.port())
        }

        fn ws(&self, path: &str) -> String {
            format!("ws://127.0.0.1:{}{path}", self.server.port())
        }

        fn relay_url(&self, path: &str) -> String {
            format!("http://127.0.0.1:{}{path}", self.server.relay_port())
        }

        fn relay_ws(&self, path: &str) -> String {
            format!("ws://127.0.0.1:{}{path}", self.server.relay_port())
        }

        fn get(&self, path: &str, token: Option<&str>) -> reqwest::RequestBuilder {
            let b = self.http.get(self.url(path));
            match token {
                Some(t) => b.bearer_auth(t),
                None => b,
            }
        }

        fn relay_get(&self, path: &str, token: Option<&str>) -> reqwest::RequestBuilder {
            let b = self.http.get(self.relay_url(path));
            match token {
                Some(t) => b.bearer_auth(t),
                None => b,
            }
        }

        fn post(&self, path: &str, token: Option<&str>, body: &str) -> reqwest::RequestBuilder {
            let b = self.http.post(self.url(path)).header("Content-Type", "application/json").body(body.to_string());
            match token {
                Some(t) => b.bearer_auth(t),
                None => b,
            }
        }

        fn relay_post(&self, path: &str, token: Option<&str>, body: &str) -> reqwest::RequestBuilder {
            let b = self.http.post(self.relay_url(path)).header("Content-Type", "application/json").body(body.to_string());
            match token {
                Some(t) => b.bearer_auth(t),
                None => b,
            }
        }

        async fn pair(&self) -> String {
            let code = self.devices.issue_pairing_code(Utc::now());
            let res = self.post("/pair", None, &json!({ "code": code, "deviceName": "Test phone" }).to_string()).send().await.unwrap();
            assert_eq!(res.status(), StatusCode::OK);
            let doc: Value = res.json().await.unwrap();
            doc["token"].as_str().unwrap().to_string()
        }
    }

    async fn status(b: reqwest::RequestBuilder) -> StatusCode {
        b.send().await.unwrap().status()
    }

    async fn json_of(b: reqwest::RequestBuilder) -> Value {
        b.send().await.unwrap().json().await.unwrap()
    }

    #[tokio::test]
    async fn pairing_then_listing_then_live_events() {
        let rig = Rig::new("").await;
        let token = rig.pair().await;
        let list = rig.get("/sessions", Some(&token)).send().await.unwrap().text().await.unwrap();
        assert!(list.contains("\"hostId\":\"h1\""));
        assert!(!list.to_lowercase().contains("token"));

        let mut ws = ws_connect(&rig.ws(&format!("/events?token={token}")), &[]).await.unwrap();
        let first: Value = serde_json::from_str(&next_text(&mut ws).await).unwrap();
        assert_eq!(first["type"], "sessions");
        assert_eq!(first["sessions"][0]["name"], "alpha");
        assert_eq!(rig.server.subscribers(), 1);

        rig.catalog.lock().unwrap()[0].name = "beta".into();
        rig.server.catalog_changed();
        let second: Value = serde_json::from_str(&next_text(&mut ws).await).unwrap();
        assert_eq!(second["sessions"][0]["name"], "beta");
        ws.close(None).await.unwrap();
    }

    #[tokio::test]
    async fn a_bad_pairing_code_is_refused() {
        let rig = Rig::new("").await;
        assert_eq!(status(rig.post("/pair", None, r#"{"code":"NOPE1234","deviceName":"x"}"#)).await, StatusCode::FORBIDDEN);
        assert_eq!(status(rig.post("/pair", None, "not json")).await, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn share_staging_stores_and_consumes_by_id_or_latest() {
        let rig = Rig::new("").await;
        let token = rig.pair().await;
        let t = Some(token.as_str());
        assert_eq!(status(rig.get("/share/latest", t)).await, StatusCode::NO_CONTENT);

        let payload = json!({ "text": "check this pdf", "files": [{ "name": "report.pdf", "mediaType": "application/pdf", "data": "JVBERi0=" }] });
        let post = rig.post("/share", t, &payload.to_string()).send().await.unwrap();
        assert_eq!(post.status(), StatusCode::CREATED);
        let id = post.json::<Value>().await.unwrap()["id"].as_str().unwrap().to_string();
        assert!(!id.is_empty());

        let fetched = rig.get(&format!("/share/{id}"), t).send().await.unwrap();
        assert_eq!(fetched.status(), StatusCode::OK);
        let fetched: Value = fetched.json().await.unwrap();
        assert_eq!(fetched["text"], "check this pdf");
        assert_eq!(fetched["files"][0], json!({ "name": "report.pdf", "mediaType": "application/pdf", "data": "JVBERi0=" }));
        assert_eq!(status(rig.get(&format!("/share/{id}"), t)).await, StatusCode::NOT_FOUND);

        assert_eq!(status(rig.post("/share", t, r#"{"text":"https://example.com"}"#)).await, StatusCode::CREATED);
        let latest = rig.get("/share/latest", t).send().await.unwrap();
        assert_eq!(latest.status(), StatusCode::OK);
        assert_eq!(latest.json::<Value>().await.unwrap()["text"], "https://example.com");
        assert_eq!(status(rig.get("/share/latest", t)).await, StatusCode::NO_CONTENT);

        assert_eq!(status(rig.post("/share", t, r#"{"text":"  "}"#)).await, StatusCode::BAD_REQUEST);
        assert_eq!(status(rig.post("/share", t, "[]")).await, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn at_most_eight_shares_are_kept_oldest_first_out() {
        let rig = Rig::new("").await;
        let token = rig.pair().await;
        let t = Some(token.as_str());
        let mut ids = Vec::new();
        for i in 0..9 {
            let v = json_of(rig.post("/share", t, &json!({ "text": format!("s{i}") }).to_string())).await;
            ids.push(v["id"].as_str().unwrap().to_string());
        }
        assert_eq!(status(rig.get(&format!("/share/{}", ids[0]), t)).await, StatusCode::NOT_FOUND);
        assert_eq!(status(rig.get(&format!("/share/{}", ids[1].to_uppercase()), t)).await, StatusCode::OK);
    }

    #[tokio::test]
    async fn unknown_tokens_are_refused_everywhere_and_revocation_cuts_live_sockets() {
        let rig = Rig::new("").await;
        assert_eq!(status(rig.get("/sessions", None)).await, StatusCode::UNAUTHORIZED);
        assert_eq!(status(rig.get("/devices", None)).await, StatusCode::UNAUTHORIZED);
        assert_eq!(status(rig.get("/share/latest", None)).await, StatusCode::UNAUTHORIZED);
        assert_eq!(status(rig.get("/mobile/xterm.js", None)).await, StatusCode::OK);
        assert_eq!(status(rig.get("/sessions", Some("nope"))).await, StatusCode::UNAUTHORIZED);
        assert!(ws_connect(&rig.ws("/events?token=nope"), &[]).await.is_err());

        let token = rig.pair().await;
        assert!(ws_connect(&rig.ws(&format!("/events?token={token}")), &[("Origin", "http://evil.example")]).await.is_err());
        let own_origin = format!("http://127.0.0.1:{}", rig.server.port());
        let mut own = ws_connect(&rig.ws(&format!("/events?token={token}")), &[("Origin", &own_origin)]).await.unwrap();
        assert!(next_text(&mut own).await.contains("sessions"));
        own.close(None).await.unwrap();

        let mut live = ws_connect(&rig.ws(&format!("/events?token={token}")), &[]).await.unwrap();
        next_text(&mut live).await;
        let device_id = rig.devices.devices()[0].id.clone();
        let deleted = rig.http.delete(rig.url(&format!("/devices/{device_id}"))).bearer_auth(&token).send().await.unwrap();
        assert_eq!(deleted.status(), StatusCode::NO_CONTENT);
        assert_eq!(next_text(&mut live).await, "<close 4401>");
        assert_eq!(status(rig.get("/sessions", Some(&token))).await, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn a_device_revoked_while_its_socket_is_still_being_set_up_is_cut_and_types_nothing() {
        let rig = Rig::new("").await;
        let mut host = FakeHost::new().await;
        host.start();
        rig.hosts.lock().unwrap().insert(host.record.id.clone(), host.record.clone());
        let token = rig.pair().await;
        let device_id = rig.devices.devices()[0].id.clone();
        let paused = Arc::new(tokio::sync::Notify::new());
        let resume = Arc::new(tokio::sync::Notify::new());
        let (p, q) = (paused.clone(), resume.clone());
        rig.server.hooks().before_register_for_tests = Some(Arc::new(move || {
            let (p, q) = (p.clone(), q.clone());
            Box::pin(async move {
                p.notify_one();
                q.notified().await;
            })
        }));

        let url = rig.ws(&format!("/sessions/{}/attach?token={token}", host.record.id));
        let connecting = tokio::spawn(async move { ws_connect(&url, &[]).await });
        tokio::time::timeout(Duration::from_secs(10), paused.notified()).await.unwrap();
        assert!(rig.server.revoke(&device_id));
        resume.notify_one();
        let mut ws = connecting.await.unwrap().unwrap();
        assert_eq!(next_text(&mut ws).await, "<close 4401>");
        let _ = ws.send(Message::text(r#"{"type":"input","data":"typed"}"#)).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(host.received().is_empty());
        rig.server.hooks().before_register_for_tests = None;
    }

    #[tokio::test]
    async fn static_files_come_from_the_embedded_site_and_stay_inside_it() {
        let rig = Rig::new("").await;
        let js = rig.get("/mobile/xterm.js", None).send().await.unwrap();
        assert_eq!(js.status(), StatusCode::OK);
        assert_eq!(js.headers()["content-type"], "text/javascript; charset=utf-8");
        assert_eq!(js.headers()["cache-control"], "no-cache");
        let etag = js.headers()["etag"].to_str().unwrap().to_string();
        assert!(etag.starts_with('"') && etag.len() == 18, "{etag}");
        let raw = js.bytes().await.unwrap();
        assert!(raw.len() > 1000);

        let not_modified = rig.get("/mobile/xterm.js", None).header("If-None-Match", &etag).send().await.unwrap();
        assert_eq!(not_modified.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(not_modified.headers()["etag"].to_str().unwrap(), etag);
        assert!(not_modified.bytes().await.unwrap().is_empty());
        let weak = rig.get("/mobile/xterm.js", None).header("If-None-Match", format!("\"x\", W/{etag}")).send().await.unwrap();
        assert_eq!(weak.status(), StatusCode::NOT_MODIFIED);

        let fresh = rig.get("/mobile/xterm.js", None).header("If-None-Match", "\"0000000000000000\"").send().await.unwrap();
        assert_eq!(fresh.status(), StatusCode::OK);
        assert_eq!(fresh.bytes().await.unwrap(), raw);

        let gz = rig.get("/mobile/chat.js", None).header("Accept-Encoding", "gzip, deflate").send().await.unwrap();
        assert_eq!(gz.status(), StatusCode::OK);
        assert_eq!(gz.headers()["content-encoding"], "gzip");
        assert_eq!(gz.headers()["vary"], "Accept-Encoding");
        let gz_bytes = gz.bytes().await.unwrap();
        let raw_chat = rig.get("/mobile/chat.js", None).send().await.unwrap().bytes().await.unwrap();
        assert!(gz_bytes.len() < raw_chat.len() / 2);
        let mut out = Vec::new();
        std::io::Read::read_to_end(&mut flate2::read::GzDecoder::new(&gz_bytes[..]), &mut out).unwrap();
        assert_eq!(out, raw_chat);
        let refused = rig.get("/mobile/chat.js", None).header("Accept-Encoding", "gzip;q=0").send().await.unwrap();
        assert!(refused.headers().get("content-encoding").is_none());

        assert_eq!(status(rig.get("/mobile/missing.html", None)).await, StatusCode::NOT_FOUND);
        assert_eq!(status(rig.get("/mobile/..%2Fdeck.html", None)).await, StatusCode::NOT_FOUND);
        assert_eq!(status(rig.get("/mobile/a%5Cb.js", None)).await, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn attach_refuses_unknown_exited_and_protocol_3_hosts_before_the_upgrade() {
        let rig = Rig::new("").await;
        let token = rig.pair().await;
        {
            let mut hosts = rig.hosts.lock().unwrap();
            hosts.insert("old0".into(), HostRecord { id: "old0".into(), protocol: 3, port: 1, token: "x".into(), ..Default::default() });
            hosts.insert(
                "gone".into(),
                HostRecord { id: "gone".into(), protocol: 4, port: 1, token: "x".into(), exit_code: Some(0), exited_at: Some(Utc::now()), ..Default::default() },
            );
        }
        for id in ["nope", "gone", "old0"] {
            assert!(ws_connect(&rig.ws(&format!("/sessions/{id}/attach?token={token}")), &[]).await.is_err(), "{id}");
        }
        let res = rig.get(&format!("/sessions/old0/attach?token={token}"), None).header("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ==").send().await.unwrap();
        assert_eq!(res.status(), StatusCode::CONFLICT);
        assert!(res.text().await.unwrap().contains("restart from the desktop"));
    }

    #[tokio::test]
    async fn a_chat_session_is_relayed_to_a_phone_and_a_message_with_an_image_in_it_crosses_whole() {
        let rig = Rig::new("").await;
        let mut host = FakeHost::new().await;
        host.record.kind = sd_host::chat_stream::KIND.into();
        host.start();
        rig.hosts.lock().unwrap().insert(host.record.id.clone(), host.record.clone());
        let token = rig.pair().await;
        let mut ws = ws_connect(&rig.ws(&format!("/sessions/{}/attach?token={token}&after=0", host.record.id)), &[]).await.unwrap();
        assert!(next_text(&mut ws).await.contains("\"type\":\"snapshot\""));

        let message = format!("{{\"type\":\"input\",\"data\":\"{{\\\"type\\\":\\\"user\\\",\\\"image\\\":\\\"{}\\\"}}\\n\"}}", "Q".repeat(300_000));
        ws.send(Message::text(message.clone())).await.unwrap();
        ws.send(Message::text(r#"{"type":"kill"}"#)).await.unwrap();
        ws.send(Message::text(r#"{"type":"input","data":"after"}"#)).await.unwrap();
        wait_until(|| host.received().len() >= 2).await;
        let received = host.received();
        assert_eq!(received.len(), 2);
        assert_eq!(received[0].len(), message.len());
        assert_eq!(received[1], r#"{"type":"input","data":"after"}"#);
        ws.close(None).await.unwrap();
    }

    #[tokio::test]
    async fn the_chat_page_and_what_it_loads_are_served_to_a_phone() {
        let rig = Rig::new("").await;
        let page = rig.get("/mobile/mobile-chat.html", None).send().await.unwrap().text().await.unwrap();
        for file in ["chat.css", "marked.js", "highlight.js", "chat.js"] {
            assert!(page.contains(&format!("\"{file}\"")), "{file}");
            let res = rig.get(&format!("/mobile/{file}"), None).send().await.unwrap();
            assert_eq!(res.status(), StatusCode::OK);
            assert!(res.bytes().await.unwrap().len() > 1000, "{file}");
        }
        for needle in ["ChatPane.create", "/sessions/", "boardUrl", "memberUrl"] {
            assert!(page.contains(needle), "{needle}");
        }
    }

    #[tokio::test]
    async fn attach_relays_a_fake_host_to_the_phone() {
        let rig = Rig::new("").await;
        let mut host = FakeHost::new().await;
        host.start();
        rig.hosts.lock().unwrap().insert(host.record.id.clone(), host.record.clone());
        let token = rig.pair().await;
        let mut ws = ws_connect(&rig.ws(&format!("/sessions/{}/attach?token={token}&after=7", host.record.id)), &[]).await.unwrap();
        assert!(next_text(&mut ws).await.contains("\"type\":\"snapshot\""));
        assert!(host.target.lock().unwrap().clone().unwrap().contains("after=7"));
        ws.send(Message::text(r#"{"type":"input","data":"hi"}"#)).await.unwrap();
        wait_until(|| !host.received().is_empty()).await;
        assert_eq!(host.received(), vec![r#"{"type":"input","data":"hi"}"#.to_string()]);
        ws.close(None).await.unwrap();
    }

    #[tokio::test]
    async fn a_phone_can_close_and_end_a_session_by_its_host_id() {
        let rig = Rig::new("").await;
        let token = rig.pair().await;
        let t = Some(token.as_str());
        assert_eq!(status(rig.post("/sessions/abc123def456/end", t, "")).await, StatusCode::NOT_IMPLEMENTED);

        let ended = Arc::new(Mutex::new(Vec::new()));
        let e = ended.clone();
        rig.server.hooks().end_session = Some(Arc::new(move |id| {
            e.lock().unwrap().push(id.to_string());
            id == "abc123def456"
        }));
        assert_eq!(status(rig.post("/sessions/abc123def456/end", t, "")).await, StatusCode::NO_CONTENT);
        assert_eq!(status(rig.post("/sessions/nosuchhost000/end", t, "")).await, StatusCode::NOT_FOUND);
        assert_eq!(status(rig.post("/sessions/..%2Fx/end", t, "")).await, StatusCode::NOT_FOUND);
        assert_eq!(status(rig.get("/sessions/abc123def456/end", t)).await, StatusCode::NOT_FOUND);
        assert_eq!(*ended.lock().unwrap(), ["abc123def456", "nosuchhost000"]);

        assert_eq!(status(rig.post("/sessions/abc123def456/end", None, "")).await, StatusCode::UNAUTHORIZED);
        assert_eq!(ended.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn a_phone_can_start_a_session_and_read_folders_and_machine_load() {
        let rig = Rig::new("").await;
        let token = rig.pair().await;
        let t = Some(token.as_str());
        assert_eq!(status(rig.post("/sessions", t, r#"{"provider":"claude","cwd":"C:/x"}"#)).await, StatusCode::NOT_IMPLEMENTED);

        let seen: Arc<Mutex<Option<StartRequest>>> = Default::default();
        let s = seen.clone();
        {
            let mut hooks = rig.server.hooks();
            hooks.start_session = Some(Arc::new(move |r: StartRequest| {
                let ok = r.provider == "agy";
                *s.lock().unwrap() = Some(r);
                ok.then(|| "newhost00001".to_string())
            }));
            hooks.folders = Some(Arc::new(|| vec!["C:/home".into(), "C:/x".into()]));
            hooks.machine = Some(Arc::new(|| {
                Some(MachineLoad { cpu_percent: 12, memory_percent: 40, memory_used_gb: 51.2, memory_total_gb: 128.0, gpu_percent: 3, sampled_at_utc: utc_text(Utc::now()) })
            }));
            hooks.lan_address = Some(Arc::new(|| "192.0.2.10".into()));
        }

        let created = rig.post("/sessions", t, r#"{"provider":"agy","cwd":"C:/x","name":"","prompt":"hi"}"#).send().await.unwrap();
        assert_eq!(created.status(), StatusCode::CREATED);
        assert!(created.text().await.unwrap().contains("\"hostId\":\"newhost00001\""));
        {
            let seen = seen.lock().unwrap().clone().unwrap();
            assert_eq!((seen.provider.as_str(), seen.cwd.as_str(), seen.prompt.as_str(), seen.chat), ("agy", "C:/x", "hi", false));
        }
        assert_eq!(status(rig.post("/sessions", t, r#"{"provider":"agy","cwd":"","name":"","prompt":"","chat":true}"#)).await, StatusCode::CREATED);
        assert!(seen.lock().unwrap().as_ref().unwrap().chat);
        assert_eq!(status(rig.post("/sessions", t, r#"{"provider":"vim","cwd":"C:/x"}"#)).await, StatusCode::BAD_REQUEST);
        assert_eq!(status(rig.post("/sessions", t, "nope")).await, StatusCode::BAD_REQUEST);
        assert_eq!(status(rig.post("/sessions", None, "{}")).await, StatusCode::UNAUTHORIZED);

        let meta = json_of(rig.get("/meta", t)).await;
        assert_eq!(meta["folders"][0], "C:/home");
        assert!(meta["providers"].as_array().unwrap().contains(&json!("Agy")));
        assert_eq!(meta["machine"]["cpuPercent"], 12);
        assert_eq!(meta["lan"], format!("http://192.0.2.10:{}", rig.server.port()));
        assert_eq!(meta["page"], Value::Null);
        assert_eq!(meta["pages"], Value::Null);

        let mut ws = ws_connect(&rig.ws(&format!("/events?token={token}")), &[]).await.unwrap();
        let frame: Value = serde_json::from_str(&next_text(&mut ws).await).unwrap();
        assert_eq!(frame["machine"]["gpuPercent"], 3);
        ws.close(None).await.unwrap();
    }

    #[tokio::test]
    async fn admin_routes_need_the_admin_token() {
        let rig = Rig::new("").await;
        assert_eq!(status(rig.post("/admin/pair-code", None, "")).await, StatusCode::UNAUTHORIZED);
        let quit = Arc::new(AtomicBool::new(false));
        let q = quit.clone();
        rig.server.hooks().quit_requested = Some(Arc::new(move || q.store(true, Ordering::SeqCst)));
        let res = rig.post("/admin/pair-code", None, "").header("X-Admin-Token", ADMIN).send().await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let doc: Value = res.json().await.unwrap();
        assert!(doc["expiresAtUtc"].as_str().unwrap().ends_with('Z'));
        assert!(rig.devices.redeem(doc["code"].as_str().unwrap(), "phone", Utc::now()).is_some());
        assert_eq!(status(rig.get("/devices", None).header("X-Admin-Token", ADMIN)).await, StatusCode::OK);
        assert_eq!(status(rig.post("/admin/quit", None, "").header("X-Admin-Token", ADMIN)).await, StatusCode::NO_CONTENT);
        wait_until(|| quit.load(Ordering::SeqCst)).await;
    }

    #[tokio::test]
    async fn a_server_without_a_desktop_listener_never_serves_desktop_routes() {
        let rig = Rig::new("").await;
        assert_eq!(rig.server.desktop_port(), 0);
        for path in ["/desktop/snapshot", "/desktop/profiles", "/Desktop/snapshot"] {
            assert_eq!(status(rig.get(path, None).header("X-Admin-Token", ADMIN)).await, StatusCode::NOT_FOUND, "{path}");
        }
        assert_eq!(status(rig.post("/desktop/read-all", None, "").header("X-Admin-Token", ADMIN)).await, StatusCode::NOT_FOUND);
        assert_eq!(status(rig.get("/devices", None).header("X-Admin-Token", ADMIN)).await, StatusCode::OK);
    }

    #[tokio::test]
    async fn the_devices_list_never_carries_the_token_hash() {
        let rig = Rig::new("").await;
        let token = rig.pair().await;
        let list = json_of(rig.get("/devices", Some(&token))).await;
        let d = &list[0];
        assert_eq!(d["name"], "Test phone");
        assert!(d.get("tokenHash").is_none());
        assert!(d["pairedAtUtc"].as_str().unwrap().ends_with('Z'));
    }

    fn write_json_file(path: &std::path::Path, value: &Value) {
        std::fs::write(path, value.to_string()).unwrap();
    }

    #[tokio::test]
    async fn swarm_board_and_member_routes_are_authenticated_read_only_and_scoped_to_the_hosts_swarm() {
        let rig = Rig::new("").await;
        let coord = "a1a1a1a1-0000-4000-8000-000000000001";
        let worker = "b1b1b1b1-0000-4000-8000-000000000001";
        let outsider = "e9e9e9e9-0000-4000-8000-000000000099";
        let brain = rig.dir.path().join("brain");
        let swarm_dir = brain.join(coord).join(".system_generated").join("swarm");
        let worker_logs = brain.join(worker).join(".system_generated").join("logs");
        let outsider_logs = brain.join(outsider).join(".system_generated").join("logs");
        for d in [&swarm_dir, &worker_logs, &outsider_logs] {
            std::fs::create_dir_all(d).unwrap();
        }
        write_json_file(
            &swarm_dir.join("members.json"),
            &json!({ "title": "Phone swarm", "members": { "worker": { "conversation_id": worker, "role": "worker", "wake_mode": "working", "killed": false, "model": "gemini-4-neon", "last_read_seq": 0 } } }),
        );
        std::fs::write(swarm_dir.join("board.jsonl"), format!("{}\n", json!({ "seq": 1, "agent": "coordinator", "text": "@worker go", "time": "2026-03-04 11:00:00" }))).unwrap();
        std::fs::write(
            worker_logs.join("transcript.jsonl"),
            format!("{}\n", json!({ "step_index": 0, "type": "PLANNER_RESPONSE", "created_at": "2026-03-04T10:00:00Z", "content": "Working on it.", "tool_calls": [] })),
        )
        .unwrap();
        std::fs::write(
            outsider_logs.join("transcript.jsonl"),
            format!("{}\n", json!({ "step_index": 0, "type": "USER_INPUT", "created_at": "2026-03-04T10:00:00Z", "content": "private" })),
        )
        .unwrap();

        rig.server.set_swarm_disk(AgyDisk::at(&brain));
        {
            let mut hosts = rig.hosts.lock().unwrap();
            let base = HostRecord { session_id: coord.into(), kind: "chat".into(), protocol: 4, port: 1, token: "x".into(), ..Default::default() };
            hosts.insert("agy1".into(), HostRecord { id: "agy1".into(), provider: "Agy".into(), ..base.clone() });
            hosts.insert("cl1".into(), HostRecord { id: "cl1".into(), provider: "Claude".into(), ..base });
        }

        assert_eq!(status(rig.get("/sessions/agy1/swarm", None)).await, StatusCode::UNAUTHORIZED);
        assert_eq!(status(rig.get(&format!("/sessions/agy1/swarm/member?conversation={worker}"), None)).await, StatusCode::UNAUTHORIZED);

        let token = rig.pair().await;
        let t = Some(token.as_str());
        assert_eq!(status(rig.post("/sessions/agy1/swarm", t, "")).await, StatusCode::METHOD_NOT_ALLOWED);
        assert_eq!(status(rig.get("/sessions/cl1/swarm", t)).await, StatusCode::NOT_FOUND);
        assert_eq!(status(rig.get("/sessions/missing/swarm", t)).await, StatusCode::NOT_FOUND);

        let board = json_of(rig.get("/sessions/agy1/swarm", t)).await;
        assert_eq!(board["title"], "Phone swarm");
        let etag = board["etag"].as_str().unwrap().to_string();
        let unchanged = json_of(rig.get(&format!("/sessions/agy1/swarm?etag={}", mini_http::escape(&etag)), t)).await;
        assert_eq!(unchanged["unchanged"], Value::Bool(true));

        let member = rig.get(&format!("/sessions/agy1/swarm/member?conversation={worker}"), t).send().await.unwrap();
        assert_eq!(member.status(), StatusCode::OK);
        assert!(member.text().await.unwrap().contains("Working on it."));
        assert_eq!(status(rig.get(&format!("/sessions/agy1/swarm/member?conversation={outsider}"), t)).await, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn mcp_routes_are_authenticated_scoped_to_agy_hosts_and_mutate_config() {
        let rig = Rig::new("").await;
        let mcp_dir = rig.dir.path().join("mcp-root");
        let repo = rig.dir.path().join("mcp-ws");
        std::fs::create_dir_all(&repo).unwrap();
        rig.server.set_mcp_paths(AgyMcpPaths {
            global_config: mcp_dir.join("config").join("mcp_config.json"),
            global_plugins_dir: mcp_dir.join("config").join("plugins"),
            app_data_dir: mcp_dir.join("antigravity-cli"),
        });
        rig.server.hooks().mcp_probe = Some(Arc::new(|url: String| {
            Box::pin(async move {
                sd_host::agy_mcp::McpProbeResult { status_code: Some(if url.contains("suno") { 401 } else { 200 }), has_www_auth: true, error: String::new() }
            })
        }));
        {
            let mut hosts = rig.hosts.lock().unwrap();
            let base = HostRecord { cwd: repo.to_string_lossy().into_owned(), kind: "chat".into(), protocol: 4, port: 1, token: "x".into(), ..Default::default() };
            hosts.insert("agy2".into(), HostRecord { id: "agy2".into(), provider: "Agy".into(), ..base.clone() });
            hosts.insert("cl2".into(), HostRecord { id: "cl2".into(), provider: "Claude".into(), ..base });
        }

        assert_eq!(status(rig.get("/sessions/agy2/mcp", None)).await, StatusCode::UNAUTHORIZED);
        assert_eq!(status(rig.post("/sessions/agy2/mcp", None, "{}")).await, StatusCode::UNAUTHORIZED);

        let token = rig.pair().await;
        let t = Some(token.as_str());
        assert_eq!(status(rig.get("/sessions/cl2/mcp", t)).await, StatusCode::NOT_FOUND);
        assert_eq!(status(rig.http.delete(rig.url("/sessions/agy2/mcp")).bearer_auth(&token)).await, StatusCode::METHOD_NOT_ALLOWED);

        let add = json!({ "action": "add", "name": "suno", "scope": "global", "transport": "http", "url": "https://api.suno.com/mcp" });
        let added = rig.post("/sessions/agy2/mcp", t, &add.to_string()).send().await.unwrap();
        assert_eq!(added.status(), StatusCode::OK);
        let doc: Value = added.json().await.unwrap();
        assert_eq!(doc["servers"][0]["name"], "suno");
        assert_eq!(doc["servers"][0]["status"], "needs_auth");

        assert_eq!(status(rig.post("/sessions/agy2/mcp", t, r#"{"action":"toggle","name":"missing"}"#)).await, StatusCode::BAD_REQUEST);
        let listed = rig.get("/sessions/agy2/mcp?probe=0", t).send().await.unwrap();
        assert_eq!(listed.status(), StatusCode::OK);
        assert!(listed.text().await.unwrap().contains("https://api.suno.com/mcp"));
    }

    struct FixedPage {
        id: &'static str,
        direct: bool,
    }

    impl PhonePageSource for FixedPage {
        fn id(&self) -> String {
            self.id.into()
        }
        fn name(&self) -> String {
            format!("{} page", self.id)
        }
        fn icon(&self) -> String {
            "chart".into()
        }
        fn is_direct(&self) -> bool {
            self.direct
        }
        fn url(&self) -> String {
            format!("https://{}.example/", self.id)
        }
        fn auth_path(&self) -> Option<String> {
            None
        }
        fn auth_token(&self) -> Option<String> {
            self.direct.then(|| "tok".into())
        }
        fn read<'a>(&'a self, request_path: &'a str) -> BoxFuture<'a, PageAnswer> {
            let body = format!("{}:{request_path}", self.id).into_bytes();
            Box::pin(async move { PageAnswer { status: 200, content_type: "text/html".into(), body } })
        }
    }

    #[tokio::test]
    async fn pages_are_read_only_listed_in_meta_and_never_proxied_when_direct() {
        let rig = Rig::new("").await;
        let token = rig.pair().await;
        let t = Some(token.as_str());
        assert_eq!(status(rig.get("/page", t)).await, StatusCode::NOT_FOUND);
        rig.server.hooks().pages = Some(Arc::new(|| {
            vec![Arc::new(FixedPage { id: "web", direct: true }) as Arc<dyn PhonePageSource>, Arc::new(FixedPage { id: "dash", direct: false })]
        }));
        assert_eq!(rig.get("/page/api/x", t).send().await.unwrap().text().await.unwrap(), "dash:/page/api/x");
        assert_eq!(rig.get("/pages/dash/a", t).send().await.unwrap().text().await.unwrap(), "dash:/pages/dash/a");
        assert_eq!(status(rig.get("/pages/web", t)).await, StatusCode::NOT_FOUND);
        assert_eq!(status(rig.post("/page", t, "")).await, StatusCode::METHOD_NOT_ALLOWED);
        assert_eq!(status(rig.post("/pages/dash", t, "")).await, StatusCode::METHOD_NOT_ALLOWED);
        assert_eq!(status(rig.get("/page", None)).await, StatusCode::UNAUTHORIZED);

        let meta = json_of(rig.get("/meta", t)).await;
        assert_eq!(meta["page"], json!({ "name": "dash page" }));
        assert_eq!(meta["pages"][0], json!({ "id": "web", "name": "web page", "icon": "chart", "url": "https://web.example/", "authPath": null, "token": "tok" }));
        assert_eq!(meta["pages"][1]["url"], Value::Null);
        assert_eq!(meta["lan"], Value::Null);
    }

    #[tokio::test]
    async fn a_single_page_serves_when_no_list_of_pages_is_set() {
        let rig = Rig::new("").await;
        let token = rig.pair().await;
        let t = Some(token.as_str());
        rig.server.hooks().page = Some(Arc::new(|| Some(Arc::new(FixedPage { id: "solo", direct: false }) as Arc<dyn PhonePageSource>)));
        assert_eq!(rig.get("/page", t).send().await.unwrap().text().await.unwrap(), "solo:/page");
        let meta = json_of(rig.get("/meta", t)).await;
        assert_eq!(meta["page"], json!({ "name": "solo page" }));
        assert_eq!(meta["pages"][0]["id"], "solo");
        rig.server.hooks().pages = Some(Arc::new(Vec::new));
        assert_eq!(status(rig.get("/page", t)).await, StatusCode::NOT_FOUND);
        assert_eq!(json_of(rig.get("/meta", t)).await["pages"], Value::Null);
    }

    struct InteractivePage;

    impl PhonePageSource for InteractivePage {
        fn id(&self) -> String {
            "orch".into()
        }
        fn name(&self) -> String {
            "Orchestrator".into()
        }
        fn icon(&self) -> String {
            "cpu".into()
        }
        fn is_direct(&self) -> bool {
            false
        }
        fn is_interactive(&self) -> bool {
            true
        }
        fn url(&self) -> String {
            "http://127.0.0.1:7430/".into()
        }
        fn auth_path(&self) -> Option<String> {
            None
        }
        fn auth_token(&self) -> Option<String> {
            None
        }
        fn read<'a>(&'a self, request_path: &'a str) -> BoxFuture<'a, PageAnswer> {
            let body = format!("GET:{request_path}").into_bytes();
            Box::pin(async move { PageAnswer { status: 200, content_type: "text/html".into(), body } })
        }
        fn post<'a>(&'a self, request_path: &'a str, _headers: &'a [(String, String)], body: &'a [u8]) -> BoxFuture<'a, PageAnswer> {
            let out = format!("POST:{request_path}:{}", String::from_utf8_lossy(body)).into_bytes();
            Box::pin(async move { PageAnswer { status: 200, content_type: "application/json".into(), body: out } })
        }
    }

    #[tokio::test]
    async fn interactive_pages_advertise_flag_and_accept_posts() {
        let rig = Rig::new("").await;
        let token = rig.pair().await;
        let t = Some(token.as_str());
        rig.server.hooks().pages = Some(Arc::new(|| vec![Arc::new(InteractivePage) as Arc<dyn PhonePageSource>]));
        let meta = json_of(rig.get("/meta", t)).await;
        assert_eq!(meta["pages"][0]["interactive"], json!(true));
        let resp = rig.post("/pages/orch/api/control", t, r#"{"mode":"PAUSED"}"#).send().await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.text().await.unwrap(), r#"POST:/pages/orch/api/control:{"mode":"PAUSED"}"#);
    }

    #[tokio::test]
    async fn read_marks_need_a_session_id_of_at_most_128_characters() {
        let rig = Rig::new("").await;
        let token = rig.pair().await;
        let t = Some(token.as_str());
        assert_eq!(status(rig.post("/read", t, r#"{"sessionId":"s1"}"#)).await, StatusCode::NOT_IMPLEMENTED);
        let marked = Arc::new(Mutex::new(Vec::new()));
        let m = marked.clone();
        rig.server.hooks().mark_read = Some(Arc::new(move |id| {
            m.lock().unwrap().push(id.to_string());
            true
        }));
        assert_eq!(status(rig.post("/read", t, r#"{"sessionId":"s1"}"#)).await, StatusCode::NO_CONTENT);
        assert_eq!(status(rig.post("/read", t, "{}")).await, StatusCode::BAD_REQUEST);
        assert_eq!(status(rig.post("/read", t, &json!({ "sessionId": "x".repeat(129) }).to_string())).await, StatusCode::BAD_REQUEST);
        assert_eq!(*marked.lock().unwrap(), ["s1"]);
    }

    #[tokio::test]
    async fn relay_key_works_only_on_the_dedicated_relay_listener_and_is_rejected_on_lan() {
        let rig = Rig::new(RELAY_KEY).await;
        assert_ne!(rig.server.relay_port(), 0);
        assert_ne!(rig.server.relay_port(), rig.server.port());

        assert_eq!(status(rig.get("/sessions", Some(RELAY_KEY))).await, StatusCode::UNAUTHORIZED);
        assert!(ws_connect(&rig.ws(&format!("/events?token={RELAY_KEY}")), &[]).await.is_err());

        let list = rig.relay_get("/sessions", Some(RELAY_KEY)).send().await.unwrap().text().await.unwrap();
        assert!(list.contains("\"hostId\":\"h1\""));
        let mut ws = ws_connect(&rig.relay_ws(&format!("/events?token={RELAY_KEY}")), &[]).await.unwrap();
        let first: Value = serde_json::from_str(&next_text(&mut ws).await).unwrap();
        assert_eq!(first["type"], "sessions");
        assert!(rig.devices.devices().is_empty());
        ws.close(None).await.unwrap();
    }

    #[tokio::test]
    async fn relay_key_is_matched_exactly_after_trimming() {
        let rig = Rig::new(RELAY_KEY).await;
        let padded = rig.relay_get("/sessions", None).header("Authorization", format!("Bearer  {RELAY_KEY} "));
        assert_eq!(status(padded).await, StatusCode::OK);
        assert_eq!(status(rig.relay_get("/sessions", Some(&RELAY_KEY.to_uppercase()))).await, StatusCode::UNAUTHORIZED);

        let no_key = Rig::new("").await;
        assert_eq!(status(no_key.relay_get("/sessions", None).header("Authorization", "Bearer ")).await, StatusCode::UNAUTHORIZED);
        assert_eq!(status(no_key.relay_get("/sessions", Some(RELAY_KEY))).await, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn forwarded_and_relay_requests_cannot_pair_or_reach_admin_even_without_x_forwarded_for() {
        let rig = Rig::new(RELAY_KEY).await;
        let code = rig.devices.issue_pairing_code(Utc::now());
        let body = json!({ "code": code, "deviceName": "Far phone" }).to_string();
        let far = |b: reqwest::RequestBuilder| b.header("X-Forwarded-For", "203.0.113.9");
        assert_eq!(status(far(rig.post("/pair", None, &body))).await, StatusCode::NOT_FOUND);
        assert_eq!(status(far(rig.post("/admin/pair-code", None, "").header("X-Admin-Token", ADMIN))).await, StatusCode::NOT_FOUND);
        assert_eq!(status(far(rig.post("/admin/quit", None, "").header("X-Admin-Token", ADMIN))).await, StatusCode::NOT_FOUND);

        assert_eq!(status(rig.relay_post("/pair", None, &body)).await, StatusCode::NOT_FOUND);
        assert_eq!(status(rig.relay_post("/admin/pair-code", None, "").header("X-Admin-Token", ADMIN)).await, StatusCode::NOT_FOUND);
        assert_eq!(status(rig.relay_post("/admin/quit", None, "").header("X-Admin-Token", ADMIN)).await, StatusCode::NOT_FOUND);
        assert_eq!(status(rig.relay_get("/devices", None).header("X-Admin-Token", ADMIN)).await, StatusCode::UNAUTHORIZED);

        assert_eq!(status(rig.post("/pair", None, &body)).await, StatusCode::OK);
    }

    #[tokio::test]
    async fn health_is_open_and_says_nothing() {
        let rig = Rig::new(RELAY_KEY).await;
        let res = rig.get("/health", None).send().await.unwrap();
        assert_eq!(res.status(), StatusCode::NO_CONTENT);
        assert!(res.text().await.unwrap().is_empty());
        assert_eq!(status(rig.relay_get("/health", None)).await, StatusCode::NO_CONTENT);
        assert_eq!(status(rig.get("/health", None).header("X-Forwarded-For", "203.0.113.9")).await, StatusCode::NO_CONTENT);
    }

    #[tokio::test]
    async fn origin_follows_the_forwarded_scheme_and_defaults_to_https_on_relay() {
        let rig = Rig::new(RELAY_KEY).await;
        let url = rig.relay_ws(&format!("/events?token={RELAY_KEY}"));
        let https = format!("https://127.0.0.1:{}", rig.server.relay_port());
        let mut secure = ws_connect(&url, &[("Origin", &https), ("X-Forwarded-Proto", "https")]).await.unwrap();
        assert!(next_text(&mut secure).await.contains("sessions"));
        secure.close(None).await.unwrap();
        let http = format!("http://127.0.0.1:{}", rig.server.relay_port());
        assert!(ws_connect(&url, &[("Origin", &http), ("X-Forwarded-Proto", "https")]).await.is_err());
        assert!(ws_connect(&url, &[("Origin", &http)]).await.is_err());
    }

    #[tokio::test]
    async fn revoking_the_relay_device_is_not_a_thing() {
        let rig = Rig::new(RELAY_KEY).await;
        let mut ws = ws_connect(&rig.relay_ws(&format!("/events?token={RELAY_KEY}")), &[]).await.unwrap();
        assert!(next_text(&mut ws).await.contains("sessions"));
        assert_eq!(status(rig.http.delete(rig.url("/devices/relay")).header("X-Admin-Token", ADMIN)).await, StatusCode::NOT_FOUND);
        tokio::time::sleep(Duration::from_millis(500)).await;
        rig.server.catalog_changed();
        assert!(next_text(&mut ws).await.contains("sessions"));
        ws.close(None).await.unwrap();
    }

    #[tokio::test]
    async fn identity_is_disabled_and_meta_never_downgrades_relay_or_leaks_direct_tokens_on_plaintext_lan() {
        let rig = Rig::new(RELAY_KEY).await;
        rig.server.hooks().lan_address = Some(Arc::new(|| "192.0.2.10".into()));
        rig.server.hooks().pages = Some(Arc::new(|| vec![Arc::new(FixedPage { id: "web", direct: true }) as Arc<dyn PhonePageSource>]));
        let nonce = "00112233445566778899aabbccddeeff";
        assert_eq!(status(rig.get(&format!("/identity?nonce={nonce}"), None)).await, StatusCode::NOT_FOUND);
        assert_eq!(status(rig.relay_get(&format!("/identity?nonce={nonce}"), None)).await, StatusCode::NOT_FOUND);

        let relay_meta = json_of(rig.relay_get("/meta", Some(RELAY_KEY))).await;
        assert_eq!(relay_meta["lan"], Value::Null);
        assert_eq!(relay_meta["pages"][0]["token"], json!("tok"));

        let lan_non_loopback: Value = serde_json::from_str(&rig.server.meta_json(false, false)).unwrap();
        assert_eq!(lan_non_loopback["pages"][0]["token"], Value::Null);
        assert_eq!(lan_non_loopback["pages"][0]["authPath"], Value::Null);
    }

    #[tokio::test]
    async fn in_flight_relay_upgrade_is_cut_when_mobile_listener_rotates_key_or_stops() {
        let rig = Rig::new(RELAY_KEY).await;
        let paused = Arc::new(tokio::sync::Notify::new());
        let resume = Arc::new(tokio::sync::Notify::new());
        let (p, q) = (paused.clone(), resume.clone());
        rig.server.hooks().before_register_for_tests = Some(Arc::new(move || {
            let (p, q) = (p.clone(), q.clone());
            Box::pin(async move {
                p.notify_one();
                q.notified().await;
            })
        }));

        let url = rig.relay_ws(&format!("/events?token={RELAY_KEY}"));
        let connecting = tokio::spawn(async move { ws_connect(&url, &[]).await });
        tokio::time::timeout(Duration::from_secs(10), paused.notified()).await.unwrap();
        rig.server.set_mobile_listener(true, 0, "rotated-relay-key").await.unwrap();
        resume.notify_one();
        let mut ws = connecting.await.unwrap().unwrap();
        let frame = next_text(&mut ws).await;
        assert!(frame == "<close 1001>" || frame == "<close 4401>", "{frame}");
        rig.server.hooks().before_register_for_tests = None;
    }

    #[tokio::test]
    async fn mobile_listener_caps_concurrent_connections_without_blocking_relay_or_desktop() {
        let rig = Rig::with(RELAY_KEY, 0, 0).await;
        let mut held = Vec::new();
        for _ in 0..MAX_MOBILE_CONNECTIONS {
            held.push(TcpStream::connect(("127.0.0.1", rig.server.port())).await.unwrap());
        }
        wait_until(|| rig.server.mobile_slots.available_permits() == 0).await;

        let desktop = rig.http.get(format!("http://127.0.0.1:{}/health", rig.server.desktop_port())).send().await.unwrap();
        assert_eq!(desktop.status(), StatusCode::NO_CONTENT);
        assert_eq!(status(rig.relay_get("/health", None)).await, StatusCode::NO_CONTENT);

        let extra = rig.get("/health", None).send().await;
        assert!(extra.is_err(), "connections past the mobile cap must be dropped immediately");
        drop(held);
        wait_until(|| rig.server.mobile_slots.available_permits() == MAX_MOBILE_CONNECTIONS).await;
        assert_eq!(status(rig.get("/health", None)).await, StatusCode::NO_CONTENT);
    }

    #[tokio::test]
    async fn stopping_the_mobile_listener_closes_live_sockets_with_1001() {
        let rig = Rig::new(RELAY_KEY).await;
        let mut ws = ws_connect(&rig.relay_ws(&format!("/events?token={RELAY_KEY}")), &[]).await.unwrap();
        assert!(next_text(&mut ws).await.contains("sessions"));
        rig.server.set_mobile_listener(false, 0, "").await.unwrap();
        assert_eq!(next_text(&mut ws).await, "<close 1001>");
    }

    #[tokio::test]
    async fn truncated_pair_post_is_dropped_without_running_redeem() {
        use tokio::io::AsyncWriteExt;
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(crate::device_store::DeviceStore::new(dir.path().join("devices.json")));
        let mut config = GatewayConfig::new(store.clone(), Arc::new(Vec::new), Arc::new(|_| None), ADMIN);
        config.bind = IpAddr::V4(Ipv4Addr::LOCALHOST);
        config.port = 0;
        let server = GatewayServer::new(config);
        server.start().await.unwrap();

        let code = store.issue_pairing_code(Utc::now());
        for _ in 0..6 {
            let mut tcp = TcpStream::connect(("127.0.0.1", server.port())).await.unwrap();
            tcp.write_all(b"POST /pair HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 50\r\n\r\n{\"code\":\"BAD")
                .await
                .unwrap();
            tcp.shutdown().await.unwrap();
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(store.redeem(&code, "Legit", Utc::now()).is_some(), "truncated POST /pair must not consume pairing attempts");
        server.shutdown().await;
    }

    #[test]
    fn hmac_matches_rfc_4231_for_a_long_key() {
        let key = [0xaau8; 131];
        let mac = hmac_sha256(&key, b"Test Using Larger Than Block-Size Key - Hash Key First");
        assert_eq!(hex_lower(&mac), "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54");
    }

    #[test]
    fn header_text_with_multibyte_characters_is_read_without_panicking() {
        assert!(accepts_gzip("gzip;a\u{e9}"));
        assert!(!accepts_gzip("\u{e9}gzip"));
        let r = mini_http::parse("GET /x HTTP/1.1\r\nAuthorization: Beare\u{e9}x\r\n\r\n", Vec::new()).unwrap();
        assert_eq!(bearer_token(&r), None);
        let r = mini_http::parse("GET /x HTTP/1.1\r\nAuthorization: bearer t\u{e9}k\r\n\r\n", Vec::new()).unwrap();
        assert_eq!(bearer_token(&r).as_deref(), Some("t\u{e9}k"));
    }

    #[test]
    fn gzip_is_refused_only_by_a_zero_quality() {
        assert!(accepts_gzip("gzip, deflate"));
        assert!(accepts_gzip("deflate, GZIP;q=0.5"));
        assert!(!accepts_gzip("gzip;q=0"));
        assert!(!accepts_gzip("gzip; q=0.0"));
        assert!(!accepts_gzip("deflate, br"));
        assert!(!accepts_gzip(""));
    }

    #[test]
    fn desktop_paths_are_matched_case_insensitively() {
        for p in ["/desktop", "/DESKTOP", "/desktop/snapshot", "/Desktop/x"] {
            assert!(is_desktop_path(p), "{p}");
        }
        for p in ["/desktopx", "/desk", "/mobile/desktop/x", ""] {
            assert!(!is_desktop_path(p), "{p}");
        }
    }

    #[test]
    fn host_replaced_records_redirect_for_mobile_reconnects_and_control_routes() {
        let devices = Arc::new(test_support::FakeDevices::default());
        let hosts: Arc<Mutex<Vec<HostRecord>>> = Arc::new(Mutex::new(vec![HostRecord {
            id: "awake1".into(),
            provider: "Agy".into(),
            port: 44444,
            ..Default::default()
        }]));
        let h = hosts.clone();
        let config = GatewayConfig::new(
            devices,
            Arc::new(Vec::new),
            Arc::new(move |id| h.lock().unwrap().iter().find(|r| r.id.eq_ignore_ascii_case(id)).cloned()),
            "ADM",
        );
        let server = GatewayServer::new(config);
        assert!(server.lookup_host("hib1").is_none());
        server.host_replaced("hib1", "awake1", None);
        assert_eq!(server.resolve_host_id("hib1"), "awake1");
        assert_eq!(server.lookup_host("hib1").unwrap().id, "awake1");
    }
}
