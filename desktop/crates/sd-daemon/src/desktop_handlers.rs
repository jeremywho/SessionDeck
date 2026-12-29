//! The daemon's `/desktop/*` routes and `WS /desktop/events` frames (`Daemon/DesktopHandlers.cs`). Every side effect
//! goes through the [`DesktopBackend`] it is handed, so tests drive it with fakes. Processes are only killed or looked up
//! by ids this daemon found itself: adopt and focus take a session id and act on the session the last scan saw outside
//! the deck, never on a pid a client sent.

use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;

use chrono::{DateTime, NaiveDate, Utc};
use regex::Regex;
use serde::Serialize;
use serde_json::{Map, Value, json};

use sd_host::HostRecord;
use sd_host::chat_stream;
use sd_protocol::{
    AdoptRequest, Board, DeckLayout, DesktopSessionEntry, DesktopSessionsPayload, DesktopStartRequest, DeviceInfo, FirewallResult,
    HibernateIdleResponse, HibernatedTranscript, HostLaunchResult, HostRestartResult, MachineLoad, OpenLinkResult, ProfilesResult, RelayStatus,
    SessionGroup, Settings, UsageSnapshot, WakeRequest,
};

use crate::gateway_server::GatewayServer;
use crate::mini_http::utc_text;
use crate::types::{
    BoxFuture, DesktopApi, DesktopResponse, PairedDevice, PrBoardUpdate, SessionInfo, SessionProvider, SessionState, UpkeepCandidate,
    UpkeepDecision,
};

const MAX_SESSION_ID: usize = 128;

const KNOWN: [&str; 20] = [
    "/desktop/snapshot",
    "/desktop/sessions",
    "/desktop/sessions/adopt",
    "/desktop/sessions/mcp-auth",
    "/desktop/sessions/hibernate-idle",
    "/desktop/read",
    "/desktop/read-all",
    "/desktop/groups",
    "/desktop/layout",
    "/desktop/settings",
    "/desktop/visibility",
    "/desktop/prs/refresh",
    "/desktop/prs/toggle-section",
    "/desktop/prs/toggle-series",
    "/desktop/open-link",
    "/desktop/focus-external",
    "/desktop/profiles",
    "/desktop/pair-code",
    "/desktop/firewall",
    "/desktop/devices",
];

/// The `WS /desktop/events` envelopes.
pub struct DesktopFrames;

impl DesktopFrames {
    fn frame<T: Serialize + ?Sized>(kind: &str, key: &str, value: &T) -> String {
        let mut node = Map::new();
        node.insert("type".into(), Value::String(kind.into()));
        node.insert(key.into(), serde_json::to_value(value).unwrap_or(Value::Null));
        Value::Object(node).to_string()
    }

    pub fn sessions(p: &DesktopSessionsPayload) -> String {
        json!({ "type": "sessions", "sessions": p.sessions, "external": p.external, "externalCount": p.external_count }).to_string()
    }

    pub fn usage(usage: &UsageSnapshot) -> String {
        Self::frame("usage", "usage", usage)
    }

    pub fn board(board: &Board) -> String {
        Self::frame("prs", "board", board)
    }

    /// A board whose only change is when it was fetched or its last error is updated in place.
    pub fn prs(update: &PrBoardUpdate) -> String {
        if update.full_change {
            Self::board(&update.board)
        } else {
            json!({ "type": "prsFetched", "fetchedAt": update.board.fetched_at, "error": update.board.error }).to_string()
        }
    }

    pub fn machine(machine: Option<&MachineLoad>) -> String {
        Self::frame("machine", "machine", &machine)
    }

    pub fn relay(relay: Option<&RelayStatus>) -> String {
        Self::frame("relay", "relay", &relay)
    }

    pub fn settings(settings: &Settings) -> String {
        Self::frame("settings", "settings", settings)
    }

    pub fn devices(devices: &[PairedDevice]) -> String {
        Self::frame("devices", "devices", &Self::device_list(devices))
    }

    /// What a client may see of a paired device: never its token hash.
    pub fn device_list(devices: &[PairedDevice]) -> Vec<DeviceInfo> {
        devices
            .iter()
            .map(|d| DeviceInfo {
                id: d.id.clone(),
                name: d.name.clone(),
                paired_at_utc: utc_text(d.paired_at_utc),
                last_seen_utc: utc_text(d.last_seen_utc),
            })
            .collect()
    }

    pub fn host_replaced(old_host_id: &str, new_host_id: &str, host: Option<&DesktopSessionEntry>) -> String {
        json!({ "type": "hostReplaced", "oldHostId": old_host_id, "newHostId": new_host_id, "host": host }).to_string()
    }
}

/// A host as the last scan saw it, with the session it runs and the session id the host now serves.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HostDetail {
    pub host: HostRecord,
    pub info: SessionInfo,
    pub live_session_id: String,
}

pub type Callback = Box<dyn Fn() + Send + Sync>;
pub type UsageCallback = Box<dyn Fn(&UsageSnapshot) + Send + Sync>;
pub type PrsCallback = Box<dyn Fn(&PrBoardUpdate) + Send + Sync>;
pub type HostReplacedCallback = Arc<dyn Fn(&str, &str, Option<&DesktopSessionEntry>) + Send + Sync>;

/// The single-writer services behind the desktop routes (`DesktopStateService`, `DesktopActionService`,
/// `UsageService`, `PrBoardService`, `UpkeepService` and `DeviceStore` in the C# daemon). Errors are the message the
/// service threw; the route decides the status.
pub trait DesktopBackend: Send + Sync {
    fn on_sessions_changed(&self, callback: Callback);
    fn on_settings_changed(&self, callback: Callback);
    fn on_usage_changed(&self, callback: UsageCallback);
    fn on_prs_changed(&self, callback: PrsCallback);

    /// True when this call took the files over from the window.
    fn take_ownership(&self) -> bool;
    fn release_ownership(&self);
    fn debounced_refresh(&self);
    fn rebuild(&self);
    fn desktop_sessions(&self) -> DesktopSessionsPayload;
    fn settings_snapshot(&self) -> Settings;
    fn host_detail(&self, host_id: &str) -> Option<HostDetail>;
    fn register_successor(&self, old_host_id: &str, new_host_id: &str);
    /// A session the last scan saw outside the deck.
    fn external_session(&self, session_id: &str) -> Option<SessionInfo>;
    fn is_restorable(&self, session: &SessionInfo) -> bool;
    fn mark_read(&self, session_id: &str);
    fn touch_viewed(&self, host_id: &str) {
        let _ = host_id;
    }
    fn mark_all_read(&self) -> i32;
    fn update_groups(&self, groups: Vec<SessionGroup>) -> Result<Vec<SessionGroup>, String>;
    fn update_layout(&self, layout: DeckLayout);
    /// The settings after the patch, and whether the gateway's part changed.
    fn patch_settings(&self, patch: &Value) -> Result<(Settings, bool), String>;
    fn remember_folder(&self, cwd: &str);
    fn folders(&self, settings: &Settings) -> Vec<String>;

    fn usage_latest(&self) -> UsageSnapshot;

    fn prs_current(&self) -> Board;
    fn prs_notify_sessions_changed(&self);
    fn prs_request_refresh(&self);
    fn prs_toggle_section(&self, name: &str) -> Board;
    fn prs_toggle_series(&self, key: &str) -> Board;
    fn prs_set_visibility(&self, visible: bool, has_pr_pane: bool);

    /// Nothing when the daemon runs no upkeep.
    fn upkeep_set_desktop_focus(&self, active_host_id: Option<&str>, focused: bool);
    fn upkeep_set_shown_hosts(&self, shown: &[String]) {
        let _ = shown;
    }
    fn can_auto_resume(&self, provider: SessionProvider, session_id: &str, transcript_path: &str, is_chat: bool) -> bool {
        let _ = (provider, session_id, transcript_path, is_chat);
        true
    }
    fn reload_host_record(&self, host: &HostRecord) -> Option<HostRecord> {
        let _ = host;
        None
    }
    fn woken_at(&self, host_id: &str) -> Option<DateTime<Utc>> {
        let _ = host_id;
        None
    }
    fn rename_hibernated_session(&self, host: &HostRecord, name: &str) -> Result<String, String> {
        let _ = (host, name);
        Err("renaming hibernated sessions is not wired".into())
    }

    fn devices(&self) -> Vec<PairedDevice>;
    fn issue_pairing_code(&self, now: DateTime<Utc>) -> String;
    fn code_expires_utc(&self) -> Option<DateTime<Utc>>;

    fn list_profiles(&self) -> ProfilesResult;
    /// `Ok(None)` when the provider or folder is unknown; `remember` is called with a folder the session started in.
    fn start_session(&self, request: &DesktopStartRequest, settings: &Settings, remember: &dyn Fn(&str)) -> Result<Option<HostLaunchResult>, String>;
    fn restart_session<'a>(&'a self, host: &'a HostRecord, info: &'a SessionInfo, settings: Settings) -> BoxFuture<'a, Result<HostRestartResult, String>>;
    fn hibernate_session<'a>(&'a self, host: &'a HostRecord, info: &'a SessionInfo) -> BoxFuture<'a, Result<(), String>> {
        let _ = (host, info);
        Box::pin(async { Err("hibernation is not wired".into()) })
    }
    fn wake_session<'a>(
        &'a self,
        host: &'a HostRecord,
        info: &'a SessionInfo,
        settings: Settings,
        prompt: String,
    ) -> BoxFuture<'a, Result<HostRestartResult, String>> {
        let _ = (host, info, settings, prompt);
        Box::pin(async { Err("wake is not wired".into()) })
    }
    fn read_hibernated_transcript(&self, host: &HostRecord) -> HibernatedTranscript {
        HibernatedTranscript { session: host.session_id.clone(), title: host.title.clone(), lines: Vec::new() }
    }
    fn is_restarting(&self, host_id: &str) -> bool;
    fn end_session(&self, host: &HostRecord, live_session_id: &str);
    fn host_alive(&self, host: &HostRecord) -> bool;
    fn forget_exited_host(&self, host: &HostRecord, live_session_id: &str);
    fn adopt_external(&self, request: &AdoptRequest, settings: &Settings) -> Result<HostLaunchResult, String>;
    fn spawn_mcp_auth(&self, host: &HostRecord, server: &str) -> Result<HostLaunchResult, String>;
    /// Blocking: reads another terminal's tabs. Called off the async threads.
    fn focus_external(&self, session: &SessionInfo) -> bool;
    fn open_link(&self, uri: &str) -> OpenLinkResult;
    fn allow_firewall(&self, port: i32) -> FirewallResult;
}

pub type MachineSource = Arc<dyn Fn() -> Option<MachineLoad> + Send + Sync>;
pub type RelaySource = Arc<dyn Fn() -> Option<RelayStatus> + Send + Sync>;
pub type PortSource = Arc<dyn Fn() -> u16 + Send + Sync>;
pub type AddressSource = Arc<dyn Fn() -> String + Send + Sync>;
pub type ApplyGateway = Arc<dyn Fn(Settings) -> BoxFuture<'static, ()> + Send + Sync>;
pub type Delay = Arc<dyn Fn(Duration) -> BoxFuture<'static, ()> + Send + Sync>;

pub struct DesktopContextOptions {
    pub machine: MachineSource,
    pub relay: RelaySource,
    /// The phone listener's port now; 0 while it is off.
    pub mobile_port: PortSource,
    pub lan_address: AddressSource,
    /// Starts, stops or moves the phone listener and relay after a `PATCH` changed the gateway settings.
    pub apply_gateway: Option<ApplyGateway>,
    pub delay: Delay,
}

impl Default for DesktopContextOptions {
    fn default() -> Self {
        Self {
            machine: Arc::new(|| None),
            relay: Arc::new(|| None),
            mobile_port: Arc::new(|| 0),
            lan_address: Arc::new(String::new),
            apply_gateway: None,
            delay: Arc::new(|d| Box::pin(tokio::time::sleep(d))),
        }
    }
}

type Handler<'a> = BoxFuture<'a, DesktopResponse>;

pub struct DesktopDaemonContext {
    backend: Arc<dyn DesktopBackend>,
    options: DesktopContextOptions,
    host_replaced: Mutex<Vec<HostReplacedCallback>>,
    shown_hosts: Mutex<Vec<String>>,
}

impl DesktopDaemonContext {
    pub fn new(backend: Arc<dyn DesktopBackend>, options: DesktopContextOptions) -> Arc<Self> {
        Arc::new(Self { backend, options, host_replaced: Mutex::new(Vec::new()), shown_hosts: Mutex::new(Vec::new()) })
    }

    fn is_shown_host(&self, host_id: &str) -> bool {
        self.shown_hosts.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|h| h.eq_ignore_ascii_case(host_id))
    }

    /// Re-verifies right before hibernating that the host was not just activated, did not start a
    /// turn, and has no active work (prevents TOCTOU races during multi-host hibernation batches).
    fn ready_for_idle_hibernate(&self, host_id: &str) -> Option<HostDetail> {
        if self.is_shown_host(host_id) {
            return None;
        }
        let detail = self.backend.host_detail(host_id)?;
        let fresh = self.backend.reload_host_record(&detail.host);
        let check = fresh.as_ref().unwrap_or(&detail.host);
        if check.hibernated || check.has_exited() || check.pending {
            return None;
        }
        let fresh_status = check.agent_status.trim().to_ascii_lowercase();
        if matches!(fresh_status.as_str(), "busy" | "waiting" | "scheduled") {
            return None;
        }
        let row = self.backend.desktop_sessions().sessions.into_iter().find(|e| e.host_id.eq_ignore_ascii_case(host_id))?;
        if row.host_exited
            || row.hibernated
            || row.kind != chat_stream::KIND
            || row.state != "Completed"
            || row.subagents > 0
            || row.background_tasks > 0
            || row.background_work > 0
        {
            return None;
        }
        Some(detail)
    }

    /// A host was replaced by a restart, asked for or unattended. The new host's entry is `None` when no scan has
    /// found it yet.
    pub fn on_host_replaced(&self, callback: HostReplacedCallback) {
        self.host_replaced.lock().unwrap_or_else(|e| e.into_inner()).push(callback);
    }

    /// Subscribes the server to every service's changes and serves this context on its desktop listener.
    pub fn attach(self: &Arc<Self>, server: &Arc<GatewayServer>) {
        let weak = Arc::downgrade(server);
        let backend = Arc::downgrade(&self.backend);
        let w = weak.clone();
        self.backend.on_sessions_changed(Box::new(move || {
            if let Some(s) = w.upgrade() {
                s.desktop_sessions_changed();
                s.catalog_changed();
            }
            if let Some(b) = backend.upgrade() {
                b.prs_notify_sessions_changed();
            }
        }));
        let w = weak.clone();
        self.backend.on_settings_changed(Box::new(move || with(&w, |s| s.settings_changed())));
        let w = weak.clone();
        self.backend.on_usage_changed(Box::new(move |u| with(&w, |s| s.usage_changed(u))));
        let w = weak.clone();
        self.backend.on_prs_changed(Box::new(move |p| with(&w, |s| s.pr_board_changed(p))));
        self.on_host_replaced(Arc::new(move |old, new, host| with(&weak, |s| s.host_replaced(old, new, host))));
        server.set_desktop(Some(self.clone() as Arc<dyn DesktopApi>));
    }

    pub fn snapshot_json(&self) -> String {
        let settings = self.backend.settings_snapshot();
        let sessions = self.backend.desktop_sessions();
        json!({
            "sessions": sessions.sessions,
            "external": sessions.external,
            "externalCount": sessions.external_count,
            "groups": settings.session_groups,
            "deck": settings.deck,
            "settings": settings,
            "usage": self.backend.usage_latest(),
            "prs": self.backend.prs_current(),
            "machine": (self.options.machine)(),
            "relay": (self.options.relay)(),
            "profiles": self.backend.list_profiles(),
            "folders": self.backend.folders(&settings),
            "devices": DesktopFrames::device_list(&self.backend.devices()),
        })
        .to_string()
    }

    pub async fn handle(&self, method: &str, path: &str, body: Vec<u8>) -> DesktopResponse {
        let host = host_route()
            .captures(path)
            .filter(|_| path != "/desktop/sessions/adopt" && path != "/desktop/sessions/hibernate-idle");
        let route = match &host {
            Some(c) => self.host_action(method, c.get(1).map_or("", |m| m.as_str()), c.get(2).map_or("", |m| m.as_str()), &body),
            None => self.route(method, path, &body),
        };
        let Some(route) = route else {
            return if host.is_some() || KNOWN.contains(&path) { DesktopResponse::method_not_allowed() } else { DesktopResponse::not_found() };
        };
        if method != "GET" {
            self.claim();
        }
        route.await
    }

    fn host_action<'a>(&'a self, method: &str, host_id: &'a str, action: &str, body: &'a [u8]) -> Option<Handler<'a>> {
        match (method, action) {
            ("POST", "restart") => Some(Box::pin(self.restart(host_id))),
            ("POST", "hibernate") => Some(Box::pin(self.hibernate(host_id))),
            ("POST", "wake") => Some(Box::pin(self.wake(host_id, body))),
            ("POST", "rename") => Some(later(move || self.rename(host_id, body))),
            ("GET", "transcript") => Some(Box::pin(self.transcript(host_id))),
            ("POST", "end") => Some(later(move || self.end(host_id))),
            ("DELETE", "") => Some(later(move || self.remove(host_id))),
            _ => None,
        }
    }

    fn route<'a>(&'a self, method: &str, path: &str, body: &'a [u8]) -> Option<Handler<'a>> {
        let b = &self.backend;
        Some(match (method, path) {
            ("GET", "/desktop/snapshot") => later(move || DesktopResponse { status: 200, json: Some(self.snapshot_json()) }),
            ("POST", "/desktop/sessions") => later(move || self.start(body)),
            ("POST", "/desktop/sessions/adopt") => later(move || self.adopt(body)),
            ("POST", "/desktop/sessions/mcp-auth") => later(move || self.mcp_auth(body)),
            ("POST", "/desktop/sessions/hibernate-idle") => Box::pin(self.hibernate_idle()),
            ("POST", "/desktop/read") => later(move || self.read(body)),
            ("POST", "/desktop/read-all") => later(move || DesktopResponse::of(200, &json!({ "count": b.mark_all_read() }))),
            ("PUT", "/desktop/groups") => later(move || self.groups(body)),
            ("PUT", "/desktop/layout") => later(move || self.layout(body)),
            ("PATCH", "/desktop/settings") => Box::pin(self.patch_settings(body)),
            ("POST", "/desktop/visibility") => later(move || self.visibility(body)),
            ("POST", "/desktop/prs/refresh") => later(move || {
                b.prs_request_refresh();
                DesktopResponse { status: 202, json: None }
            }),
            ("POST", "/desktop/prs/toggle-section") => later(move || match text_of(body, "name") {
                Some(section) => DesktopResponse::of(200, &json!({ "board": b.prs_toggle_section(&section) })),
                None => DesktopResponse::bad_json(),
            }),
            ("POST", "/desktop/prs/toggle-series") => later(move || match text_of(body, "key") {
                Some(series) => DesktopResponse::of(200, &json!({ "board": b.prs_toggle_series(&series) })),
                None => DesktopResponse::bad_json(),
            }),
            ("POST", "/desktop/open-link") => Box::pin(self.open_link(body)),
            ("POST", "/desktop/focus-external") => Box::pin(self.focus_external(body)),
            ("GET", "/desktop/profiles") => later(move || DesktopResponse::of(200, &b.list_profiles())),
            ("POST", "/desktop/pair-code") => later(move || self.pair_code()),
            ("GET", "/desktop/devices") => later(move || DesktopResponse::of(200, &json!({ "devices": DesktopFrames::device_list(&b.devices()) }))),
            ("POST", "/desktop/firewall") => Box::pin(self.firewall(body)),
            _ => return None,
        })
    }

    fn start(&self, body: &[u8]) -> DesktopResponse {
        let request = parse(body).and_then(|doc| serde_json::from_value::<DesktopStartRequest>(doc).ok());
        let Some(request) = request.filter(|r| !r.provider.trim().is_empty()) else {
            return DesktopResponse::error(400, "provider is required");
        };
        let settings = self.backend.settings_snapshot();
        let backend = self.backend.clone();
        let remember = move |cwd: &str| backend.remember_folder(cwd);
        match self.backend.start_session(&request, &settings, &remember) {
            Err(message) => DesktopResponse::error(400, message),
            Ok(None) => DesktopResponse::error(400, "unknown provider or folder"),
            Ok(Some(launched)) => {
                self.rebuild_soon();
                DesktopResponse::of(201, &launched)
            }
        }
    }

    async fn restart(&self, host_id: &str) -> DesktopResponse {
        let Some(detail) = self.backend.host_detail(host_id) else { return DesktopResponse::not_found() };
        match self.restart_core(&detail.host, &detail.info).await {
            Ok(result) => DesktopResponse::of(200, &result),
            Err(message) => DesktopResponse::error(if self.backend.is_restarting(host_id) { 409 } else { 400 }, message),
        }
    }

    /// The unattended restart upkeep asks for: the same path as the desktop's, so the client hears `hostReplaced`.
    pub async fn auto_restart(&self, decision: &UpkeepDecision) -> Result<bool, String> {
        let Some(detail) = self.backend.host_detail(&decision.host_id) else { return Ok(false) };
        self.restart_core(&detail.host, &detail.info).await?;
        Ok(true)
    }

    /// Unattended hibernation from upkeep: stops an idle chat host and leaves it dormant at 0 MB.
    pub async fn auto_hibernate(&self, host_id: &str) -> Result<bool, String> {
        let Some(detail) = self.ready_for_idle_hibernate(host_id) else { return Ok(false) };
        self.backend.hibernate_session(&detail.host, &detail.info).await?;
        let backend = self.backend.clone();
        let _ = tokio::task::spawn_blocking(move || backend.rebuild()).await;
        Ok(true)
    }

    fn rename(&self, host_id: &str, body: &[u8]) -> DesktopResponse {
        let Some(name) = text_of(body, "name") else { return DesktopResponse::bad_json() };
        let Some(detail) = self.backend.host_detail(host_id) else { return DesktopResponse::not_found() };
        match self.backend.rename_hibernated_session(&detail.host, &name) {
            Ok(actual) => {
                self.rebuild_soon();
                DesktopResponse::of(200, &json!({ "name": actual }))
            }
            Err(message) => DesktopResponse::error(400, message),
        }
    }

    /// Wakes a hibernated session and emits `hostReplaced`, for desktop, CLI, and mobile callers.
    pub async fn wake_host(&self, host_id: &str, prompt: &str) -> Result<HostRestartResult, String> {
        let Some(detail) = self.backend.host_detail(host_id) else {
            return Err(format!("no session for host {host_id}"));
        };
        self.wake_core(&detail.host, &detail.info, prompt).await
    }

    async fn hibernate(&self, host_id: &str) -> DesktopResponse {
        let Some(detail) = self.backend.host_detail(host_id) else { return DesktopResponse::not_found() };
        match self.backend.hibernate_session(&detail.host, &detail.info).await {
            Ok(()) => {
                let backend = self.backend.clone();
                let _ = tokio::task::spawn_blocking(move || backend.rebuild()).await;
                DesktopResponse::no_content()
            }
            Err(message) => DesktopResponse::error(if self.backend.is_restarting(host_id) { 409 } else { 400 }, message),
        }
    }

    async fn wake(&self, host_id: &str, body: &[u8]) -> DesktopResponse {
        let Some(detail) = self.backend.host_detail(host_id) else { return DesktopResponse::not_found() };
        let prompt = if body.is_empty() {
            String::new()
        } else {
            let Some(doc) = parse(body) else { return DesktopResponse::bad_json() };
            serde_json::from_value::<WakeRequest>(doc).map(|r| r.prompt).unwrap_or_default()
        };
        match self.wake_core(&detail.host, &detail.info, &prompt).await {
            Ok(result) => DesktopResponse::of(200, &result),
            Err(message) => DesktopResponse::error(if self.backend.is_restarting(host_id) { 409 } else { 400 }, message),
        }
    }

    async fn wake_core(&self, host: &HostRecord, info: &SessionInfo, prompt: &str) -> Result<HostRestartResult, String> {
        let result = self.backend.wake_session(host, info, self.backend.settings_snapshot(), prompt.to_string()).await?;
        if result.old_host_id != result.new_host_id {
            self.backend.register_successor(&result.old_host_id, &result.new_host_id);
            let entry = self.entry_after_rebuild(&result.new_host_id).await;
            let callbacks = self.host_replaced.lock().unwrap_or_else(|e| e.into_inner()).clone();
            for callback in callbacks {
                callback(&result.old_host_id, &result.new_host_id, entry.as_ref());
            }
        }
        Ok(result)
    }

    async fn transcript(&self, host_id: &str) -> DesktopResponse {
        let Some(detail) = self.backend.host_detail(host_id) else { return DesktopResponse::not_found() };
        let backend = self.backend.clone();
        let host = detail.host;
        let transcript = tokio::task::spawn_blocking(move || backend.read_hibernated_transcript(&host))
            .await
            .unwrap_or_default();
        DesktopResponse::of(200, &transcript)
    }

    async fn hibernate_idle(&self) -> DesktopResponse {
        use futures_util::stream::{self, StreamExt};
        let candidates = self.upkeep_candidates(&|provider, id, tx, is_chat| self.backend.can_auto_resume(provider, id, tx, is_chat));
        let host_ids: Vec<String> = candidates
            .into_iter()
            .filter(|c| c.can_hibernate && !self.is_shown_host(&c.host_id))
            .map(|c| c.host_id)
            .collect();
        let results: Vec<bool> = stream::iter(host_ids)
            .map(|host_id| async move {
                let Some(detail) = self.ready_for_idle_hibernate(&host_id) else {
                    return false;
                };
                self.backend.hibernate_session(&detail.host, &detail.info).await.is_ok()
            })
            .buffer_unordered(8)
            .collect()
            .await;
        let count = results.into_iter().filter(|&ok| ok).count() as i32;
        if count > 0 {
            let backend = self.backend.clone();
            let _ = tokio::task::spawn_blocking(move || backend.rebuild()).await;
        }
        DesktopResponse::of(200, &HibernateIdleResponse { count })
    }

    async fn restart_core(&self, host: &HostRecord, info: &SessionInfo) -> Result<HostRestartResult, String> {
        let result = self.backend.restart_session(host, info, self.backend.settings_snapshot()).await?;
        self.backend.register_successor(&result.old_host_id, &result.new_host_id);
        let entry = self.entry_after_rebuild(&result.new_host_id).await;
        let callbacks = self.host_replaced.lock().unwrap_or_else(|e| e.into_inner()).clone();
        for callback in callbacks {
            callback(&result.old_host_id, &result.new_host_id, entry.as_ref());
        }
        Ok(result)
    }

    /// A rebuild that arrives while another scan runs returns at once (that scan goes again), so the new host is
    /// waited for, briefly.
    async fn entry_after_rebuild(&self, host_id: &str) -> Option<DesktopSessionEntry> {
        for _ in 0..20 {
            let backend = self.backend.clone();
            let _ = tokio::task::spawn_blocking(move || backend.rebuild()).await;
            if let Some(entry) = self.backend.desktop_sessions().sessions.into_iter().find(|e| e.host_id == host_id) {
                return Some(entry);
            }
            (self.options.delay)(Duration::from_millis(100)).await;
        }
        None
    }

    fn end(&self, host_id: &str) -> DesktopResponse {
        let Some(detail) = self.backend.host_detail(host_id) else { return DesktopResponse::not_found() };
        self.backend.end_session(&detail.host, &detail.live_session_id);
        if detail.host.has_exited() || detail.host.hibernated {
            self.rebuild_soon();
        } else {
            self.rebuild_after_exit(detail.host);
        }
        DesktopResponse::no_content()
    }

    fn remove(&self, host_id: &str) -> DesktopResponse {
        let Some(detail) = self.backend.host_detail(host_id) else { return DesktopResponse::not_found() };
        if !detail.host.has_exited() && !detail.host.hibernated && self.backend.host_alive(&detail.host) {
            return DesktopResponse::error(409, "The session is still running; end it first.");
        }
        self.backend.forget_exited_host(&detail.host, &detail.live_session_id);
        self.rebuild_soon();
        DesktopResponse::no_content()
    }

    fn adopt(&self, body: &[u8]) -> DesktopResponse {
        let Some(doc) = parse(body) else { return DesktopResponse::bad_json() };
        let session_id = text(&doc, "sessionId").unwrap_or_default();
        let Some(external) = self.backend.external_session(&session_id) else { return DesktopResponse::not_found() };
        // A headless thread has no terminal to come back to; reopening one restarts somebody's automation.
        if !self.backend.is_restorable(&external) {
            return DesktopResponse::error(409, "Only a session someone sits in front of can be adopted.");
        }
        let request = AdoptRequest {
            session_id: external.session_id.clone(),
            pid: i32::try_from(external.pid).unwrap_or(i32::MAX),
            provider: external.provider.to_string(),
            cwd: external.cwd.clone(),
            name: external.display_name().to_string(),
            chat: flag(&doc, "chat"),
            ..Default::default()
        };
        match self.backend.adopt_external(&request, &self.backend.settings_snapshot()) {
            Err(message) => DesktopResponse::error(400, message),
            Ok(launched) => {
                self.rebuild_soon();
                DesktopResponse::of(201, &launched)
            }
        }
    }

    fn mcp_auth(&self, body: &[u8]) -> DesktopResponse {
        let Some(doc) = parse(body) else { return DesktopResponse::bad_json() };
        let detail = self.backend.host_detail(&text(&doc, "hostId").unwrap_or_default());
        let Some(detail) = detail.filter(|d| d.host.provider.eq_ignore_ascii_case("Agy")) else {
            return DesktopResponse::not_found();
        };
        match self.backend.spawn_mcp_auth(&detail.host, &text(&doc, "server").unwrap_or_default()) {
            Err(message) => DesktopResponse::error(400, message),
            Ok(launched) => {
                self.rebuild_soon();
                DesktopResponse::of(201, &launched)
            }
        }
    }

    async fn open_link(&self, body: &[u8]) -> DesktopResponse {
        let Some(uri) = text_of(body, "uri") else { return DesktopResponse::bad_json() };
        let backend = self.backend.clone();
        let result = tokio::task::spawn_blocking(move || backend.open_link(&uri))
            .await
            .unwrap_or_else(|_| OpenLinkResult { action: "none".into(), target: String::new(), opened: false });
        DesktopResponse::of(200, &result)
    }

    async fn focus_external(&self, body: &[u8]) -> DesktopResponse {
        let Some(doc) = parse(body) else { return DesktopResponse::bad_json() };
        // Never a deck-hosted session: its window is the deck's own, and reading it through UI Automation slows the deck for good.
        let Some(external) = self.backend.external_session(&text(&doc, "sessionId").unwrap_or_default()) else {
            return DesktopResponse::not_found();
        };
        let backend = self.backend.clone();
        let focused = tokio::task::spawn_blocking(move || backend.focus_external(&external)).await.unwrap_or(false);
        DesktopResponse::of(200, &json!({ "focused": focused }))
    }

    fn read(&self, body: &[u8]) -> DesktopResponse {
        let session_id = text_of(body, "sessionId").unwrap_or_default();
        if session_id.is_empty() || session_id.encode_utf16().count() > MAX_SESSION_ID {
            return DesktopResponse::error(400, "sessionId is required");
        }
        self.backend.mark_read(&session_id);
        DesktopResponse::no_content()
    }

    fn groups(&self, body: &[u8]) -> DesktopResponse {
        let Some(list) = parse(body).and_then(|mut doc| doc.as_object_mut().and_then(|o| o.remove("groups"))).filter(Value::is_array) else {
            return DesktopResponse::bad_json();
        };
        let Ok(groups) = serde_json::from_value::<Vec<SessionGroup>>(list) else { return DesktopResponse::bad_json() };
        match self.backend.update_groups(groups) {
            Ok(groups) => DesktopResponse::of(200, &json!({ "groups": groups })),
            Err(message) => DesktopResponse::error(400, message),
        }
    }

    fn layout(&self, body: &[u8]) -> DesktopResponse {
        let Some(layout) = parse(body).and_then(|doc| serde_json::from_value::<DeckLayout>(doc).ok()) else {
            return DesktopResponse::bad_json();
        };
        self.backend.update_layout(layout);
        DesktopResponse::no_content()
    }

    async fn patch_settings(&self, body: &[u8]) -> DesktopResponse {
        let Some(doc) = parse(body) else { return DesktopResponse::bad_json() };
        let (updated, gateway_changed) = match self.backend.patch_settings(&doc) {
            Ok(r) => r,
            Err(message) => return DesktopResponse::error(400, message),
        };
        if gateway_changed && let Some(apply) = &self.options.apply_gateway {
            apply(updated.clone()).await;
        }
        DesktopResponse::of(200, &updated)
    }

    fn visibility(&self, body: &[u8]) -> DesktopResponse {
        let Some(doc) = parse(body) else { return DesktopResponse::bad_json() };
        let visible = flag(&doc, "visible");
        let focused = flag(&doc, "focused");
        let active = text(&doc, "activeHostId").filter(|id| !id.is_empty());
        let mut shown: Vec<String> = property(&doc, "shownHostIds")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string).collect())
            .unwrap_or_default();
        if let Some(a) = &active
            && !shown.iter().any(|h| h.eq_ignore_ascii_case(a))
        {
            shown.push(a.clone());
        }
        *self.shown_hosts.lock().unwrap_or_else(|e| e.into_inner()) = shown.clone();
        self.backend.prs_set_visibility(visible, flag(&doc, "hasPrPane"));
        self.backend.upkeep_set_desktop_focus(active.as_deref(), focused);
        self.backend.upkeep_set_shown_hosts(&shown);
        if visible && focused {
            for host_id in &shown {
                self.backend.touch_viewed(host_id);
            }
        }
        DesktopResponse::no_content()
    }

    fn pair_code(&self) -> DesktopResponse {
        let code = self.backend.issue_pairing_code(Utc::now());
        let port = (self.options.mobile_port)();
        let lan = if port > 0 { (self.options.lan_address)() } else { String::new() };
        let reachable = !lan.is_empty() && !lan.starts_with("127.");
        DesktopResponse::of(
            200,
            &json!({
                "code": code,
                "expiresAtUtc": self.backend.code_expires_utc().map(utc_text),
                "qrPayload": reachable.then(|| qr_payload(&lan, port, &code)),
                "lanBase": reachable.then(|| format!("http://{lan}:{port}")),
            }),
        )
    }

    async fn firewall(&self, body: &[u8]) -> DesktopResponse {
        let mut port = i32::from(self.backend.settings_snapshot().gateway.port);
        if !body.is_empty() {
            let Some(doc) = parse(body) else { return DesktopResponse::bad_json() };
            if let Some(asked) = property(&doc, "port").and_then(Value::as_i64).and_then(|p| i32::try_from(p).ok()) {
                port = asked;
            }
        }
        let backend = self.backend.clone();
        let result = tokio::task::spawn_blocking(move || backend.allow_firewall(port))
            .await
            .unwrap_or_else(|e| FirewallResult { ok: false, error: format!("Firewall task failed: {e}") });
        DesktopResponse::of(200, &result)
    }

    /// The deck's hosts as upkeep judges them. A host is restartable unattended only when its live conversation is
    /// provably resumable and no subagent of its own is running, as in the window's rule.
    pub fn upkeep_candidates(&self, can_auto_resume: &dyn Fn(SessionProvider, &str, &str, bool) -> bool) -> Vec<UpkeepCandidate> {
        let mut list = Vec::new();
        for e in self.backend.desktop_sessions().sessions {
            let Some(provider) = SessionProvider::parse_ci(&e.provider) else { continue };
            let Some(state) = SessionState::parse_exact(&e.state) else { continue };
            let is_chat = e.kind == chat_stream::KIND;
            let pending = self.backend.host_detail(&e.host_id).is_some_and(|d| d.host.pending);
            let has_active_work = e.subagents > 0 || e.background_tasks > 0 || e.background_work > 0 || pending;
            let candidate = !e.host_exited && !e.hibernated && e.can_restart && state == SessionState::Completed && !has_active_work;
            let resumable = candidate && can_auto_resume(provider, &e.session_id, &e.transcript_path, is_chat);
            let can_restart = resumable;
            let can_hibernate = candidate
                && is_chat
                && (resumable || (matches!(provider, SessionProvider::OpenCode | SessionProvider::Aeh) && !e.session_id.is_empty()));
            let since = (e.state_updated_at_ms > 0).then(|| DateTime::from_timestamp_millis(e.state_updated_at_ms)).flatten().unwrap_or_else(min_value);
            let read_at = (e.read_at_ms > 0).then(|| DateTime::from_timestamp_millis(e.read_at_ms)).flatten();
            let woken_at = self.backend.woken_at(&e.host_id);
            list.push(UpkeepCandidate {
                host_id: e.host_id,
                session_id: e.session_id,
                provider,
                running_version: e.version,
                host_protocol: e.protocol,
                chat_revision: e.chat_revision,
                is_chat,
                has_exited: e.host_exited,
                hibernated: e.hibernated,
                state,
                state_since: since,
                read_at,
                woken_at,
                env_behind: e.env_behind,
                can_restart,
                can_hibernate,
                has_active_work,
            });
        }
        list
    }

    fn rebuild_soon(&self) {
        let backend = self.backend.clone();
        drop(tokio::task::spawn_blocking(move || backend.rebuild()));
    }

    /// A kill is fire-and-forget, and the host's process exits after its last record write, which no watcher sees:
    /// the scan that drops it is asked for here.
    fn rebuild_after_exit(&self, host: HostRecord) {
        let backend = self.backend.clone();
        let delay = self.options.delay.clone();
        drop(tokio::spawn(async move {
            for _ in 0..30 {
                delay(Duration::from_millis(100)).await;
                if !backend.host_alive(&host) {
                    break;
                }
            }
            let _ = tokio::task::spawn_blocking(move || backend.rebuild()).await;
        }));
    }
}

impl DesktopApi for DesktopDaemonContext {
    fn claim(&self) {
        if self.backend.take_ownership() {
            self.backend.debounced_refresh();
        }
    }

    fn release(&self) {
        self.backend.release_ownership();
    }

    fn initial_frames(&self) -> Vec<String> {
        vec![
            self.sessions_frame(),
            DesktopFrames::usage(&self.backend.usage_latest()),
            DesktopFrames::board(&self.backend.prs_current()),
            DesktopFrames::machine((self.options.machine)().as_ref()),
            DesktopFrames::relay((self.options.relay)().as_ref()),
            self.settings_frame(),
        ]
    }

    fn sessions_frame(&self) -> String {
        DesktopFrames::sessions(&self.backend.desktop_sessions())
    }

    fn settings_frame(&self) -> String {
        DesktopFrames::settings(&self.backend.settings_snapshot())
    }

    fn devices_frame(&self) -> String {
        DesktopFrames::devices(&self.backend.devices())
    }

    fn handle_async<'a>(&'a self, method: &'a str, path: &'a str, body: Vec<u8>) -> BoxFuture<'a, DesktopResponse> {
        Box::pin(self.handle(method, path, body))
    }
}

pub fn qr_payload(host: &str, port: u16, code: &str) -> String {
    format!("sessiondeck://pair?host={host}&port={port}&code={code}")
}

fn with(server: &Weak<GatewayServer>, f: impl FnOnce(&GatewayServer)) {
    if let Some(s) = server.upgrade() {
        f(&s);
    }
}

/// The handler runs when awaited, after the request has claimed the files.
fn later<'a>(handler: impl FnOnce() -> DesktopResponse + Send + 'a) -> Handler<'a> {
    Box::pin(async move { handler() })
}

fn min_value() -> DateTime<Utc> {
    NaiveDate::from_ymd_opt(1, 1, 1).and_then(|d| d.and_hms_opt(0, 0, 0)).map(|d| d.and_utc()).unwrap_or(DateTime::<Utc>::MIN_UTC)
}

fn host_route() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^/desktop/sessions/([A-Za-z0-9]+)(?:/(restart|end|hibernate|wake|rename|transcript))?$").expect("valid regex"))
}

fn parse(body: &[u8]) -> Option<Value> {
    if body.is_empty() {
        return None;
    }
    serde_json::from_slice::<Value>(body).ok().filter(Value::is_object)
}

fn property<'a>(doc: &'a Value, name: &str) -> Option<&'a Value> {
    doc.as_object()?.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v)
}

fn text(doc: &Value, name: &str) -> Option<String> {
    property(doc, name).and_then(Value::as_str).map(str::to_string)
}

fn text_of(body: &[u8], name: &str) -> Option<String> {
    parse(body).and_then(|doc| text(&doc, name))
}

fn flag(doc: &Value, name: &str) -> bool {
    property(doc, name) == Some(&Value::Bool(true))
}

#[cfg(test)]
pub(crate) mod fake_backend {
    use std::collections::HashSet;
    use std::sync::Mutex;

    use super::*;

    #[derive(Default)]
    pub struct FakeState {
        pub owned: bool,
        pub takes: i32,
        pub releases: i32,
        pub refreshes: i32,
        pub rebuilds: i32,
        pub sessions: DesktopSessionsPayload,
        pub settings: Settings,
        pub hosts: Vec<HostDetail>,
        pub external: Vec<SessionInfo>,
        pub restorable: bool,
        pub alive: bool,
        pub restarting: HashSet<String>,
        pub successors: Vec<(String, String)>,
        pub ended: Vec<String>,
        pub forgotten: Vec<String>,
        pub hibernated: Vec<String>,
        pub woken: Vec<(String, String)>,
        pub renamed: Vec<(String, String)>,
        pub viewed: Vec<String>,
        pub transcripts: std::collections::HashMap<String, Vec<String>>,
        pub read: Vec<String>,
        pub remembered: Vec<String>,
        pub layouts: i32,
        pub visibility: Vec<(bool, bool)>,
        pub focus: Vec<(Option<String>, bool)>,
        pub refreshes_asked: i32,
        pub devices: Vec<PairedDevice>,
        pub code: String,
        pub firewall_ports: Vec<i32>,
        pub mcp_auth: Vec<(String, String)>,
        pub adopted: Vec<AdoptRequest>,
        pub focused: Vec<String>,
        /// The new host appears in the sessions after this many rebuilds following a restart.
        pub new_host_after: Option<(String, i32)>,
    }

    #[derive(Default)]
    pub struct FakeBackend {
        pub state: Mutex<FakeState>,
        sessions_changed: Mutex<Vec<Callback>>,
        settings_changed: Mutex<Vec<Callback>>,
        usage_changed: Mutex<Vec<UsageCallback>>,
        prs_changed: Mutex<Vec<PrsCallback>>,
    }

    impl FakeBackend {
        pub fn s(&self) -> std::sync::MutexGuard<'_, FakeState> {
            self.state.lock().unwrap()
        }

        pub fn raise_sessions_changed(&self) {
            for c in self.sessions_changed.lock().unwrap().iter() {
                c();
            }
        }

        pub fn raise_settings_changed(&self) {
            for c in self.settings_changed.lock().unwrap().iter() {
                c();
            }
        }

        pub fn raise_usage_changed(&self, usage: &UsageSnapshot) {
            for c in self.usage_changed.lock().unwrap().iter() {
                c(usage);
            }
        }

        pub fn raise_prs_changed(&self, update: &PrBoardUpdate) {
            for c in self.prs_changed.lock().unwrap().iter() {
                c(update);
            }
        }
    }

    impl DesktopBackend for FakeBackend {
        fn on_sessions_changed(&self, callback: Callback) {
            self.sessions_changed.lock().unwrap().push(callback);
        }
        fn on_settings_changed(&self, callback: Callback) {
            self.settings_changed.lock().unwrap().push(callback);
        }
        fn on_usage_changed(&self, callback: UsageCallback) {
            self.usage_changed.lock().unwrap().push(callback);
        }
        fn on_prs_changed(&self, callback: PrsCallback) {
            self.prs_changed.lock().unwrap().push(callback);
        }
        fn take_ownership(&self) -> bool {
            let mut s = self.s();
            s.takes += 1;
            let took = !s.owned;
            s.owned = true;
            took
        }
        fn release_ownership(&self) {
            let mut s = self.s();
            s.owned = false;
            s.releases += 1;
        }
        fn debounced_refresh(&self) {
            self.s().refreshes += 1;
        }
        fn rebuild(&self) {
            let mut s = self.s();
            s.rebuilds += 1;
            if let Some((id, left)) = s.new_host_after.clone() {
                if left <= 1 {
                    s.sessions.sessions.push(DesktopSessionEntry { host_id: id, ..Default::default() });
                    s.new_host_after = None;
                } else {
                    s.new_host_after = Some((id, left - 1));
                }
            }
        }
        fn desktop_sessions(&self) -> DesktopSessionsPayload {
            self.s().sessions.clone()
        }
        fn settings_snapshot(&self) -> Settings {
            self.s().settings.clone()
        }
        fn host_detail(&self, host_id: &str) -> Option<HostDetail> {
            self.s().hosts.iter().find(|d| d.host.id == host_id).cloned()
        }
        fn register_successor(&self, old_host_id: &str, new_host_id: &str) {
            self.s().successors.push((old_host_id.into(), new_host_id.into()));
        }
        fn external_session(&self, session_id: &str) -> Option<SessionInfo> {
            self.s().external.iter().find(|e| !session_id.is_empty() && e.session_id == session_id).cloned()
        }
        fn is_restorable(&self, _session: &SessionInfo) -> bool {
            self.s().restorable
        }
        fn mark_read(&self, session_id: &str) {
            self.s().read.push(session_id.into());
        }
        fn touch_viewed(&self, host_id: &str) {
            self.s().viewed.push(host_id.into());
        }
        fn mark_all_read(&self) -> i32 {
            3
        }
        fn update_groups(&self, groups: Vec<SessionGroup>) -> Result<Vec<SessionGroup>, String> {
            let mut names = HashSet::new();
            if groups.iter().any(|g| !names.insert(g.name.to_lowercase())) {
                return Err("Group names must be unique.".into());
            }
            self.s().settings.session_groups = groups.clone();
            Ok(groups)
        }
        fn update_layout(&self, layout: DeckLayout) {
            let mut s = self.s();
            s.layouts += 1;
            s.settings.deck = layout;
        }
        fn patch_settings(&self, patch: &Value) -> Result<(Settings, bool), String> {
            let mut s = self.s();
            let (updated, gateway) = crate::settings_io::apply_patch(&s.settings, patch)?;
            s.settings = updated.clone();
            Ok((updated, gateway))
        }
        fn remember_folder(&self, cwd: &str) {
            self.s().remembered.push(cwd.into());
        }
        fn folders(&self, settings: &Settings) -> Vec<String> {
            settings.recent_folders.clone()
        }
        fn usage_latest(&self) -> UsageSnapshot {
            UsageSnapshot::default()
        }
        fn prs_current(&self) -> Board {
            Board::default()
        }
        fn prs_notify_sessions_changed(&self) {}
        fn prs_request_refresh(&self) {
            self.s().refreshes_asked += 1;
        }
        fn prs_toggle_section(&self, _name: &str) -> Board {
            Board::default()
        }
        fn prs_toggle_series(&self, _key: &str) -> Board {
            Board::default()
        }
        fn prs_set_visibility(&self, visible: bool, has_pr_pane: bool) {
            self.s().visibility.push((visible, has_pr_pane));
        }
        fn upkeep_set_desktop_focus(&self, active_host_id: Option<&str>, focused: bool) {
            self.s().focus.push((active_host_id.map(str::to_string), focused));
        }
        fn devices(&self) -> Vec<PairedDevice> {
            self.s().devices.clone()
        }
        fn issue_pairing_code(&self, _now: DateTime<Utc>) -> String {
            let mut s = self.s();
            s.code = "ABCD2345".into();
            s.code.clone()
        }
        fn code_expires_utc(&self) -> Option<DateTime<Utc>> {
            DateTime::from_timestamp(1_900_000_000, 0)
        }
        fn list_profiles(&self) -> ProfilesResult {
            ProfilesResult::default()
        }
        fn start_session(&self, request: &DesktopStartRequest, _settings: &Settings, remember: &dyn Fn(&str)) -> Result<Option<HostLaunchResult>, String> {
            match request.provider.as_str() {
                "Claude" => {
                    remember(&request.cwd);
                    Ok(Some(HostLaunchResult { host_id: "newhost".into(), provider: "Claude".into(), ..Default::default() }))
                }
                "Broken" => Err("no claude.exe".into()),
                _ => Ok(None),
            }
        }
        fn restart_session<'a>(&'a self, host: &'a HostRecord, _info: &'a SessionInfo, _settings: Settings) -> BoxFuture<'a, Result<HostRestartResult, String>> {
            Box::pin(async move {
                if !self.s().restarting.insert(host.id.clone()) {
                    return Err("That session is already restarting.".into());
                }
                Ok(HostRestartResult { old_host_id: host.id.clone(), new_host_id: format!("{}next", host.id), ..Default::default() })
            })
        }
        fn hibernate_session<'a>(&'a self, host: &'a HostRecord, _info: &'a SessionInfo) -> BoxFuture<'a, Result<(), String>> {
            Box::pin(async move {
                self.s().hibernated.push(host.id.clone());
                Ok(())
            })
        }
        fn wake_session<'a>(
            &'a self,
            host: &'a HostRecord,
            _info: &'a SessionInfo,
            _settings: Settings,
            prompt: String,
        ) -> BoxFuture<'a, Result<HostRestartResult, String>> {
            Box::pin(async move {
                self.s().woken.push((host.id.clone(), prompt));
                Ok(HostRestartResult {
                    old_host_id: host.id.clone(),
                    new_host_id: format!("{}awake", host.id),
                    port: 41234,
                    token: "live-tok".into(),
                    kind: host.kind.clone(),
                    provider: host.provider.clone(),
                })
            })
        }
        fn read_hibernated_transcript(&self, host: &HostRecord) -> HibernatedTranscript {
            let lines = self.s().transcripts.get(&host.id).cloned().unwrap_or_default();
            HibernatedTranscript { session: host.session_id.clone(), title: host.title.clone(), lines }
        }
        fn rename_hibernated_session(&self, host: &HostRecord, name: &str) -> Result<String, String> {
            self.s().renamed.push((host.id.clone(), name.to_string()));
            Ok(name.trim().to_string())
        }
        fn is_restarting(&self, host_id: &str) -> bool {
            self.s().restarting.contains(host_id)
        }
        fn end_session(&self, host: &HostRecord, _live_session_id: &str) {
            let mut s = self.s();
            s.ended.push(host.id.clone());
            s.alive = false;
        }
        fn host_alive(&self, _host: &HostRecord) -> bool {
            self.s().alive
        }
        fn forget_exited_host(&self, host: &HostRecord, _live_session_id: &str) {
            self.s().forgotten.push(host.id.clone());
        }
        fn adopt_external(&self, request: &AdoptRequest, _settings: &Settings) -> Result<HostLaunchResult, String> {
            self.s().adopted.push(request.clone());
            Ok(HostLaunchResult { host_id: "adopted".into(), ..Default::default() })
        }
        fn spawn_mcp_auth(&self, host: &HostRecord, server: &str) -> Result<HostLaunchResult, String> {
            self.s().mcp_auth.push((host.id.clone(), server.into()));
            Ok(HostLaunchResult { host_id: "auth".into(), provider: "Shell".into(), ..Default::default() })
        }
        fn focus_external(&self, session: &SessionInfo) -> bool {
            self.s().focused.push(session.session_id.clone());
            true
        }
        fn open_link(&self, uri: &str) -> OpenLinkResult {
            OpenLinkResult { action: "open".into(), target: uri.into(), opened: true }
        }
        fn allow_firewall(&self, port: i32) -> FirewallResult {
            self.s().firewall_ports.push(port);
            FirewallResult { ok: true, error: String::new() }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr};
    use std::time::Duration;

    use futures_util::SinkExt;
    use reqwest::StatusCode;
    use sd_protocol::{DesktopEvent, DesktopSnapshot, IncomingDesktopEvent, parse_desktop_event};
    use tokio_tungstenite::tungstenite::Message;

    use super::fake_backend::*;
    use super::*;
    use crate::gateway_server::test_support::*;
    use crate::gateway_server::{GatewayConfig, GatewayServer};

    const ADMIN: &str = "ADMINSECRET";

    fn instant_delay() -> Delay {
        Arc::new(|_| Box::pin(tokio::task::yield_now()))
    }

    fn context(backend: &Arc<FakeBackend>) -> Arc<DesktopDaemonContext> {
        DesktopDaemonContext::new(backend.clone(), DesktopContextOptions { delay: instant_delay(), ..Default::default() })
    }

    fn detail(id: &str, provider: &str, exited: bool) -> HostDetail {
        HostDetail {
            host: HostRecord {
                id: id.into(),
                provider: provider.into(),
                protocol: 4,
                exit_code: exited.then_some(0),
                exited_at: exited.then(Utc::now),
                ..Default::default()
            },
            info: SessionInfo { session_id: format!("{id}-session"), ..Default::default() },
            live_session_id: format!("{id}-session"),
        }
    }

    async fn call(ctx: &DesktopDaemonContext, method: &str, path: &str, body: &str) -> DesktopResponse {
        ctx.handle(method, path, body.as_bytes().to_vec()).await
    }

    fn body(r: &DesktopResponse) -> Value {
        serde_json::from_str(r.json.as_deref().unwrap_or("null")).unwrap()
    }

    fn known(frame: &str) -> DesktopEvent {
        match parse_desktop_event(frame).unwrap() {
            IncomingDesktopEvent::Known(e) => e,
            other => panic!("unknown frame {other:?}"),
        }
    }

    #[test]
    fn every_frame_is_one_the_client_knows() {
        let device = PairedDevice {
            id: "d1".into(),
            name: "Phone".into(),
            token_hash: "SECRET".into(),
            paired_at_utc: DateTime::from_timestamp(1_800_000_000, 500_000_000).unwrap(),
            last_seen_utc: DateTime::from_timestamp(1_800_000_100, 0).unwrap(),
        };
        let sessions = DesktopSessionsPayload { sessions: vec![DesktopSessionEntry { host_id: "h1".into(), ..Default::default() }], external: vec![], external_count: 2 };
        let board = Board { fetched_at: Some("2026-12-18T09:00:00Z".into()), error: "offline".into(), ..Default::default() };
        let machine = MachineLoad { cpu_percent: 5, sampled_at_utc: "2026-12-18T09:00:00Z".into(), ..Default::default() };

        assert!(matches!(known(&DesktopFrames::sessions(&sessions)), DesktopEvent::Sessions(p) if p.external_count == 2 && p.sessions[0].host_id == "h1"));
        assert!(matches!(known(&DesktopFrames::usage(&UsageSnapshot::default())), DesktopEvent::Usage { .. }));
        assert!(matches!(known(&DesktopFrames::board(&board)), DesktopEvent::Prs { board } if board.error == "offline"));
        let fetched = DesktopFrames::prs(&PrBoardUpdate { board: board.clone(), full_change: false, signature: String::new() });
        assert_eq!(fetched, r#"{"type":"prsFetched","fetchedAt":"2026-12-18T09:00:00Z","error":"offline"}"#);
        assert!(matches!(known(&fetched), DesktopEvent::PrsFetched { .. }));
        assert!(matches!(known(&DesktopFrames::prs(&PrBoardUpdate { board, full_change: true, signature: String::new() })), DesktopEvent::Prs { .. }));
        assert!(matches!(known(&DesktopFrames::machine(Some(&machine))), DesktopEvent::Machine { machine: Some(m) } if m.cpu_percent == 5));
        assert_eq!(DesktopFrames::machine(None), r#"{"type":"machine","machine":null}"#);
        assert_eq!(DesktopFrames::relay(None), r#"{"type":"relay","relay":null}"#);
        assert!(matches!(known(&DesktopFrames::settings(&Settings::default())), DesktopEvent::Settings { .. }));
        let devices = DesktopFrames::devices(std::slice::from_ref(&device));
        assert!(!devices.contains("SECRET") && !devices.contains("tokenHash"));
        assert_eq!(devices, r#"{"type":"devices","devices":[{"id":"d1","name":"Phone","pairedAtUtc":"2027-01-15T08:00:00.5Z","lastSeenUtc":"2027-01-15T08:01:40Z"}]}"#);
        let replaced = DesktopFrames::host_replaced("old", "new", None);
        assert_eq!(replaced, r#"{"type":"hostReplaced","oldHostId":"old","newHostId":"new","host":null}"#);
        assert!(matches!(known(&replaced), DesktopEvent::HostReplaced { host: None, .. }));
    }

    #[tokio::test]
    async fn the_snapshot_is_the_document_the_client_reads() {
        let backend = Arc::new(FakeBackend::default());
        backend.s().settings.recent_folders = vec!["C:/a".into()];
        backend.s().sessions.external_count = 4;
        let ctx = context(&backend);
        let r = call(&ctx, "GET", "/desktop/snapshot", "").await;
        assert_eq!(r.status, 200);
        let snapshot: DesktopSnapshot = serde_json::from_str(r.json.as_deref().unwrap()).unwrap();
        assert_eq!(snapshot.folders, ["C:/a"]);
        assert_eq!(snapshot.external_count, 4);
        let keys: Vec<String> = body(&r).as_object().unwrap().keys().cloned().collect();
        assert_eq!(
            keys,
            ["sessions", "external", "externalCount", "groups", "deck", "settings", "usage", "prs", "machine", "relay", "profiles", "folders", "devices"]
        );
        assert_eq!(backend.s().takes, 0, "a GET claims nothing");
    }

    #[tokio::test]
    async fn unknown_routes_are_404_and_known_ones_with_the_wrong_method_405() {
        let backend = Arc::new(FakeBackend::default());
        let ctx = context(&backend);
        assert_eq!(call(&ctx, "GET", "/desktop/nope", "").await.status, 404);
        assert_eq!(call(&ctx, "DELETE", "/desktop/snapshot", "").await.status, 405);
        assert_eq!(call(&ctx, "POST", "/desktop/devices", "").await.status, 405);
        assert_eq!(call(&ctx, "GET", "/desktop/sessions/abc/restart", "").await.status, 405);
        assert_eq!(call(&ctx, "GET", "/desktop/sessions/adopt", "").await.status, 405);
        assert_eq!(call(&ctx, "POST", "/desktop/sessions/abc/restart", "").await.status, 404);
        assert_eq!(call(&ctx, "DELETE", "/desktop/sessions/a-b", "").await.status, 404);
        assert_eq!(backend.s().takes, 1, "only a routed non-GET claims");
    }

    #[tokio::test]
    async fn bodies_that_are_not_the_object_a_route_takes_are_400() {
        let backend = Arc::new(FakeBackend::default());
        let ctx = context(&backend);
        assert_eq!(call(&ctx, "POST", "/desktop/read", "").await.status, 400);
        assert_eq!(call(&ctx, "POST", "/desktop/read", r#"{"sessionId":""}"#).await.status, 400);
        assert_eq!(call(&ctx, "POST", "/desktop/read", &json!({ "sessionId": "x".repeat(129) }).to_string()).await.status, 400);
        assert_eq!(call(&ctx, "POST", "/desktop/read", r#"{"SESSIONID":"s1"}"#).await.status, 204);
        assert_eq!(backend.s().read, ["s1"]);
        for (path, body) in [
            ("/desktop/prs/toggle-series", "{}"),
            ("/desktop/prs/toggle-section", "[]"),
            ("/desktop/open-link", "{}"),
            ("/desktop/open-link", r#"{"uri":5}"#),
            ("/desktop/visibility", ""),
            ("/desktop/sessions/adopt", "nope"),
            ("/desktop/focus-external", ""),
            ("/desktop/firewall", "[1]"),
        ] {
            let r = call(&ctx, "POST", path, body).await;
            assert_eq!(r.status, 400, "{path} {body}");
            assert_eq!(body_of(&r), "The body is not the JSON object this route takes.");
        }
        assert_eq!(call(&ctx, "PUT", "/desktop/groups", r#"{"groups":{}}"#).await.status, 400);
        assert_eq!(call(&ctx, "PUT", "/desktop/groups", r#"{"groups":[null]}"#).await.status, 400);
        let dup = call(&ctx, "PUT", "/desktop/groups", r#"{"groups":[{"name":"A","members":[]},{"name":"a","members":[]}]}"#).await;
        assert_eq!((dup.status, body_of(&dup).as_str()), (400, "Group names must be unique."));
        let ok = call(&ctx, "PUT", "/desktop/groups", r#"{"groups":[{"name":"A","collapsed":true,"members":["s1"]}]}"#).await;
        assert_eq!(ok.status, 200);
        assert_eq!(body(&ok)["groups"][0]["members"][0], "s1");
        assert_eq!(call(&ctx, "PUT", "/desktop/layout", "[]").await.status, 400);
        assert_eq!(call(&ctx, "PUT", "/desktop/layout", r#"{"focused":2}"#).await.status, 204);
        assert_eq!(backend.s().settings.deck.focused, 2);
        assert_eq!(call(&ctx, "PATCH", "/desktop/settings", "").await.status, 400);
    }

    fn body_of(r: &DesktopResponse) -> String {
        body(r)["error"].as_str().unwrap_or_default().to_string()
    }

    #[tokio::test]
    async fn the_small_routes_answer_as_the_client_expects() {
        let backend = Arc::new(FakeBackend::default());
        let ctx = context(&backend);
        assert_eq!(call(&ctx, "POST", "/desktop/prs/refresh", "").await.status, 202);
        assert_eq!(backend.s().refreshes_asked, 1);
        assert_eq!(call(&ctx, "POST", "/desktop/visibility", r#"{"visible":true,"focused":true,"hasPrPane":false,"activeHostId":""}"#).await.status, 204);
        assert_eq!(call(&ctx, "POST", "/desktop/visibility", r#"{"visible":"yes","activeHostId":"h9"}"#).await.status, 204);
        assert_eq!(backend.s().visibility, [(true, false), (false, false)]);
        assert_eq!(backend.s().focus, [(None, true), (Some("h9".into()), false)]);
        let read_all = call(&ctx, "POST", "/desktop/read-all", "").await;
        assert_eq!(body(&read_all), json!({ "count": 3 }));
        let link = call(&ctx, "POST", "/desktop/open-link", r#"{"uri":"file:///C:/x.png"}"#).await;
        assert_eq!(body(&link), json!({ "action": "open", "target": "file:///C:/x.png", "opened": true }));
        let toggled = call(&ctx, "POST", "/desktop/prs/toggle-section", r#"{"name":"Mine"}"#).await;
        assert!(body(&toggled)["board"].is_object());
        assert_eq!(call(&ctx, "GET", "/desktop/profiles", "").await.status, 200);
        assert_eq!(body(&call(&ctx, "GET", "/desktop/devices", "").await), json!({ "devices": [] }));

        assert_eq!(call(&ctx, "POST", "/desktop/firewall", "").await.status, 200);
        assert_eq!(call(&ctx, "POST", "/desktop/firewall", r#"{"Port":7999}"#).await.status, 200);
        assert_eq!(call(&ctx, "POST", "/desktop/firewall", r#"{"port":"8000"}"#).await.status, 200);
        assert_eq!(backend.s().firewall_ports, [7420, 7999, 7420]);
    }

    #[tokio::test]
    async fn a_pair_code_carries_a_qr_payload_only_when_the_phone_listener_is_reachable() {
        let backend = Arc::new(FakeBackend::default());
        let off = context(&backend);
        let r = body(&call(&off, "POST", "/desktop/pair-code", "").await);
        assert_eq!(r["code"].as_str().unwrap().len(), 8);
        assert_eq!(r["expiresAtUtc"], "2030-03-17T17:46:40Z");
        assert_eq!((r["qrPayload"].clone(), r["lanBase"].clone()), (Value::Null, Value::Null));

        let on = DesktopDaemonContext::new(
            backend.clone(),
            DesktopContextOptions { mobile_port: Arc::new(|| 7420), lan_address: Arc::new(|| "192.0.2.4".into()), ..Default::default() },
        );
        let r = body(&call(&on, "POST", "/desktop/pair-code", "").await);
        assert_eq!(r["qrPayload"], "sessiondeck://pair?host=192.0.2.4&port=7420&code=ABCD2345");
        assert_eq!(r["lanBase"], "http://192.0.2.4:7420");

        let loopback = DesktopDaemonContext::new(
            backend.clone(),
            DesktopContextOptions { mobile_port: Arc::new(|| 7420), lan_address: Arc::new(|| "127.0.0.1".into()), ..Default::default() },
        );
        assert_eq!(body(&call(&loopback, "POST", "/desktop/pair-code", "").await)["lanBase"], Value::Null);
    }

    #[tokio::test]
    async fn starting_a_session_remembers_its_folder_and_reports_what_the_service_refused() {
        let backend = Arc::new(FakeBackend::default());
        let ctx = context(&backend);
        let r = call(&ctx, "POST", "/desktop/sessions", r#"{"provider":"Claude","cwd":"C:/w","chat":true}"#).await;
        assert_eq!(r.status, 201);
        assert_eq!(body(&r)["hostId"], "newhost");
        assert_eq!(backend.s().remembered, ["C:/w"]);
        assert_eq!(body_of(&call(&ctx, "POST", "/desktop/sessions", r#"{"provider":" "}"#).await), "provider is required");
        assert_eq!(body_of(&call(&ctx, "POST", "/desktop/sessions", "").await), "provider is required");
        assert_eq!(body_of(&call(&ctx, "POST", "/desktop/sessions", r#"{"provider":"Vim"}"#).await), "unknown provider or folder");
        let broken = call(&ctx, "POST", "/desktop/sessions", r#"{"provider":"Broken"}"#).await;
        assert_eq!((broken.status, body_of(&broken).as_str()), (400, "no claude.exe"));
    }

    #[tokio::test]
    async fn a_restart_names_the_successor_and_tells_listeners_once_the_new_host_is_scanned() {
        let backend = Arc::new(FakeBackend::default());
        backend.s().hosts.push(detail("h1", "Claude", false));
        backend.s().new_host_after = Some(("h1next".into(), 3));
        let ctx = context(&backend);
        let heard = Arc::new(Mutex::new(Vec::new()));
        let h = heard.clone();
        ctx.on_host_replaced(Arc::new(move |old, new, host| h.lock().unwrap().push((old.to_string(), new.to_string(), host.map(|e| e.host_id.clone())))));

        let r = call(&ctx, "POST", "/desktop/sessions/h1/restart", "").await;
        assert_eq!(r.status, 200);
        assert_eq!(body(&r)["newHostId"], "h1next");
        assert_eq!(backend.s().successors, [("h1".to_string(), "h1next".to_string())]);
        assert_eq!(*heard.lock().unwrap(), [("h1".to_string(), "h1next".to_string(), Some("h1next".to_string()))]);
        assert_eq!(backend.s().rebuilds, 3);

        let again = call(&ctx, "POST", "/desktop/sessions/h1/restart", "").await;
        assert_eq!(again.status, 409);
        assert!(body_of(&again).contains("already restarting"));
        assert_eq!(call(&ctx, "POST", "/desktop/sessions/zz/restart", "").await.status, 404);
    }

    #[tokio::test]
    async fn a_restart_whose_host_never_appears_says_so_with_no_entry() {
        let backend = Arc::new(FakeBackend::default());
        backend.s().hosts.push(detail("h2", "Codex", false));
        let ctx = context(&backend);
        let heard = Arc::new(Mutex::new(Vec::new()));
        let h = heard.clone();
        ctx.on_host_replaced(Arc::new(move |_, _, host| h.lock().unwrap().push(host.is_some())));
        let decision = UpkeepDecision { host_id: "h2".into(), session_id: String::new(), reason: String::new(), ledger_kind: String::new(), ledger_target: String::new() };
        assert_eq!(ctx.auto_restart(&decision).await, Ok(true));
        assert_eq!(*heard.lock().unwrap(), [false]);
        assert_eq!(backend.s().rebuilds, 20);
        let missing = UpkeepDecision { host_id: "nope".into(), ..decision };
        assert_eq!(ctx.auto_restart(&missing).await, Ok(false));
    }

    #[tokio::test]
    async fn ending_and_removing_a_host() {
        let backend = Arc::new(FakeBackend::default());
        backend.s().hosts.push(detail("live", "Claude", false));
        backend.s().hosts.push(detail("done", "Claude", true));
        backend.s().alive = true;
        let ctx = context(&backend);
        assert_eq!(call(&ctx, "DELETE", "/desktop/sessions/live", "").await.status, 409);
        assert_eq!(call(&ctx, "POST", "/desktop/sessions/live/end", "").await.status, 204);
        assert_eq!(backend.s().ended, ["live"]);
        wait_until(|| backend.s().rebuilds >= 1).await;
        assert_eq!(call(&ctx, "DELETE", "/desktop/sessions/done", "").await.status, 204);
        assert_eq!(backend.s().forgotten, ["done"]);
        assert_eq!(call(&ctx, "POST", "/desktop/sessions/gone/end", "").await.status, 404);
        assert_eq!(call(&ctx, "DELETE", "/desktop/sessions/gone", "").await.status, 404);
    }

    #[tokio::test]
    async fn adopt_and_focus_act_only_on_sessions_the_scan_saw_outside_the_deck() {
        let backend = Arc::new(FakeBackend::default());
        backend.s().external.push(SessionInfo { session_id: "ext1".into(), pid: 42, cwd: "C:/e".into(), name: "named".into(), provider: SessionProvider::Codex, ..Default::default() });
        let ctx = context(&backend);
        assert_eq!(call(&ctx, "POST", "/desktop/sessions/adopt", r#"{"sessionId":"nope","pid":1}"#).await.status, 404);
        let refused = call(&ctx, "POST", "/desktop/sessions/adopt", r#"{"sessionId":"ext1"}"#).await;
        assert_eq!(refused.status, 409);
        backend.s().restorable = true;
        let adopted = call(&ctx, "POST", "/desktop/sessions/adopt", r#"{"sessionId":"ext1","pid":999,"chat":true}"#).await;
        assert_eq!(adopted.status, 201);
        let request = backend.s().adopted[0].clone();
        assert_eq!((request.pid, request.provider.as_str(), request.cwd.as_str(), request.name.as_str(), request.chat), (42, "Codex", "C:/e", "named", true));

        assert_eq!(call(&ctx, "POST", "/desktop/focus-external", r#"{"sessionId":"other"}"#).await.status, 404);
        let focused = call(&ctx, "POST", "/desktop/focus-external", r#"{"sessionId":"ext1"}"#).await;
        assert_eq!(body(&focused), json!({ "focused": true }));
        assert_eq!(backend.s().focused, ["ext1"]);
    }

    #[tokio::test]
    async fn mcp_auth_is_for_agy_hosts_only() {
        let backend = Arc::new(FakeBackend::default());
        backend.s().hosts.push(detail("agy", "agy", false));
        backend.s().hosts.push(detail("cl", "Claude", false));
        let ctx = context(&backend);
        assert_eq!(call(&ctx, "POST", "/desktop/sessions/mcp-auth", r#"{"hostId":"cl","server":"s"}"#).await.status, 404);
        assert_eq!(call(&ctx, "POST", "/desktop/sessions/mcp-auth", r#"{"hostId":"none"}"#).await.status, 404);
        let r = call(&ctx, "POST", "/desktop/sessions/mcp-auth", r#"{"hostId":"agy","server":"suno"}"#).await;
        assert_eq!(r.status, 201);
        assert_eq!(backend.s().mcp_auth, [("agy".to_string(), "suno".to_string())]);
    }

    #[tokio::test]
    async fn patching_the_gateway_settings_applies_them_and_other_settings_do_not() {
        let backend = Arc::new(FakeBackend::default());
        let applied = Arc::new(Mutex::new(Vec::new()));
        let a = applied.clone();
        let ctx = DesktopDaemonContext::new(
            backend.clone(),
            DesktopContextOptions {
                apply_gateway: Some(Arc::new(move |s: Settings| {
                    a.lock().unwrap().push(s.gateway.enabled);
                    Box::pin(async {})
                })),
                ..Default::default()
            },
        );
        let r = call(&ctx, "PATCH", "/desktop/settings", r#"{"theme":"Light"}"#).await;
        assert_eq!(r.status, 200);
        assert_eq!(body(&r)["theme"], "Light");
        assert!(applied.lock().unwrap().is_empty());
        let r = call(&ctx, "PATCH", "/desktop/settings", r#"{"gateway":{"enabled":false}}"#).await;
        assert_eq!(r.status, 200);
        assert_eq!(*applied.lock().unwrap(), [false]);
    }

    #[tokio::test]
    async fn upkeep_sees_only_known_providers_and_states_and_restarts_only_idle_resumable_hosts() {
        let backend = Arc::new(FakeBackend::default());
        let entry = |id: &str, provider: &str, state: &str| DesktopSessionEntry {
            host_id: id.into(),
            session_id: format!("{id}s"),
            provider: provider.into(),
            state: state.into(),
            can_restart: true,
            kind: "chat".into(),
            state_updated_at_ms: 1_800_000_000_000,
            ..Default::default()
        };
        backend.s().sessions.sessions = vec![
            entry("a", "claude", "Completed"),
            entry("b", "Claude", "completed"),
            entry("c", "Vim", "Completed"),
            DesktopSessionEntry { subagents: 1, ..entry("d", "Codex", "Completed") },
            DesktopSessionEntry { state_updated_at_ms: 0, kind: String::new(), ..entry("e", "Agy", "Working") },
            entry("f", "OpenCode", "Completed"),
        ];
        let ctx = context(&backend);
        let list = ctx.upkeep_candidates(&|p, id, _, chat| chat && (p != SessionProvider::OpenCode) && id.ends_with('s'));
        let summary: Vec<(String, bool)> = list.iter().map(|c| (c.host_id.clone(), c.can_restart)).collect();
        assert_eq!(summary, [("a".into(), true), ("d".into(), false), ("e".into(), false), ("f".into(), false)]);
        assert_eq!(list[0].state_since, DateTime::from_timestamp_millis(1_800_000_000_000).unwrap());
        assert!(list[0].is_chat);
        assert_eq!(list[2].state_since.format("%Y-%m-%d").to_string(), "0001-01-01");
        assert!(!list[2].is_chat);
    }

    struct DesktopRig {
        server: Arc<GatewayServer>,
        backend: Arc<FakeBackend>,
        http: reqwest::Client,
    }

    impl DesktopRig {
        async fn new(mobile: bool) -> Self {
            let backend = Arc::new(FakeBackend::default());
            let devices = Arc::new(FakeDevices::default());
            let mut config = GatewayConfig::new(devices, Arc::new(Vec::new), Arc::new(|_| None), ADMIN);
            config.bind = IpAddr::V4(Ipv4Addr::LOCALHOST);
            config.port = if mobile { 0 } else { -1 };
            config.desktop_port = 0;
            let server = GatewayServer::new(config);
            server.start().await.unwrap();
            let ctx = context(&backend);
            ctx.attach(&server);
            Self { server, backend, http: reqwest::Client::builder().timeout(Duration::from_secs(10)).build().unwrap() }
        }

        fn url(&self, path: &str) -> String {
            format!("http://127.0.0.1:{}{path}", self.server.desktop_port())
        }

        fn events(&self, query: &str) -> String {
            format!("ws://127.0.0.1:{}/desktop/events{query}", self.server.desktop_port())
        }

        async fn status(&self, b: reqwest::RequestBuilder) -> StatusCode {
            b.send().await.unwrap().status()
        }
    }

    #[tokio::test]
    async fn the_desktop_listener_takes_loopback_admins_only() {
        let rig = DesktopRig::new(false).await;
        assert_eq!(rig.status(rig.http.get(rig.url("/health"))).await, StatusCode::NO_CONTENT);
        assert_eq!(rig.status(rig.http.get(rig.url("/desktop/snapshot"))).await, StatusCode::UNAUTHORIZED);
        assert_eq!(rig.status(rig.http.get(rig.url(&format!("/desktop/snapshot?adminToken={ADMIN}")))).await, StatusCode::UNAUTHORIZED);
        let admin = |b: reqwest::RequestBuilder| b.header("X-Admin-Token", ADMIN);
        assert_eq!(rig.status(admin(rig.http.get(rig.url("/desktop/snapshot"))).header("X-Forwarded-For", "203.0.113.1")).await, StatusCode::FORBIDDEN);
        let snapshot = admin(rig.http.get(rig.url("/desktop/snapshot"))).send().await.unwrap();
        assert_eq!(snapshot.status(), StatusCode::OK);
        assert_eq!(snapshot.headers()["content-type"].to_str().unwrap(), "application/json");
        let _: DesktopSnapshot = snapshot.json().await.unwrap();
        assert_eq!(rig.status(admin(rig.http.get(rig.url("/desktop/nope")))).await, StatusCode::NOT_FOUND);
        assert_eq!(rig.status(admin(rig.http.delete(rig.url("/desktop/snapshot")))).await, StatusCode::METHOD_NOT_ALLOWED);
        assert_eq!(rig.status(admin(rig.http.post(rig.url("/desktop/read")).body(r#"{"sessionId":"s1"}"#))).await, StatusCode::NO_CONTENT);
        assert_eq!(rig.backend.s().read, ["s1"]);
        assert_eq!(rig.status(admin(rig.http.post(rig.url("/admin/pair-code")))).await, StatusCode::OK);
        assert_eq!(rig.status(rig.http.post(rig.url("/admin/pair-code"))).await, StatusCode::UNAUTHORIZED);

        assert!(ws_connect(&rig.events("?adminToken=wrong"), &[]).await.is_err());
        assert!(ws_connect(&rig.events(&format!("?adminToken={ADMIN}")), &[("Origin", "http://127.0.0.1")]).await.is_err());
        assert!(ws_connect(&format!("ws://127.0.0.1:{}/desktop/other?adminToken={ADMIN}", rig.server.desktop_port()), &[]).await.is_err());
    }

    #[tokio::test]
    async fn the_phone_listener_never_reaches_a_desktop_route() {
        let rig = DesktopRig::new(true).await;
        let phone = |p: &str| format!("http://127.0.0.1:{}{p}", rig.server.port());
        for path in ["/desktop/snapshot", "/DESKTOP/snapshot", "/desktop", "/Desktop/events"] {
            assert_eq!(rig.status(rig.http.get(phone(path)).header("X-Admin-Token", ADMIN)).await, StatusCode::NOT_FOUND, "{path}");
        }
        assert!(ws_connect(&format!("ws://127.0.0.1:{}/desktop/events?adminToken={ADMIN}", rig.server.port()), &[]).await.is_err());
    }

    #[tokio::test]
    async fn desktop_events_start_with_the_whole_state_follow_changes_and_claim_while_open() {
        let rig = DesktopRig::new(false).await;
        let mut first = ws_connect(&rig.events(&format!("?adminToken={ADMIN}")), &[]).await.unwrap();
        let mut kinds = Vec::new();
        for _ in 0..6 {
            let frame: Value = serde_json::from_str(&next_text(&mut first).await).unwrap();
            kinds.push(frame["type"].as_str().unwrap().to_string());
        }
        assert_eq!(kinds, ["sessions", "usage", "prs", "machine", "relay", "settings"]);
        wait_until(|| rig.server.desktop_claimants() == 1).await;
        {
            let s = rig.backend.s();
            assert_eq!((s.takes, s.refreshes), (1, 1));
        }

        let mut second = ws_connect(&rig.events(&format!("?adminToken={ADMIN}")), &[]).await.unwrap();
        for _ in 0..6 {
            next_text(&mut second).await;
        }
        wait_until(|| rig.server.desktop_claimants() == 2).await;
        assert_eq!(rig.backend.s().refreshes, 1, "only the first socket takes the files over");

        rig.backend.s().sessions.external_count = 9;
        rig.backend.raise_sessions_changed();
        for ws in [&mut first, &mut second] {
            assert!(matches!(known(&next_text(ws).await), DesktopEvent::Sessions(p) if p.external_count == 9));
        }
        rig.backend.raise_usage_changed(&UsageSnapshot { email: "a@b".into(), ..Default::default() });
        assert!(matches!(known(&next_text(&mut first).await), DesktopEvent::Usage { usage } if usage.email == "a@b"));
        rig.backend.raise_settings_changed();
        assert!(matches!(known(&next_text(&mut first).await), DesktopEvent::Settings { .. }));
        rig.backend.raise_prs_changed(&PrBoardUpdate { board: Board::default(), full_change: false, signature: String::new() });
        assert!(matches!(known(&next_text(&mut first).await), DesktopEvent::PrsFetched { .. }));
        rig.server.relay_changed(None);
        assert!(matches!(known(&next_text(&mut first).await), DesktopEvent::Relay { relay: None }));

        first.close(None).await.unwrap();
        wait_until(|| rig.server.desktop_claimants() == 1).await;
        assert_eq!(rig.backend.s().releases, 0);
        second.close(None).await.unwrap();
        wait_until(|| rig.server.desktop_claimants() == 0).await;
        assert_eq!(rig.backend.s().releases, 1);
        assert!(!rig.backend.s().owned);
    }

    #[tokio::test]
    async fn pairing_and_revoking_a_phone_tell_the_desktop_without_the_token_hash() {
        let rig = DesktopRig::new(true).await;
        let mut events = ws_connect(&rig.events(&format!("?adminToken={ADMIN}")), &[]).await.unwrap();
        for _ in 0..6 {
            next_text(&mut events).await;
        }
        let code = rig.http.post(format!("http://127.0.0.1:{}/admin/pair-code", rig.server.port())).header("X-Admin-Token", ADMIN).send().await.unwrap();
        let code: Value = code.json().await.unwrap();
        let paired = rig
            .http
            .post(format!("http://127.0.0.1:{}/pair", rig.server.port()))
            .body(json!({ "code": code["code"], "deviceName": "Phone" }).to_string())
            .send()
            .await
            .unwrap();
        assert_eq!(paired.status(), StatusCode::OK);
        let device_id = paired.json::<Value>().await.unwrap()["deviceId"].as_str().unwrap().to_string();
        rig.backend.s().devices = vec![PairedDevice { id: device_id.clone(), name: "Phone".into(), token_hash: "H".into(), paired_at_utc: Utc::now(), last_seen_utc: Utc::now() }];
        let frame = next_text(&mut events).await;
        assert!(frame.contains("\"type\":\"devices\"") && !frame.contains("tokenHash"), "{frame}");
        rig.backend.s().devices.clear();
        assert!(rig.server.revoke(&device_id));
        assert!(matches!(known(&next_text(&mut events).await), DesktopEvent::Devices { devices } if devices.is_empty()));
        events.close(None).await.unwrap();
    }

    #[tokio::test]
    async fn moving_the_phone_listener_keeps_the_desktop_socket() {
        let rig = DesktopRig::new(false).await;
        assert_eq!(rig.server.port(), 0);
        let mut events = ws_connect(&rig.events(&format!("?adminToken={ADMIN}")), &[]).await.unwrap();
        for _ in 0..6 {
            next_text(&mut events).await;
        }
        rig.server.set_mobile_listener(true, 0, "").await.unwrap();
        let port = rig.server.port();
        assert_ne!(port, 0);
        assert_eq!(rig.status(rig.http.get(format!("http://127.0.0.1:{port}/health"))).await, StatusCode::NO_CONTENT);
        rig.server.set_mobile_listener(false, 0, "").await.unwrap();
        assert_eq!(rig.server.port(), 0);
        assert!(rig.http.get(format!("http://127.0.0.1:{port}/health")).send().await.is_err());

        rig.backend.raise_settings_changed();
        assert!(matches!(known(&next_text(&mut events).await), DesktopEvent::Settings { .. }));
        assert_eq!(rig.server.desktop_claimants(), 1);
        events.send(Message::Close(None)).await.unwrap();
    }

    #[tokio::test]
    async fn shutting_down_closes_desktop_sockets_as_going_away() {
        let rig = DesktopRig::new(false).await;
        let mut events = ws_connect(&rig.events(&format!("?adminToken={ADMIN}")), &[]).await.unwrap();
        for _ in 0..6 {
            next_text(&mut events).await;
        }
        rig.server.shutdown().await;
        assert_eq!(next_text(&mut events).await, "<close 1001>");
        wait_until(|| rig.server.desktop_claimants() == 0).await;
        assert_eq!(rig.backend.s().releases, 1);
    }

    #[tokio::test]
    async fn hibernate_wake_transcript_and_hibernate_idle_routes_work_end_to_end() {
        let backend = Arc::new(FakeBackend::default());
        let mut live = detail("h1", "Agy", false);
        live.host.kind = "chat".into();
        live.host.session_id = "s1".into();
        let mut asleep = detail("h2", "Agy", false);
        asleep.host.kind = "chat".into();
        asleep.host.session_id = "s2".into();
        asleep.host.title = "Parked".into();
        asleep.host.hibernated = true;
        let mut active = detail("h3", "Agy", false);
        active.host.kind = "chat".into();
        active.host.session_id = "s3".into();
        {
            let mut s = backend.s();
            s.hosts = vec![live, asleep, active];
            s.transcripts.insert("h2".into(), vec!["{\"type\":\"user\"}".into()]);
            s.sessions.sessions = vec![
                DesktopSessionEntry { host_id: "h1".into(), session_id: "s1".into(), provider: "Agy".into(), kind: "chat".into(), state: "Completed".into(), state_updated_at_ms: 1, can_restart: true, ..Default::default() },
                DesktopSessionEntry { host_id: "h3".into(), session_id: "s3".into(), provider: "Agy".into(), kind: "chat".into(), state: "Completed".into(), state_updated_at_ms: 1, can_restart: true, ..Default::default() },
            ];
            s.new_host_after = Some(("h2awake".into(), 1));
        }

        let replaced: Arc<Mutex<Vec<(String, String)>>> = Arc::default();
        let seen = replaced.clone();
        let ctx = context(&backend);
        ctx.on_host_replaced(Arc::new(move |old, new, _| seen.lock().unwrap().push((old.into(), new.into()))));

        // Visibility touches read_at only when visible + focused, for activeHostId and split-column shownHostIds.
        assert_eq!(call(&ctx, "POST", "/desktop/visibility", r#"{"visible":true,"focused":false,"activeHostId":"h3","shownHostIds":["h3"]}"#).await.status, 204);
        assert!(backend.s().viewed.is_empty());
        assert_eq!(call(&ctx, "POST", "/desktop/visibility", r#"{"visible":true,"focused":true,"activeHostId":"h3","shownHostIds":["h3"]}"#).await.status, 204);
        assert_eq!(backend.s().viewed, vec!["h3"]);

        // Hibernate idle skips shown host h3 and hibernates h1.
        let bulk = call(&ctx, "POST", "/desktop/sessions/hibernate-idle", "").await;
        assert_eq!(bulk.status, 200);
        assert_eq!(body(&bulk)["count"], 1);
        assert_eq!(backend.s().hibernated, vec!["h1"]);

        // auto_hibernate TOCTOU check skips a host currently shown in a visible column.
        assert!(!ctx.auto_hibernate("h3").await.unwrap());

        // Direct hibernate route.
        assert_eq!(call(&ctx, "POST", "/desktop/sessions/h1/hibernate", "").await.status, 204);
        assert_eq!(backend.s().hibernated, vec!["h1", "h1"]);

        // Rename route updates a hibernated session in place without waking it.
        let renamed = call(&ctx, "POST", "/desktop/sessions/h2/rename", r#"{"name":"Renamed Nap"}"#).await;
        assert_eq!(renamed.status, 200);
        assert_eq!(body(&renamed)["name"], "Renamed Nap");
        assert_eq!(backend.s().renamed, vec![("h2".into(), "Renamed Nap".into())]);

        // Read-only transcript route for hibernated host.
        let tx = call(&ctx, "GET", "/desktop/sessions/h2/transcript", "").await;
        assert_eq!(tx.status, 200);
        assert_eq!(body(&tx)["title"], "Parked");
        assert_eq!(body(&tx)["lines"], json!(["{\"type\":\"user\"}"]));

        // Wake route queues prompt, registers successor, and emits hostReplaced.
        let wake = call(&ctx, "POST", "/desktop/sessions/h2/wake", r#"{"prompt":"pick up here"}"#).await;
        assert_eq!(wake.status, 200);
        assert_eq!(body(&wake)["oldHostId"], "h2");
        assert_eq!(body(&wake)["newHostId"], "h2awake");
        assert_eq!(backend.s().woken, vec![("h2".into(), "pick up here".into())]);
        assert_eq!(backend.s().successors, vec![("h2".into(), "h2awake".into())]);
        assert_eq!(*replaced.lock().unwrap(), vec![("h2".into(), "h2awake".into())]);
    }
}
