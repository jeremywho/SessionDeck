//! The daemon put together: the real implementations of the seams each Wave 3B slice left open
//! (`SessionCommands`, `DeviceRegistry`, `PhonePageSource`, `DesktopBackend`, the state and action
//! hooks), and [`Daemon::compose`], the one place the services are wired to each other and to the
//! gateway server. `gateway_process::run` composes the production daemon through it and the
//! integration tests compose theirs through it with fakes, so both run the same wiring.

use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr};
use std::path::Path;
use std::sync::{Arc, LazyLock, OnceLock, Weak};

use chrono::{DateTime, Utc};
use sd_host::HostRecord;
use sd_host::agy_disk::AgyDisk;
use sd_protocol::{
    AdoptRequest, Board, DeckLayout, DesktopSessionsPayload, DesktopStartRequest, FirewallResult, HibernatedTranscript, HostLaunchResult,
    HostRestartResult, OpenLinkResult, ProfilesResult, SessionGroup, Settings, UsageMeterDto, UsageSnapshot,
};
use serde_json::Value;

use crate::account_scanner;
use crate::claude_profiles;
use crate::codex_scanner;
use crate::codex_updater;
use crate::desktop_actions::{ActionHooks, DesktopActions, LaunchSpec, LinkKind, ProfileScript};
use crate::desktop_handlers::{Callback, DesktopBackend, DesktopContextOptions, DesktopDaemonContext, HostDetail, PrsCallback, UsageCallback};
use crate::desktop_state::{self, DesktopState, DesktopStateHooks, DesktopStateOptions, Pairing};
use crate::device_store::DeviceStore;
use crate::fresh_env;
use crate::gateway_server::{DeviceRegistry, GatewayConfig, GatewayServer, PageAnswer, PhonePageSource};
use crate::host_manager;
use crate::installed_versions;
use crate::native;
use crate::orphan_restore::SessionCommands;
use crate::outside_link;
use crate::phone_page::PhonePage;
use crate::pr_board_service::{PrBoardDeps, PrBoardService, PrSessionView, SettingsMutation};
use crate::session_pipeline;
use crate::session_row::RowEnv;
use crate::session_scanner;
use crate::session_starter;
use crate::settings_io;
use crate::types::{BoxFuture, PairedDevice, ScanResult, SessionInfo, SessionProvider, StartPlan, UpkeepDecision};
use crate::upkeep_service::{self, UpkeepDeps, UpkeepService};
use crate::usage_service::{UsageDeps, UsageService};
use crate::window_activator;

// ---------------- launch commands ----------------

/// The launch commands, built by `host_manager` and `claude_profiles`.
pub struct HostCommands;

impl SessionCommands for HostCommands {
    fn translated_chat_command(&self, provider: SessionProvider) -> Result<String, String> {
        host_manager::translated_chat_command(provider)
    }
    fn resume_codex_command(&self, session_id: &str, flags: &str) -> Result<String, String> {
        Ok(host_manager::resume_codex_command(session_id, flags))
    }
    fn resume_agy_command(&self, session_id: &str, flags: &str) -> Result<String, String> {
        Ok(host_manager::resume_agy_command(session_id, flags))
    }
    fn new_agy_command(&self, flags: &str) -> Result<String, String> {
        Ok(host_manager::new_agy_command(flags))
    }
    fn agy_default_flags(&self) -> String {
        host_manager::AGY_DEFAULT_FLAGS.to_string()
    }
    fn codex_chat_mode(&self, codex_flags: &str) -> String {
        host_manager::codex_chat_mode(codex_flags).to_string()
    }
    fn resume_claude_command(&self, session_id: &str, flags: &str, launcher: &str) -> Result<String, String> {
        Ok(host_manager::resume_claude_command(session_id, flags, launcher))
    }
    fn new_claude_command(&self, session_id: &str, name: Option<&str>, flags: &str, model: &str, effort: &str, launcher: &str) -> Result<String, String> {
        Ok(host_manager::new_claude_command(session_id, name, flags, model, effort, launcher))
    }
    fn resume_claude_chat_command(&self, session_id: &str, flags: &str, model: &str) -> Result<String, String> {
        host_manager::resume_claude_chat_command(session_id, flags, model)
    }
    fn new_claude_chat_command(&self, session_id: &str, name: Option<&str>, flags: &str, model: &str) -> Result<String, String> {
        host_manager::new_claude_chat_command(session_id, name, flags, model, "")
    }
    fn wrapper_command(&self, profile: &str, session_id: &str, resume: bool, chat: bool, name: Option<&str>) -> Result<String, String> {
        host_manager::wrapper_command(&claude_profiles::require(profile)?, session_id, resume, chat, name)
    }
    fn is_wrapper(&self, profile: &str) -> bool {
        claude_profiles::is_wrapper(profile)
    }
    fn command_for(&self, profile: &str, accounts_root: Option<&str>) -> String {
        match accounts_root {
            Some(root) => claude_profiles::command_for_in(profile, Path::new(root)),
            None => claude_profiles::command_for(profile),
        }
    }
    fn config_dir_for(&self, profile: &str) -> String {
        claude_profiles::config_dir_for(profile)
    }
    fn name_carried(&self, host: &HostRecord) -> Option<String> {
        host_manager::name_carried(host)
    }
}

// ---------------- devices and phone pages ----------------

impl DeviceRegistry for DeviceStore {
    fn devices(&self) -> Vec<PairedDevice> {
        DeviceStore::devices(self)
    }
    fn issue_pairing_code(&self, now: DateTime<Utc>) -> String {
        DeviceStore::issue_pairing_code(self, now)
    }
    fn code_expires_utc(&self) -> Option<DateTime<Utc>> {
        DeviceStore::code_expires_utc(self)
    }
    fn redeem(&self, code: &str, device_name: &str, now: DateTime<Utc>) -> Option<(String, PairedDevice)> {
        DeviceStore::redeem(self, code, device_name, now)
    }
    fn authenticate(&self, token: Option<&str>, now: DateTime<Utc>) -> Option<PairedDevice> {
        DeviceStore::authenticate(self, token, now)
    }
    fn revoke(&self, device_id: &str) -> bool {
        DeviceStore::revoke(self, device_id)
    }
}

static PAGE_FETCHER: LazyLock<reqwest::Client> = LazyLock::new(PhonePage::fetcher);

/// A page named in `phone-page.json`, read through the one client every page shares.
pub struct PageSource {
    page: PhonePage,
    http: reqwest::Client,
}

impl PageSource {
    pub fn new(page: PhonePage) -> Self {
        Self { page, http: PAGE_FETCHER.clone() }
    }
}

impl PhonePageSource for PageSource {
    fn id(&self) -> String {
        self.page.id.clone()
    }
    fn name(&self) -> String {
        self.page.name.clone()
    }
    fn icon(&self) -> String {
        self.page.icon.clone()
    }
    fn is_direct(&self) -> bool {
        self.page.is_direct
    }
    fn url(&self) -> String {
        self.page.page.to_string()
    }
    fn auth_path(&self) -> Option<String> {
        self.page.auth_path.clone()
    }
    fn auth_token(&self) -> Option<String> {
        self.page.auth_token.clone()
    }
    fn is_interactive(&self) -> bool {
        self.page.is_interactive()
    }
    fn read<'a>(&'a self, request_path: &'a str) -> BoxFuture<'a, PageAnswer> {
        Box::pin(async move {
            let answer = self.page.read(request_path, &self.http).await;
            PageAnswer { status: answer.status, content_type: answer.content_type, body: answer.body }
        })
    }
    fn post<'a>(&'a self, request_path: &'a str, headers: &'a [(String, String)], body: &'a [u8]) -> BoxFuture<'a, PageAnswer> {
        Box::pin(async move {
            let answer = self.page.post(request_path, headers, body, &self.http).await;
            PageAnswer { status: answer.status, content_type: answer.content_type, body: answer.body }
        })
    }
}

/// Every page the file names now: read when asked, so naming a page (or taking it away) needs no restart.
pub fn phone_pages(file: &Path) -> Vec<Arc<dyn PhonePageSource>> {
    PhonePage::load_all(file).into_iter().map(|p| Arc::new(PageSource::new(p)) as Arc<dyn PhonePageSource>).collect()
}

// ---------------- production hooks ----------------

/// What a row asks of the machine: installed CLI versions, resumability, and the routing variables.
pub fn production_row_env() -> RowEnv {
    RowEnv {
        installed_version: Arc::new(installed_versions::for_provider),
        is_behind: Arc::new(installed_versions::is_behind),
        can_resume: Arc::new(session_scanner::can_resume),
        routing_var: Arc::new(|provider: &str| fresh_env::routing_var_for(provider).to_string()),
        read_current: Arc::new(fresh_env::read_current),
        legacy_routing: Arc::new(|host: &HostRecord, name: &str| fresh_env::read_host_process_env_var(host.host_pid, host.host_start_ticks, name)),
    }
}

/// `SessionPipeline.Pair`, as the state service takes it.
pub fn pair_scan(scan: &ScanResult) -> Pairing {
    let mut claimed = HashSet::new();
    let pairs = session_pipeline::pair(scan, &mut claimed);
    Pairing { pairs, claimed }
}

/// The real scan and pairing, with phone-ended hosts killed and forgotten through `host_manager`.
pub fn production_state_hooks() -> DesktopStateHooks {
    let mut hooks = DesktopStateHooks::new(Arc::new(session_pipeline::scan), Arc::new(pair_scan));
    hooks.kill_host = Some(Arc::new(host_manager::kill));
    hooks.forget_host = Some(Arc::new(host_manager::forget));
    hooks.row_env = Some(Arc::new(production_row_env()));
    hooks
}

fn link_kind(kind: outside_link::Kind) -> LinkKind {
    match kind {
        outside_link::Kind::None => LinkKind::None,
        outside_link::Kind::Web => LinkKind::Web,
        outside_link::Kind::Open => LinkKind::Open,
        outside_link::Kind::Show => LinkKind::Show,
        outside_link::Kind::Folder => LinkKind::Folder,
    }
}

/// Every process, window and file the action service touches, as the deck window does it. `forget_session`
/// goes through the daemon's one registry, so a forget and the next scan's save never race two maps.
pub fn production_action_hooks(forget_session: Arc<dyn Fn(&str) + Send + Sync>) -> ActionHooks {
    ActionHooks {
        commands: Arc::new(HostCommands),
        plan_start: Arc::new(session_starter::plan),
        spawn: Arc::new(|plan: StartPlan| session_starter::start(&plan)),
        kill_host: Arc::new(host_manager::kill),
        forget_host: Arc::new(host_manager::forget),
        reload_host: Arc::new(host_manager::reload),
        host_alive: Arc::new(host_manager::is_alive),
        forget_session,
        ensure_codex_current: Arc::new(|| Box::pin(codex_updater::ensure_current_async())),
        can_resume: Arc::new(session_scanner::can_resume),
        has_transcript: Arc::new(session_scanner::has_transcript),
        wrapper_config_dirs: Arc::new(claude_profiles::wrapper_config_dirs),
        profile_of_config_dir: Arc::new(claude_profiles::profile_of_config_dir),
        config_dir_for: Arc::new(claude_profiles::config_dir_for),
        heretic_available: Arc::new(|| claude_profiles::wrapper(claude_profiles::HERETIC).is_some()),
        accounts_root: claude_profiles::default_root().to_string_lossy().into_owned(),
        discover_profiles: Arc::new(|root: &str| {
            claude_profiles::discover(Path::new(root)).into_iter().map(|p| ProfileScript { name: p.name, script_path: p.script_path }).collect()
        }),
        kill_process_tree: Arc::new(|pid: i32| {
            let pid = u32::try_from(pid).map_err(|_| format!("no process {pid}"))?;
            if native::kill_process_tree(pid) { Ok(()) } else { Err(format!("could not end process tree {pid}")) }
        }),
        decide_link: Arc::new(|uri: &str, file_exists: &dyn Fn(&str) -> bool, folder_exists: &dyn Fn(&str) -> bool| {
            let (kind, target) = outside_link::decide(Some(uri), file_exists, folder_exists);
            (link_kind(kind), target)
        }),
        launch: Arc::new(launch),
        activate: Arc::new(|s: &SessionInfo| Ok(window_activator::activate(s))),
        capture_chat_snapshot: Arc::new(|h: &HostRecord| {
            let rec = h.clone();
            Box::pin(async move { host_manager::capture_chat_snapshot(&rec).await })
        }),
        save_hibernated_chat: Arc::new(host_manager::save_hibernated_chat),
        remove_hibernated_chat: Arc::new(host_manager::remove_hibernated_chat),
        write_hibernated_host: Arc::new(host_manager::write_hibernated_record),
        read_hibernated_transcript: Arc::new(host_manager::read_hibernated_transcript),
        rename_hibernated_host: Arc::new(host_manager::rename_hibernated_host),
        ..ActionHooks::default()
    }
}

/// `Process.Start(psi)`: through the shell (with its verb, `runas` for an elevated command) or as a
/// windowless child, whose arguments are passed exactly as written.
pub fn launch(spec: &LaunchSpec) -> Result<(), String> {
    if spec.use_shell_execute {
        return outside_link::shell_execute(&spec.file_name, &spec.arguments, &spec.verb);
    }
    let mut command = std::process::Command::new(&spec.file_name);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        if !spec.arguments.is_empty() {
            command.raw_arg(&spec.arguments);
        }
        command.creation_flags(native::CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    command.args(spec.arguments.split_whitespace());
    command.spawn().map(drop).map_err(|e| format!("could not start {}: {e}", spec.file_name))
}

/// `CodexScanner.PlanMeters` as the footer shows them, tooltips and all.
pub fn codex_usage_meters() -> Vec<UsageMeterDto> {
    let now = Utc::now();
    codex_scanner::plan_meters()
        .into_iter()
        .map(|m| {
            account_scanner::UsageMeter {
                label: m.label,
                percent: m.percent,
                severity: m.severity,
                resets_at: m.resets_at,
                note: m.note,
                read_at: m.read_at,
            }
            .to_dto(now)
        })
        .collect()
}

pub type CanAutoResume = Arc<dyn Fn(SessionProvider, &str, &str, bool) -> bool + Send + Sync>;

/// `UpkeepService.CanAutoResume` against the disk: an AGY transcript, or a resumable Claude or Codex one.
pub fn can_auto_resume_on_disk(provider: SessionProvider, session_id: &str, transcript_path: &str, is_chat: bool) -> bool {
    upkeep_service::can_auto_resume(provider, session_id, transcript_path, is_chat, &AgyDisk::default_has_transcript, &session_scanner::can_resume)
}

// ---------------- the backend ----------------

pub type FoldersOf = Arc<dyn Fn(&Settings) -> Vec<String> + Send + Sync>;

/// The services behind the desktop routes, as `DesktopDaemonContext` holds them in the C# daemon.
pub struct DaemonBackend {
    pub state: Arc<DesktopState>,
    pub actions: Arc<DesktopActions>,
    pub usage: Arc<UsageService>,
    pub prs: Arc<PrBoardService>,
    pub upkeep: Option<Arc<UpkeepService>>,
    pub devices: Arc<DeviceStore>,
    pub folders: FoldersOf,
}

impl DesktopBackend for DaemonBackend {
    fn on_sessions_changed(&self, callback: Callback) {
        self.state.on_changed(callback);
    }
    fn on_settings_changed(&self, callback: Callback) {
        self.state.on_settings_changed(callback);
    }
    fn on_usage_changed(&self, callback: UsageCallback) {
        self.usage.on_changed(move |u| callback(u));
    }
    fn on_prs_changed(&self, callback: PrsCallback) {
        self.prs.on_changed(move |p| callback(p));
    }

    fn take_ownership(&self) -> bool {
        self.state.take_ownership()
    }
    fn release_ownership(&self) {
        self.state.release_ownership();
    }
    fn debounced_refresh(&self) {
        self.state.debounced_refresh();
    }
    fn rebuild(&self) {
        self.state.rebuild(true);
    }
    fn desktop_sessions(&self) -> DesktopSessionsPayload {
        (*self.state.desktop_sessions()).clone()
    }
    fn settings_snapshot(&self) -> Settings {
        self.state.settings_snapshot()
    }
    fn host_detail(&self, host_id: &str) -> Option<HostDetail> {
        self.state.host_detail(host_id).map(|(host, info, live_session_id)| HostDetail { host, info, live_session_id })
    }
    fn register_successor(&self, old_host_id: &str, new_host_id: &str) {
        self.state.register_successor(old_host_id, new_host_id);
    }
    fn external_session(&self, session_id: &str) -> Option<SessionInfo> {
        self.state.external_session(session_id)
    }
    fn is_restorable(&self, session: &SessionInfo) -> bool {
        desktop_state::is_restorable(session)
    }
    fn mark_read(&self, session_id: &str) {
        self.state.mark_read(session_id, None);
    }
    fn touch_viewed(&self, host_id: &str) {
        self.state.touch_viewed(host_id, None);
    }
    fn mark_all_read(&self) -> i32 {
        i32::try_from(self.state.mark_all_read(None)).unwrap_or(i32::MAX)
    }
    fn update_groups(&self, groups: Vec<SessionGroup>) -> Result<Vec<SessionGroup>, String> {
        self.state.update_groups(&groups)
    }
    fn update_layout(&self, layout: DeckLayout) {
        self.state.update_layout(&layout);
    }
    fn patch_settings(&self, patch: &Value) -> Result<(Settings, bool), String> {
        self.state.patch_settings(patch)
    }
    fn remember_folder(&self, cwd: &str) {
        self.state.mutate_settings(|s| settings_io::remember_folder(s, cwd));
    }
    fn folders(&self, settings: &Settings) -> Vec<String> {
        (self.folders)(settings)
    }

    fn usage_latest(&self) -> UsageSnapshot {
        self.usage.latest()
    }

    fn prs_current(&self) -> Board {
        self.prs.current()
    }
    fn prs_notify_sessions_changed(&self) {
        self.prs.notify_sessions_changed();
    }
    fn prs_request_refresh(&self) {
        let refresh = self.prs.request_refresh(true);
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            drop(handle.spawn(refresh));
        }
    }
    fn prs_toggle_section(&self, name: &str) -> Board {
        self.prs.toggle_section(name)
    }
    fn prs_toggle_series(&self, key: &str) -> Board {
        self.prs.toggle_series(key)
    }
    fn prs_set_visibility(&self, visible: bool, has_pr_pane: bool) {
        self.prs.set_visibility(visible, has_pr_pane);
    }

    fn upkeep_set_desktop_focus(&self, active_host_id: Option<&str>, focused: bool) {
        if let Some(upkeep) = &self.upkeep {
            upkeep.set_desktop_focus(active_host_id, focused);
        }
    }
    fn upkeep_set_shown_hosts(&self, shown: &[String]) {
        if let Some(upkeep) = &self.upkeep {
            upkeep.set_shown_hosts(shown);
        }
    }
    fn can_auto_resume(&self, provider: SessionProvider, session_id: &str, transcript_path: &str, is_chat: bool) -> bool {
        can_auto_resume_on_disk(provider, session_id, transcript_path, is_chat)
    }
    fn reload_host_record(&self, host: &HostRecord) -> Option<HostRecord> {
        (self.actions.hooks().reload_host)(host)
    }
    fn woken_at(&self, host_id: &str) -> Option<DateTime<Utc>> {
        self.state.woken_at(host_id)
    }
    fn rename_hibernated_session(&self, host: &HostRecord, name: &str) -> Result<String, String> {
        self.actions.rename_hibernated_session(host, name).map_err(|e| e.message().to_string())
    }

    fn devices(&self) -> Vec<PairedDevice> {
        self.devices.devices()
    }
    fn issue_pairing_code(&self, now: DateTime<Utc>) -> String {
        self.devices.issue_pairing_code(now)
    }
    fn code_expires_utc(&self) -> Option<DateTime<Utc>> {
        self.devices.code_expires_utc()
    }

    fn list_profiles(&self) -> ProfilesResult {
        self.actions.list_profiles()
    }
    fn start_session(&self, request: &DesktopStartRequest, settings: &Settings, remember: &dyn Fn(&str)) -> Result<Option<HostLaunchResult>, String> {
        self.actions.start_session(request, settings, Some(remember)).map_err(|e| e.message().to_string())
    }
    fn restart_session<'a>(&'a self, host: &'a HostRecord, info: &'a SessionInfo, settings: Settings) -> BoxFuture<'a, Result<HostRestartResult, String>> {
        Box::pin(async move { self.actions.restart_session_async(host, Some(info), &settings, None).await.map_err(|e| e.message().to_string()) })
    }
    fn hibernate_session<'a>(&'a self, host: &'a HostRecord, info: &'a SessionInfo) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move { self.actions.hibernate_session_async(host, Some(info)).await.map_err(|e| e.message().to_string()) })
    }
    fn wake_session<'a>(
        &'a self,
        host: &'a HostRecord,
        info: &'a SessionInfo,
        settings: Settings,
        prompt: String,
    ) -> BoxFuture<'a, Result<HostRestartResult, String>> {
        Box::pin(async move { self.actions.wake_session_async(host, Some(info), &settings, &prompt).await.map_err(|e| e.message().to_string()) })
    }
    fn read_hibernated_transcript(&self, host: &HostRecord) -> HibernatedTranscript {
        self.actions.read_hibernated_transcript(host)
    }
    fn is_restarting(&self, host_id: &str) -> bool {
        self.actions.is_restarting(host_id)
    }
    fn end_session(&self, host: &HostRecord, live_session_id: &str) {
        self.actions.end_session(host, Some(live_session_id));
    }
    fn host_alive(&self, host: &HostRecord) -> bool {
        (self.actions.hooks().host_alive)(host)
    }
    fn forget_exited_host(&self, host: &HostRecord, live_session_id: &str) {
        self.actions.forget_exited_host(host, Some(live_session_id));
    }
    fn adopt_external(&self, request: &AdoptRequest, settings: &Settings) -> Result<HostLaunchResult, String> {
        self.actions.adopt_external(request, settings).map_err(|e| e.message().to_string())
    }
    fn spawn_mcp_auth(&self, host: &HostRecord, server: &str) -> Result<HostLaunchResult, String> {
        self.actions.spawn_mcp_auth(host, server).map_err(|e| e.message().to_string())
    }
    fn focus_external(&self, session: &SessionInfo) -> bool {
        self.actions.focus_session(session)
    }
    fn open_link(&self, uri: &str) -> OpenLinkResult {
        self.actions.open_link(uri)
    }
    fn allow_firewall(&self, port: i32) -> FirewallResult {
        self.actions.allow_firewall(port)
    }
}

// ---------------- composition ----------------

/// Where the server listens and what it accepts. A port below 0 starts no listener.
pub struct ServerSetup {
    pub bind: IpAddr,
    pub mobile_port: i32,
    pub desktop_port: i32,
    pub admin_token: String,
    pub relay_key: String,
}

impl ServerSetup {
    /// Loopback desktop listener on any free port, no phone listener yet.
    pub fn desktop_only(admin_token: impl Into<String>) -> Self {
        Self { bind: IpAddr::V4(Ipv4Addr::UNSPECIFIED), mobile_port: -1, desktop_port: 0, admin_token: admin_token.into(), relay_key: String::new() }
    }
}

pub type Customize<T> = Box<dyn FnOnce(T) -> T + Send>;

pub type ContextFactory = Box<dyn FnOnce(&Arc<GatewayServer>) -> DesktopContextOptions + Send>;

/// Everything [`Daemon::compose`] takes. The board and upkeep deps are built here, already wired to the
/// state and the context; `prs` and `upkeep` may then replace what reaches outside (GitHub, the ledger).
pub struct DaemonSetup {
    pub state_options: DesktopStateOptions,
    pub state_hooks: DesktopStateHooks,
    pub action_hooks: ActionHooks,
    pub usage: UsageDeps,
    pub prs: Customize<PrBoardDeps>,
    pub upkeep: Customize<UpkeepDeps>,
    pub can_auto_resume: CanAutoResume,
    pub devices: Arc<DeviceStore>,
    pub folders: FoldersOf,
    pub server: ServerSetup,
    /// Built once the server exists, since the phone port and the gateway switch are the server's.
    pub context: ContextFactory,
}

/// The composed daemon. Nothing is started: the caller starts the server and the services.
pub struct Daemon {
    pub state: Arc<DesktopState>,
    pub actions: Arc<DesktopActions>,
    pub usage: Arc<UsageService>,
    pub prs: Arc<PrBoardService>,
    pub upkeep: Arc<UpkeepService>,
    pub devices: Arc<DeviceStore>,
    pub context: Arc<DesktopDaemonContext>,
    pub server: Arc<GatewayServer>,
}

impl Daemon {
    /// Wires the services to each other and to the server. Call inside a tokio runtime: the services bind
    /// their single-flight runs to it.
    pub fn compose(setup: DaemonSetup) -> Daemon {
        let state = DesktopState::new(setup.state_options, setup.state_hooks);
        let actions = Arc::new(DesktopActions::new(setup.action_hooks));
        let usage = Arc::new(UsageService::new(setup.usage));

        let prs = {
            let (get, mutate, sources, describe) = (state.clone(), state.clone(), state.clone(), state.clone());
            let deps = PrBoardDeps::new(
                Arc::new(move || get.settings_snapshot()),
                Arc::new(move |change: SettingsMutation<'_>| mutate.mutate_settings(|s| change(s))),
                Arc::new(move || PrSessionView::sources_from(&sources.pr_sessions())),
                Arc::new(move |id: &str| describe.describe_session(id)),
            );
            Arc::new(PrBoardService::new((setup.prs)(deps)))
        };

        let server = {
            let (catalog, hosts) = (state.clone(), state.clone());
            let mut config = GatewayConfig::new(
                setup.devices.clone() as Arc<dyn DeviceRegistry>,
                Arc::new(move || (*catalog.mobile_catalog()).clone()),
                Arc::new(move |id: &str| hosts.host_by_id(id)),
                setup.server.admin_token,
            );
            config.bind = setup.server.bind;
            config.port = setup.server.mobile_port;
            config.desktop_port = setup.server.desktop_port;
            config.relay_key = setup.server.relay_key;
            GatewayServer::new(config)
        };

        let context_slot: Arc<OnceLock<Weak<DesktopDaemonContext>>> = Arc::new(OnceLock::new());
        let upkeep = {
            let slot = context_slot.clone();
            let on_restart: upkeep_service::RestartFn = Arc::new(move |decision: UpkeepDecision| {
                let context = slot.get().and_then(Weak::upgrade);
                Box::pin(async move {
                    let Some(context) = context else { return false };
                    match context.auto_restart(&decision).await {
                        Ok(restarted) => restarted,
                        Err(e) => {
                            crate::paths::log_gateway(&format!("auto-restart of host {} failed: {e}", decision.host_id));
                            false
                        }
                    }
                })
            });
            let (weak_server, settings) = (Arc::downgrade(&server), state.clone());
            let enabled: upkeep_service::Flag = Arc::new(move || {
                weak_server.upgrade().is_some_and(|s| s.desktop_subscribers() > 0) && settings.settings_snapshot().auto_restart_on_update
            });
            let hibernate_slot = context_slot.clone();
            let on_hibernate: upkeep_service::HibernateFn = Arc::new(move |host_id: String| {
                let context = hibernate_slot.get().and_then(Weak::upgrade);
                Box::pin(async move {
                    let Some(context) = context else { return false };
                    match context.auto_hibernate(&host_id).await {
                        Ok(done) => done,
                        Err(e) => {
                            crate::paths::log_gateway(&format!("auto-hibernate of host {host_id} failed: {e}"));
                            false
                        }
                    }
                })
            });
            let hib_settings = state.clone();
            let hibernate_hours: upkeep_service::Hours = Arc::new(move || hib_settings.settings_snapshot().hibernate_idle_hours);
            let touch_state = state.clone();
            let mut deps = UpkeepDeps::new(on_restart, enabled);
            deps.on_hibernate = Some(on_hibernate);
            deps.on_touch_shown = Some(Arc::new(move |hosts: &[String]| {
                for id in hosts {
                    touch_state.touch_viewed(id, None);
                }
            }));
            deps.hibernate_idle_hours = hibernate_hours;
            let (slot, can_auto_resume) = (context_slot.clone(), setup.can_auto_resume.clone());
            deps.get_candidates = Some(Arc::new(move || {
                slot.get().and_then(Weak::upgrade).map(|c| c.upkeep_candidates(&*can_auto_resume)).unwrap_or_default()
            }));
            deps.refresh_environment = Arc::new(fresh_env::refresh_process);
            Arc::new(UpkeepService::new((setup.upkeep)(deps)))
        };
        let refresh = Arc::downgrade(&state);
        upkeep.on_versions_changed(move || {
            if let Some(state) = refresh.upgrade() {
                state.debounced_refresh();
            }
        });

        let backend = Arc::new(DaemonBackend {
            state: state.clone(),
            actions: actions.clone(),
            usage: usage.clone(),
            prs: prs.clone(),
            upkeep: Some(upkeep.clone()),
            devices: setup.devices.clone(),
            folders: setup.folders,
        });
        let context = DesktopDaemonContext::new(backend, (setup.context)(&server));
        let _ = context_slot.set(Arc::downgrade(&context));
        context.attach(&server);

        Daemon { state, actions, usage, prs, upkeep, devices: setup.devices, context, server }
    }

    /// Stops every timer and watcher. The server is closed separately with `server.shutdown().await`.
    pub fn dispose(&self) {
        self.upkeep.dispose();
        self.prs.dispose();
        self.usage.dispose();
        self.state.dispose();
    }
}

/// The production setup: the real scan, launches, network and disk, over the given data folder and registry.
pub fn production_setup(
    data_dir: &Path,
    registry: Arc<crate::session_registry::SessionRegistry>,
    phone_read: Arc<crate::phone_read_store::PhoneReadStore>,
    devices: Arc<DeviceStore>,
    server: ServerSetup,
    context: ContextFactory,
) -> DaemonSetup {
    let mut state_options = DesktopStateOptions::new(data_dir);
    // Not owned until a desktop client claims it: the WPF window may be running and writing the same files.
    state_options.desktop_owned = false;
    state_options.registry = Some(registry.clone());
    state_options.phone_read = Some(phone_read);
    let forget = registry.clone();
    DaemonSetup {
        state_options,
        state_hooks: production_state_hooks(),
        action_hooks: production_action_hooks(Arc::new(move |id: &str| forget.forget(id))),
        usage: UsageDeps::new(Arc::new(codex_usage_meters)),
        prs: Box::new(|deps| deps),
        upkeep: Box::new(|deps| deps),
        can_auto_resume: Arc::new(can_auto_resume_on_disk),
        devices,
        folders: Arc::new(session_starter::folders),
        server,
        context,
    }
}
