
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use sd_deck::{DeckModel, DeckTab, DropSide, HostRef};
use sd_protocol::{
    AdoptRequest, Board, DeckLayout, DesktopEvent, DesktopSessionEntry, DesktopSnapshot, DesktopStartRequest,
    DeviceInfo, ExternalSessionEntry, FirewallResult, HostLaunchResult, HostRestartResult, MachineLoad, McpAuthRequest,
    PairCodeResponse, ProfilesResult, ROW_ORDER_NAME, ROW_ORDER_STATE, RelayStatus, SessionGroup, Settings,
    SettingsPatch, UsageSnapshot, VisibilityRequest,
};

use crate::platform::ListNavKey;
use crate::title_marks::{is_exe_path, strip_title_marks};

pub const MIN_ZOOM: f32 = 0.6;
pub const MAX_ZOOM: f32 = 2.5;
/// Chromium's chat-pane zoom ran roughly this far each way before the text stopped being readable.
pub const MIN_CHAT_ZOOM: f32 = 0.65;
pub const MAX_CHAT_ZOOM: f32 = 2.2;
pub const MIN_TERMINAL_FONT: f64 = crate::views::settings::FONT_SIZE_MIN;
pub const MAX_TERMINAL_FONT: f64 = crate::views::settings::FONT_SIZE_MAX;
/// How long a status message stands in for the live and unread counts in the title bar.
pub const STATUS_SHOWN_FOR: std::time::Duration = std::time::Duration::from_secs(5);
pub const DEFAULT_SIDEBAR_WIDTH: f32 = 420.0;
pub const SIDEBAR_RANGE: std::ops::Range<f32> = 260.0..900.0;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TabItem {
    pub host_id: String,
    pub session_id: String,
    pub provider: String,
    pub title: String,
    pub kind: String,
    pub port: u16,
    pub token: String,
    pub exited: bool,
    pub hibernated: bool,
}

impl TabItem {
    pub fn from_entry(e: &DesktopSessionEntry) -> Self {
        Self {
            host_id: e.host_id.clone(),
            session_id: e.session_id.clone(),
            provider: e.provider.clone(),
            title: strip_title_marks(if e.title.is_empty() { &e.name } else { &e.title }),
            kind: e.kind.clone(),
            port: e.port,
            token: e.token.clone(),
            exited: e.host_exited,
            hibernated: e.hibernated,
        }
    }

    pub fn from_launch(r: &HostLaunchResult) -> Self {
        Self {
            host_id: r.host_id.clone(),
            provider: r.provider.clone(),
            title: r.provider.clone(),
            kind: r.kind.clone(),
            port: r.port,
            token: r.token.clone(),
            ..Self::default()
        }
    }

    pub fn is_chat(&self) -> bool {
        self.kind == "chat"
    }
}

impl HostRef for TabItem {
    fn host_id(&self) -> &str {
        &self.host_id
    }

    fn session_id(&self) -> &str {
        &self.session_id
    }
}

impl DeckTab for TabItem {
    type Host = TabItem;

    fn host(&self) -> &TabItem {
        self
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GroupPrompt {
    /// `initial_member` is the host id of a session that joins the group once it is created.
    New {
        initial_member: Option<String>,
    },
    Rename {
        current: String,
    },
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum ActiveOverlay {
    #[default]
    None,
    Settings,
    GroupPrompt(GroupPrompt),
}

/// `group_idx` and `at` index [`DeckModel::groups`]; `pinned_group` and `DropSpacer::group_idx` count pinned columns only.
#[derive(Clone, Debug, PartialEq)]
pub enum AppCommand {
    OpenSession(String),
    /// Opens a session as a click on its row does, leaving the keyboard where it is: stepping through the list.
    BrowseSession(String),
    StartSession(DesktopStartRequest),
    RestartSession(String),
    HibernateSession(String),
    WakeSession { host_id: String, prompt: Option<String> },
    RenameHibernatedSession { host_id: String, name: String },
    HibernateIdle,
    EndSession(String),
    RemoveSession(String),
    /// Session id and whether to adopt it as a chat.
    AdoptExternal(String, bool),
    /// Host id and MCP server name.
    SpawnMcpAuth(String, String),
    MarkRead(String),
    MarkAllRead,

    UpdateGroups(Vec<SessionGroup>),
    /// The host id of a session to put in the new group, when it was asked for from that session's row.
    OpenNewGroupPrompt(Option<String>),
    OpenRenameGroupPrompt(String),
    SetRowOrder(String),
    UpdateColumns { visible: BTreeMap<String, bool>, order: BTreeMap<String, i32>, width: BTreeMap<String, f64> },
    SetZoom(f32),
    SetChatZoom(f32),
    ResetZoom,
    SetSidebarWidth(f32),
    /// The chat column's width once a grip is let go; `None` is back to the stylesheet's.
    SetChatColumnWidth(Option<f32>),
    StepTerminalFont(i32),
    ListKey(ListNavKey),

    ActivateTab(String),
    CloseTab(String),
    /// Closes every other tab in the deck, as `DeckPane.CloseOthersMenu_Click` does.
    CloseOtherTabs(String),
    CloseAllTabs,
    SplitTabRight(String),
    MoveTab { host_id: String, group_idx: usize, index: usize },
    DropTab { host_id: String, pinned_group: usize, side: DropSide },
    DropSpacer { group_idx: usize, pinned_group: usize, side: DropSide },
    AddSpacer { at: usize },
    RemoveSpacer(usize),
    AddPrPane { at: usize },
    RemovePrPane,
    PinGroup(usize),
    UnpinGroup(usize),
    OpenFlyout(Option<usize>),
    ApplyFractions(Vec<f64>),
    CycleTab(i32),
    CloseActiveTab,
    /// A title the host reported over its socket; empty goes back to the scanned one.
    SetTabTitle { host_id: String, title: String },
    /// The host said its session ended, before any scan says so.
    SetTabExited(String),
    /// Shown and not minimized.
    SetWindowVisible(bool),
    /// Clears the status message if it is still the one of that generation.
    ClearStatus(u64),

    RefreshPrs,
    TogglePrSection(String),
    TogglePrSeries(String),
    FocusSessionById(String),

    OpenSettings,
    CloseOverlay,
    PatchSettings(Box<SettingsPatch>),
    IssuePairCode,
    /// The pairing code that has run out; a newer one stays.
    ExpirePairCode(String),
    RevokeDevice(String),
    AllowFirewall(Option<u16>),
    OpenLink(String),
    CopyText(String),
    ToggleAlwaysOnTop,
    CheckUpdates,
    /// The title bar's update button: swap in the staged build and restart on it.
    ApplyUpdate,
    Quit,
}

pub type AppActionSink = Arc<dyn Fn(AppCommand) + Send + Sync>;

pub fn channel_sink(tx: async_channel::Sender<AppCommand>) -> AppActionSink {
    Arc::new(move |cmd| {
        let _ = tx.try_send(cmd);
    })
}

#[derive(Clone, Debug, PartialEq)]
pub enum DaemonRequest {
    StartSession(DesktopStartRequest),
    RestartSession { host_id: String, force: bool },
    HibernateSession(String),
    WakeSession { host_id: String, prompt: String },
    RenameHibernatedSession { host_id: String, name: String },
    HibernateIdle,
    EndSession(String),
    RemoveSession(String),
    Adopt(AdoptRequest),
    McpAuth(McpAuthRequest),
    MarkRead(String),
    MarkAllRead,
    PutGroups(Vec<SessionGroup>),
    PutLayout(DeckLayout),
    PatchSettings(Box<SettingsPatch>),
    Visibility(VisibilityRequest),
    RefreshPrs,
    TogglePrSection(String),
    TogglePrSeries(String),
    OpenLink(String),
    FocusExternal(String),
    IssuePairCode,
    ListDevices,
    RevokeDevice(String),
    AllowFirewall(Option<u16>),
}

#[derive(Clone, Debug, PartialEq)]
pub enum DaemonInbound {
    Connected(bool),
    Snapshot(Box<DesktopSnapshot>),
    Event(Box<DesktopEvent>),
    Launched(HostLaunchResult),
    Restarted(HostRestartResult),
    WakeFailed { host_id: String, error: String },
    HibernatedIdle(i32),
    PairCode(PairCodeResponse),
    Devices(Vec<DeviceInfo>),
    /// `error` is `None` when the device is gone, revoked now or before.
    Revoked { device_id: String, error: Option<String> },
    Firewall(FirewallResult),
    PrBoard(Board),
    Groups(Vec<SessionGroup>),
    Settings(Box<Settings>),
    Failed { request: String, error: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PlatformEffect {
    ShowWindow,
    SetAlwaysOnTop(bool),
    SetShowInTaskbar(bool),
    SetRunOnLogin(bool),
    ApplyTheme { dark: bool },
    CopyText(String),
    AllowDaemonForeground,
    AllowOpenLinkForeground,
    CheckUpdates,
    ApplyUpdate,
    Quit,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Effect {
    Daemon(DaemonRequest),
    Platform(PlatformEffect),
}

/// The Settings action a notice is about, so that action succeeding takes its error away.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettingsAction {
    PairCode,
    Revoke,
    Save,
    Firewall,
    RunOnLogin,
    HibernateIdle,
}

impl SettingsAction {
    /// The action behind a failed request, by the label `daemon_bridge::request_label` gives it.
    fn of_request(label: &str) -> Option<Self> {
        match label {
            "Pairing code" => Some(Self::PairCode),
            "Revoke device" => Some(Self::Revoke),
            "Save settings" => Some(Self::Save),
            "Firewall rule" => Some(Self::Firewall),
            "Hibernate idle sessions" => Some(Self::HibernateIdle),
            _ => None,
        }
    }
}

/// What the Settings modal says about the last thing done in it, shown inside it rather than behind its backdrop.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SettingsNotice {
    pub action: SettingsAction,
    pub text: String,
    pub error: bool,
}

/// A section of the session list: one named group, or the sessions in none (`name` empty).
#[derive(Clone, Debug, PartialEq)]
pub struct SidebarSection<'a> {
    pub name: &'a str,
    pub collapsed: bool,
    pub rows: Vec<&'a DesktopSessionEntry>,
}

pub struct AppState {
    pub sessions: Vec<DesktopSessionEntry>,
    pub external: Vec<ExternalSessionEntry>,
    pub external_count: usize,
    pub groups: Vec<SessionGroup>,
    pub settings: Settings,
    pub usage: UsageSnapshot,
    pub prs: Board,
    pub machine: Option<MachineLoad>,
    pub relay: Option<RelayStatus>,
    pub profiles: ProfilesResult,
    pub folders: Vec<String>,
    pub devices: Vec<DeviceInfo>,
    pub deck: DeckModel<TabItem>,
    pub active_flyout: Option<usize>,
    pub overlay: ActiveOverlay,
    pub sidebar_width: f32,
    pub zoom: f32,
    pub chat_zoom: f32,
    /// Unzoomed, shared by every chat pane. Set without a notify while a grip is dragged.
    pub chat_column_width: Option<f32>,
    /// Bumped whenever a session is opened or a tab activated, so the pane in front takes the keyboard even
    /// when it was already in front.
    pub focus_request: u64,
    /// Bumped only on explicit navigation (open/browse/activate/launch/initial restore) so the sidebar
    /// reveals the active row without jumping when ending a session or closing a tab falls back to a neighbor.
    pub sidebar_reveal: u64,
    pub daemon_connected: bool,
    pub status_message: Option<String>,
    /// Moves with every status message, so a timer clears only the message it was started for.
    pub status_generation: u64,
    /// A staged release's tag; the title bar's update button shows only while there is one.
    pub update_ready_tag: Option<String>,
    /// Whether the Run at login switch reaches the Run value: false for a dev build started without `--cutover`.
    pub run_on_login_applies: bool,
    pub window_visible: bool,
    pub pair_code: Option<PairCodeResponse>,
    pub settings_notice: Option<SettingsNotice>,
    /// Devices taken off the list while their revocation is in flight, with where they stood, to put back if it fails.
    pub revoking: BTreeMap<String, (usize, DeviceInfo)>,
    /// Titles hosts reported over their sockets (a terminal's OSC title), by host id; they win over the scan's.
    pub live_titles: BTreeMap<String, String>,
    /// Hosts whose socket said they exited; a scan from before that would otherwise show them running again.
    pub exited_tabs: BTreeSet<String>,
    /// Hosts asked to end or be removed, hidden from scans that still list them until one does not.
    pub ending: BTreeSet<String>,
    /// Hibernated hosts currently waking up (shown as "Waking…" on the composer until `HostReplaced` lands).
    pub waking: BTreeSet<String>,
    /// Per-host wake failure counter so a hibernated chat view can restore its draft and drop a pending bubble.
    pub wake_failures: BTreeMap<String, u64>,
    pub has_snapshot: bool,
}

impl Default for AppState {
    fn default() -> Self {
        Self {
            sessions: Vec::new(),
            external: Vec::new(),
            external_count: 0,
            groups: Vec::new(),
            settings: Settings::default(),
            usage: UsageSnapshot::default(),
            prs: Board::default(),
            machine: None,
            relay: None,
            profiles: ProfilesResult::default(),
            folders: Vec::new(),
            devices: Vec::new(),
            deck: DeckModel::new(),
            active_flyout: None,
            overlay: ActiveOverlay::None,
            sidebar_width: DEFAULT_SIDEBAR_WIDTH,
            zoom: 1.0,
            chat_zoom: 1.0,
            chat_column_width: None,
            focus_request: 0,
            sidebar_reveal: 0,
            daemon_connected: false,
            status_message: None,
            status_generation: 0,
            update_ready_tag: None,
            run_on_login_applies: false,
            window_visible: false,
            pair_code: None,
            settings_notice: None,
            revoking: BTreeMap::new(),
            live_titles: BTreeMap::new(),
            exited_tabs: BTreeSet::new(),
            ending: BTreeSet::new(),
            waking: BTreeSet::new(),
            wake_failures: BTreeMap::new(),
            has_snapshot: false,
        }
    }
}

impl AppState {
    pub fn new(settings: Settings) -> Self {
        let mut state = Self { groups: settings.session_groups.clone(), settings, ..Self::default() };
        state.take_view_sizes();
        state
    }

    fn take_view_sizes(&mut self) {
        let s = &self.settings;
        self.zoom = clamp_zoom(s.zoom as f32);
        self.chat_zoom = if s.chat_zoom.is_finite() && s.chat_zoom > 0.0 { clamp_chat_zoom(s.chat_zoom as f32) } else { 1.0 };
        self.sidebar_width = sidebar_width_of(s.sidebar_width);
        self.chat_column_width = s
            .chat_column_width
            .filter(|w| w.is_finite() && *w >= f64::from(crate::views::chat::MIN_COLUMN_WIDTH))
            .map(|w| w as f32);
    }

    pub fn from_snapshot(snapshot: DesktopSnapshot) -> Self {
        let mut state = Self::default();
        state.apply_snapshot(snapshot);
        state
    }

    pub fn is_waking(&self, host_id: &str) -> bool {
        self.waking.contains(host_id)
    }

    pub fn wake_failure_seq(&self, host_id: &str) -> u64 {
        self.wake_failures.get(host_id).copied().unwrap_or(0)
    }

    pub fn session(&self, host_id: &str) -> Option<&DesktopSessionEntry> {
        self.sessions.iter().find(|s| s.host_id == host_id)
    }

    pub fn session_by_session_id(&self, session_id: &str) -> Option<&DesktopSessionEntry> {
        if session_id.is_empty() {
            return None;
        }
        let mut matching = self.sessions.iter().filter(|s| s.session_id == session_id);
        let first = matching.clone().next();
        matching.find(|s| !s.host_exited).or(first)
    }

    pub fn unread_count(&self) -> usize {
        self.sessions.iter().filter(|s| s.is_unread && !s.is_background_agent).count()
    }

    pub fn live_count(&self) -> usize {
        self.sessions.iter().filter(|s| !s.host_exited && !s.is_background_agent).count()
    }

    pub fn is_name_order(&self) -> bool {
        self.settings.row_order == ROW_ORDER_NAME
    }

    pub fn sorted_sessions(&self) -> Vec<&DesktopSessionEntry> {
        let by_name = self.is_name_order();
        let mut rows: Vec<&DesktopSessionEntry> = self.sessions.iter().collect();
        rows.sort_by(|a, b| {
            a.group_order
                .cmp(&b.group_order)
                .then_with(|| {
                    if by_name { a.host_exited.cmp(&b.host_exited) } else { a.sort_priority.cmp(&b.sort_priority) }
                })
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
                .then_with(|| a.name.cmp(&b.name))
        });
        rows
    }

    pub fn sidebar_sections(&self) -> Vec<SidebarSection<'_>> {
        let mut sections: Vec<SidebarSection<'_>> = Vec::new();
        for row in self.sorted_sessions() {
            match sections.iter_mut().find(|s| s.name == row.group) {
                Some(section) => section.rows.push(row),
                None => sections.push(SidebarSection {
                    name: row.group.as_str(),
                    collapsed: self.is_group_collapsed(&row.group),
                    rows: vec![row],
                }),
            }
        }
        for g in &self.groups {
            if !sections.iter().any(|s| s.name == g.name) {
                sections.push(SidebarSection { name: g.name.as_str(), collapsed: g.collapsed, rows: Vec::new() });
            }
        }
        sections
    }

    pub fn is_group_collapsed(&self, name: &str) -> bool {
        !name.is_empty() && self.groups.iter().any(|g| g.name == name && g.collapsed)
    }

    pub fn active_host_id(&self) -> Option<&str> {
        self.deck.focused_group().and_then(|g| g.active_id())
    }

    pub fn layout(&self) -> DeckLayout {
        self.deck.snapshot(
            |h| h.session_id.clone(),
            |h| self.session(&h.host_id).is_some_and(|s| !s.host_exited),
        )
    }

    pub fn visibility(&self, visible: bool, focused: bool) -> VisibilityRequest {
        VisibilityRequest {
            visible,
            focused,
            active_host_id: self.active_host_id().unwrap_or_default().to_string(),
            has_pr_pane: self.deck.pr_pane().is_some(),
            shown_host_ids: self.shown_hosts().into_iter().map(str::to_string).collect(),
        }
    }

    pub fn apply_snapshot(&mut self, snapshot: DesktopSnapshot) {
        let DesktopSnapshot {
            sessions,
            external,
            external_count,
            groups,
            deck,
            settings,
            usage,
            prs,
            machine,
            relay,
            profiles,
            folders,
            devices,
        } = snapshot;
        self.sessions = sessions;
        self.external = external;
        self.external_count = external_count.max(0) as usize;
        self.groups = groups;
        let gateway = gateway_key(&self.settings);
        self.settings = settings;
        self.follow_gateway(gateway);
        self.take_view_sizes();
        self.usage = usage;
        self.prs = prs;
        self.machine = machine;
        self.relay = relay;
        self.profiles = profiles;
        self.folders = folders;
        self.take_devices(devices);
        let hosts: Vec<TabItem> =
            self.sessions.iter().filter(|s| !s.is_background_agent).map(TabItem::from_entry).collect();
        self.deck.restore(&deck, &hosts, |h| h);
        self.ending.clear();
        if !self.has_snapshot {
            self.focus_request += 1;
            self.sidebar_reveal += 1;
        }
        self.has_snapshot = true;
        self.sync_tabs();
    }

    pub fn apply_event(&mut self, event: DesktopEvent) {
        match event {
            DesktopEvent::Sessions(mut payload) => {
                self.ending.retain(|id| payload.sessions.iter().any(|s| s.host_id == *id));
                payload.sessions.retain(|s| !self.ending.contains(&s.host_id));
                self.sessions = payload.sessions;
                self.external = payload.external;
                self.external_count = payload.external_count.max(0) as usize;
                self.sync_tabs();
            }
            DesktopEvent::Usage { usage } => self.usage = usage,
            DesktopEvent::Prs { board } => self.prs = board,
            DesktopEvent::PrsFetched { fetched_at, error } => {
                self.prs.fetched_at = fetched_at;
                self.prs.error = error;
            }
            DesktopEvent::Machine { machine } => self.machine = machine,
            DesktopEvent::Relay { relay } => self.relay = relay,
            DesktopEvent::Settings { settings } => self.replace_settings(settings),
            DesktopEvent::HostReplaced { old_host_id, new_host_id, host } => {
                self.replace_host(&old_host_id, &new_host_id, host);
            }
            DesktopEvent::Devices { devices } => self.take_devices(devices),
        }
    }

    pub fn apply_inbound(&mut self, inbound: DaemonInbound) -> Vec<Effect> {
        let before = WindowLook::of(&self.settings);
        let mut effects = self.take_inbound(inbound);
        effects.extend(before.changes_to(WindowLook::of(&self.settings)));
        effects
    }

    fn take_inbound(&mut self, inbound: DaemonInbound) -> Vec<Effect> {
        match inbound {
            DaemonInbound::Connected(connected) => {
                self.daemon_connected = connected;
                if connected {
                    self.status_message = None;
                }
            }
            DaemonInbound::Snapshot(snapshot) => {
                self.daemon_connected = true;
                self.apply_snapshot(*snapshot);
                let mut effects = self.introduce_pr_pane();
                effects.extend(self.mark_shown_read());
                return effects;
            }
            DaemonInbound::Event(event) => {
                let sessions = matches!(*event, DesktopEvent::Sessions(_));
                self.apply_event(*event);
                if sessions {
                    return self.mark_shown_read();
                }
            }
            DaemonInbound::Launched(result) => {
                if !result.host_id.is_empty() {
                    match self.session(&result.host_id) {
                        Some(entry) => {
                            let tab = TabItem::from_entry(entry);
                            if self.deck.find_by_host(&tab.host_id).is_none() {
                                self.deck.add(tab, true);
                            }
                        }
                        None => self.deck.add(TabItem::from_launch(&result), true),
                    }
                    self.focus_request += 1;
                    self.sidebar_reveal += 1;
                    self.deck.activate(&result.host_id);
                    return self.persist_layout().into_iter().collect();
                }
            }
            DaemonInbound::Restarted(result) => {
                self.waking.remove(&result.old_host_id);
                self.waking.remove(&result.new_host_id);
                let host = self.session(&result.new_host_id).cloned();
                let scanned = host.is_some();
                self.replace_host(&result.old_host_id, &result.new_host_id, host);
                // Before its first scan the new host is reached where the restart said, not at the old host's port.
                if !scanned && let Some(tab) = self.deck.find_by_host(&result.new_host_id) {
                    let mut tab = tab.clone();
                    tab.port = result.port;
                    tab.token = result.token.clone();
                    tab.hibernated = false;
                    if !result.kind.is_empty() {
                        tab.kind = result.kind.clone();
                    }
                    if !result.provider.is_empty() {
                        tab.provider = result.provider.clone();
                    }
                    self.deck.replace_host(&result.new_host_id, tab, |h| h);
                }
            }
            DaemonInbound::WakeFailed { host_id, error } => {
                self.waking.remove(&host_id);
                let seq = self.wake_failures.entry(host_id).or_insert(0);
                *seq += 1;
                let text = if error.is_empty() { "Wake session failed".to_string() } else { format!("Wake session: {error}") };
                self.set_status(text);
            }
            DaemonInbound::HibernatedIdle(count) => {
                let text = match count {
                    0 => "No idle chat sessions to hibernate".to_string(),
                    1 => "Hibernated 1 idle chat session".to_string(),
                    n => format!("Hibernated {n} idle chat sessions"),
                };
                self.tell_settings(SettingsAction::HibernateIdle, text.clone(), false);
                self.set_status(text);
            }
            DaemonInbound::PairCode(code) => {
                if self.overlay == ActiveOverlay::Settings {
                    self.pair_code = Some(code);
                    self.settings_succeeded(SettingsAction::PairCode);
                }
            }
            DaemonInbound::Devices(devices) => self.take_devices(devices),
            DaemonInbound::Revoked { device_id, error } => {
                let pending = self.revoking.remove(&device_id);
                match error {
                    Some(error) => {
                        if let Some((at, device)) = pending
                            && !self.devices.iter().any(|d| d.id == device_id)
                        {
                            self.devices.insert(at.min(self.devices.len()), device);
                        }
                        self.settings_failed(SettingsAction::Revoke, format!("Revoke device: {error}"));
                    }
                    None => self.settings_succeeded(SettingsAction::Revoke),
                }
                return vec![Effect::Daemon(DaemonRequest::ListDevices)];
            }
            DaemonInbound::Firewall(result) => {
                let text =
                    if result.ok { "Firewall rule added".to_string() } else { format!("Firewall rule failed: {}", result.error) };
                self.tell_settings(SettingsAction::Firewall, text.clone(), !result.ok);
                self.set_status(text);
            }
            DaemonInbound::PrBoard(board) => self.prs = board,
            DaemonInbound::Groups(groups) => {
                self.settings.session_groups = groups.clone();
                self.groups = groups;
            }
            DaemonInbound::Settings(settings) => {
                self.replace_settings(*settings);
                self.settings_succeeded(SettingsAction::Save);
            }
            DaemonInbound::Failed { request, error } => {
                if request == "End session" || request == "Remove session" {
                    self.ending.clear();
                }
                let text = if error.is_empty() { format!("{request} failed") } else { format!("{request}: {error}") };
                match SettingsAction::of_request(&request) {
                    Some(action) => self.settings_failed(action, text),
                    None => self.set_status(text),
                }
            }
        }
        Vec::new()
    }

    /// Says `message` in the title bar, and inside the Settings modal while it is open, where the title bar is behind its backdrop.
    pub fn settings_failed(&mut self, action: SettingsAction, message: impl Into<String>) {
        let message = message.into();
        self.tell_settings(action, message.clone(), true);
        self.set_status(message);
    }

    fn tell_settings(&mut self, action: SettingsAction, text: String, error: bool) {
        if self.overlay == ActiveOverlay::Settings {
            self.settings_notice = Some(SettingsNotice { action, text, error });
        }
    }

    /// Says `message` inside the Settings modal as information, not as a failure.
    pub fn settings_noted(&mut self, action: SettingsAction, message: impl Into<String>) {
        self.tell_settings(action, message.into(), false);
    }

    pub fn settings_succeeded(&mut self, action: SettingsAction) {
        if self.settings_notice.as_ref().is_some_and(|n| n.action == action && n.error) {
            self.settings_notice = None;
        }
    }

    /// A list from the daemon, less any device whose revocation is still in flight.
    fn take_devices(&mut self, mut devices: Vec<DeviceInfo>) {
        devices.retain(|d| !self.revoking.contains_key(&d.id));
        self.devices = devices;
    }

    /// A pairing code names the listener it was issued for, so one shown for another port or a stopped gateway is wrong.
    fn follow_gateway(&mut self, before: (bool, u16)) {
        if gateway_key(&self.settings) != before {
            self.pair_code = None;
        }
    }
}

fn gateway_key(s: &Settings) -> (bool, u16) {
    (s.gateway.enabled, s.gateway.port)
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct WindowLook {
    dark: bool,
    always_on_top: bool,
    show_in_taskbar: bool,
}

impl WindowLook {
    fn of(s: &Settings) -> Self {
        Self {
            dark: crate::theme::is_dark_theme(&s.theme),
            always_on_top: s.always_on_top,
            show_in_taskbar: s.show_in_taskbar,
        }
    }

    fn changes_to(self, after: Self) -> Vec<Effect> {
        let mut effects = Vec::new();
        if after.dark != self.dark {
            effects.push(Effect::Platform(PlatformEffect::ApplyTheme { dark: after.dark }));
        }
        if after.always_on_top != self.always_on_top {
            effects.push(Effect::Platform(PlatformEffect::SetAlwaysOnTop(after.always_on_top)));
        }
        if after.show_in_taskbar != self.show_in_taskbar {
            effects.push(Effect::Platform(PlatformEffect::SetShowInTaskbar(after.show_in_taskbar)));
        }
        effects
    }
}

impl AppState {
    fn replace_settings(&mut self, settings: Settings) {
        self.groups = settings.session_groups.clone();
        let gateway = gateway_key(&self.settings);
        self.settings = settings;
        self.follow_gateway(gateway);
        self.take_view_sizes();
    }

    /// The tab for an entry, carrying the title its host last reported over its socket.
    fn tab_for(&self, entry: &DesktopSessionEntry) -> TabItem {
        let mut tab = TabItem::from_entry(entry);
        if !entry.hibernated
            && let Some(title) = self.live_titles.get(&entry.host_id)
        {
            tab.title = title.clone();
        }
        if !entry.hibernated && self.exited_tabs.contains(&entry.host_id) {
            tab.exited = true;
        }
        tab
    }

    pub fn set_status(&mut self, message: impl Into<String>) {
        self.status_message = Some(message.into());
        self.status_generation += 1;
    }

    /// `TerminalView`: a shell naming itself by its exe path says nothing once the host was given a title.
    fn set_live_title(&mut self, host_id: &str, title: &str) {
        if is_exe_path(title) && self.session(host_id).is_some_and(|s| !s.title.trim().is_empty()) {
            return;
        }
        let title = strip_title_marks(title);
        let title = title.as_str();
        if title.is_empty() {
            self.live_titles.remove(host_id);
        } else {
            self.live_titles.insert(host_id.to_string(), title.to_string());
        }
        let fresh = match (self.session(host_id), self.deck.find_by_host(host_id)) {
            (Some(entry), _) => self.tab_for(entry),
            (None, Some(tab)) if !title.is_empty() => TabItem { title: title.to_string(), ..tab.clone() },
            _ => return,
        };
        if self.deck.find_by_host(host_id).is_some_and(|t| *t != fresh) {
            self.deck.replace_host(host_id, fresh, |h| h);
        }
    }

    fn set_tab_exited(&mut self, host_id: &str) {
        if self.session(host_id).is_none() && self.deck.find_by_host(host_id).is_none() {
            return;
        }
        self.exited_tabs.insert(host_id.to_string());
        let fresh = match (self.session(host_id), self.deck.find_by_host(host_id)) {
            (Some(entry), _) => self.tab_for(entry),
            (None, Some(tab)) => TabItem { exited: true, ..tab.clone() },
            _ => return,
        };
        if self.deck.find_by_host(host_id).is_some_and(|t| *t != fresh) {
            self.deck.replace_host(host_id, fresh, |h| h);
        }
    }

    fn sync_tabs(&mut self) {
        let gone = |state: &Self, id: &String| state.session(id).is_none() && state.deck.find_by_host(id).is_none();
        let known: Vec<String> = self
            .live_titles
            .keys()
            .filter(|id| gone(self, id) || self.session(id).is_some_and(|s| s.hibernated))
            .cloned()
            .collect();
        for id in known {
            self.live_titles.remove(&id);
        }
        let ended: Vec<String> = self
            .exited_tabs
            .iter()
            .filter(|id| gone(self, id) || self.session(id).is_some_and(|s| s.hibernated && !s.host_exited))
            .cloned()
            .collect();
        for id in ended {
            self.exited_tabs.remove(&id);
        }
        let held: Vec<String> = self.deck.all_tabs().map(|t| t.host_id.clone()).collect();
        for id in held {
            if let Some(entry) = self.session(&id) {
                let fresh = self.tab_for(entry);
                if self.deck.find_by_host(&id) != Some(&fresh) {
                    self.deck.replace_host(&id, fresh, |h| h);
                }
            }
        }
        let joining: Vec<TabItem> = self
            .sessions
            .iter()
            .filter(|s| !s.host_exited && !s.is_background_agent)
            .filter(|s| self.deck.find_by_host(&s.host_id).is_none() && !self.deck.is_closed(&s.host_id))
            .map(|s| self.tab_for(s))
            .collect();
        for tab in joining {
            self.deck.add(tab, false);
        }
        self.check_flyout();
    }

    fn replace_host(&mut self, old_host_id: &str, new_host_id: &str, host: Option<DesktopSessionEntry>) {
        self.waking.remove(old_host_id);
        self.waking.remove(new_host_id);
        self.wake_failures.remove(old_host_id);
        self.wake_failures.remove(new_host_id);
        let tab = match &host {
            Some(entry) => TabItem::from_entry(entry),
            None => {
                let mut tab = self.deck.find_by_host(old_host_id).cloned().unwrap_or_default();
                tab.host_id = new_host_id.to_string();
                tab.exited = false;
                tab.hibernated = false;
                tab
            }
        };
        if let Some(entry) = host {
            match self.sessions.iter_mut().find(|s| s.host_id == old_host_id || s.host_id == new_host_id) {
                Some(slot) => *slot = entry,
                None => self.sessions.push(entry),
            }
        }
        self.deck.replace_host(old_host_id, tab, |h| h);
    }

    fn check_flyout(&mut self) {
        if let Some(i) = self.active_flyout
            && !self.deck.group(i).is_some_and(|g| g.is_unpinned())
        {
            self.active_flyout = None;
        }
    }

    /// `None` until the daemon's layout has been read: one saved from the empty deck before it would replace it.
    fn persist_layout(&self) -> Option<Effect> {
        self.has_snapshot.then(|| Effect::Daemon(DaemonRequest::PutLayout(self.layout())))
    }

    fn deck_changed(&mut self, changed: bool) -> Vec<Effect> {
        self.check_flyout();
        let mut effects: Vec<Effect> = if changed { self.persist_layout().into_iter().collect() } else { Vec::new() };
        effects.extend(self.mark_shown_read());
        effects
    }

    /// The front tab of every pinned column, and of the slide-out while it is open.
    pub fn shown_hosts(&self) -> Vec<&str> {
        let mut shown: Vec<&str> = self.deck.pinned().into_iter().filter_map(|(_, g)| g.active_id()).collect();
        if let Some(id) = self.active_flyout.and_then(|i| self.deck.group(i)).and_then(|g| g.active_id()) {
            shown.push(id);
        }
        shown
    }

    /// `SessionsWindow.MarkShownRead`: a session whose tab is in front in a visible window is being looked at.
    pub fn mark_shown_read(&mut self) -> Vec<Effect> {
        if !self.window_visible {
            return Vec::new();
        }
        let unread: Vec<String> = self
            .shown_hosts()
            .into_iter()
            .filter_map(|id| self.session(id))
            .filter(|s| s.is_unread && !s.session_id.is_empty())
            .map(|s| s.session_id.clone())
            .collect();
        let mut effects = Vec::new();
        for session_id in unread {
            if self.sessions.iter().any(|s| s.session_id == session_id && s.is_unread) {
                effects.extend(self.mark_read(&session_id));
            }
        }
        effects
    }

    /// `SessionsWindow.ReattachHosts`: the first deck this install shows gets a PR column, once.
    fn introduce_pr_pane(&mut self) -> Vec<Effect> {
        if self.settings.pr_pane_introduced {
            return Vec::new();
        }
        self.deck.introduce_pr_pane();
        let mut effects = self.patch(SettingsPatch { pr_pane_introduced: Some(true), ..SettingsPatch::default() });
        effects.extend(self.persist_layout());
        effects
    }

    fn drop_session(&mut self, host_id: &str, request: DaemonRequest) -> Vec<Effect> {
        let closed = self.deck.close(host_id).is_some();
        self.sessions.retain(|s| s.host_id != host_id);
        self.live_titles.remove(host_id);
        self.exited_tabs.remove(host_id);
        self.ending.insert(host_id.to_string());
        let mut effects = vec![Effect::Daemon(request)];
        effects.extend(self.deck_changed(closed));
        effects
    }

    fn mark_read(&mut self, session_id: &str) -> Vec<Effect> {
        if session_id.is_empty() {
            return Vec::new();
        }
        for s in self.sessions.iter_mut().filter(|s| s.session_id == session_id) {
            s.is_unread = false;
        }
        vec![Effect::Daemon(DaemonRequest::MarkRead(session_id.to_string()))]
    }

    fn patch(&mut self, patch: SettingsPatch) -> Vec<Effect> {
        let mut effects = Vec::new();
        if let Some(v) = patch.always_on_top {
            effects.push(Effect::Platform(PlatformEffect::SetAlwaysOnTop(v)));
        }
        if let Some(v) = patch.show_in_taskbar {
            effects.push(Effect::Platform(PlatformEffect::SetShowInTaskbar(v)));
        }
        if let Some(v) = patch.run_on_login {
            effects.push(Effect::Platform(PlatformEffect::SetRunOnLogin(v)));
        }
        if let Some(theme) = &patch.theme {
            effects.push(Effect::Platform(PlatformEffect::ApplyTheme { dark: crate::theme::is_dark_theme(theme) }));
        }
        let gateway = gateway_key(&self.settings);
        apply_settings_patch(&mut self.settings, &patch);
        self.follow_gateway(gateway);
        self.take_view_sizes();
        effects.push(Effect::Daemon(DaemonRequest::PatchSettings(Box::new(patch))));
        effects
    }

    pub fn handle(&mut self, cmd: AppCommand) -> Vec<Effect> {
        use AppCommand as C;
        use DaemonRequest as D;
        let daemon = |r: DaemonRequest| vec![Effect::Daemon(r)];
        match cmd {
            C::OpenSession(host_id) => self.open_session(&host_id, true),
            C::BrowseSession(host_id) => self.open_session(&host_id, false),
            C::StartSession(req) => daemon(D::StartSession(req)),
            C::RestartSession(host_id) => daemon(D::RestartSession { host_id, force: false }),
            C::HibernateSession(host_id) => daemon(D::HibernateSession(host_id)),
            C::WakeSession { host_id, prompt } => {
                if !self.waking.insert(host_id.clone()) {
                    return Vec::new();
                }
                daemon(D::WakeSession { host_id, prompt: prompt.unwrap_or_default() })
            }
            C::RenameHibernatedSession { host_id, name } => daemon(D::RenameHibernatedSession { host_id, name }),
            C::HibernateIdle => daemon(D::HibernateIdle),
            C::EndSession(host_id) => {
                let already_exited = self.session(&host_id).is_some_and(|s| s.host_exited)
                    || self.deck.find_by_host(&host_id).is_some_and(|t| t.exited);
                let request = if already_exited { D::RemoveSession(host_id.clone()) } else { D::EndSession(host_id.clone()) };
                self.drop_session(&host_id, request)
            }
            C::RemoveSession(host_id) => self.drop_session(&host_id, D::RemoveSession(host_id.clone())),
            C::AdoptExternal(session_id, chat) => {
                daemon(D::Adopt(AdoptRequest { session_id, chat, ..AdoptRequest::default() }))
            }
            C::SpawnMcpAuth(host_id, server) => daemon(D::McpAuth(McpAuthRequest { host_id, server })),
            C::MarkRead(session_id) => self.mark_read(&session_id),
            C::MarkAllRead => {
                for s in self.sessions.iter_mut().filter(|s| s.state == "Completed" || s.state == "Hibernated") {
                    s.is_unread = false;
                }
                daemon(D::MarkAllRead)
            }

            C::UpdateGroups(groups) => {
                self.groups = groups.clone();
                self.settings.session_groups = groups.clone();
                self.overlay = ActiveOverlay::None;
                daemon(D::PutGroups(groups))
            }
            C::OpenNewGroupPrompt(initial_member) => {
                self.overlay = ActiveOverlay::GroupPrompt(GroupPrompt::New { initial_member });
                Vec::new()
            }
            C::OpenRenameGroupPrompt(current) => {
                self.overlay = ActiveOverlay::GroupPrompt(GroupPrompt::Rename { current });
                Vec::new()
            }
            C::SetRowOrder(order) => {
                if order != ROW_ORDER_STATE && order != ROW_ORDER_NAME {
                    return Vec::new();
                }
                self.patch(SettingsPatch { row_order: Some(order), ..SettingsPatch::default() })
            }
            C::UpdateColumns { visible, order, width } => self.patch(SettingsPatch {
                column_visible: Some(visible),
                column_order: Some(order),
                column_width: Some(width),
                ..SettingsPatch::default()
            }),
            C::SetZoom(zoom) => {
                let zoom = clamp_zoom(zoom);
                self.patch(SettingsPatch { zoom: Some(f64::from(zoom)), ..SettingsPatch::default() })
            }
            C::SetChatZoom(zoom) => {
                let zoom = f64::from(clamp_chat_zoom(zoom));
                if zoom == self.settings.chat_zoom {
                    self.chat_zoom = zoom as f32;
                    return Vec::new();
                }
                self.patch(SettingsPatch { chat_zoom: Some(zoom), ..SettingsPatch::default() })
            }
            C::ResetZoom => self.patch(SettingsPatch {
                zoom: Some(1.0),
                chat_zoom: Some(1.0),
                terminal_font_size: Some(Settings::default().terminal_font_size),
                ..SettingsPatch::default()
            }),
            C::SetSidebarWidth(width) => {
                let width = f64::from(sidebar_width_of(f64::from(width)));
                if width == self.settings.sidebar_width {
                    self.sidebar_width = width as f32;
                    return Vec::new();
                }
                self.patch(SettingsPatch { sidebar_width: Some(width), ..SettingsPatch::default() })
            }
            C::SetChatColumnWidth(width) => {
                let width = width.filter(|w| w.is_finite()).map(|w| f64::from(crate::views::chat::clamp_column_width(w)));
                if width == self.settings.chat_column_width {
                    self.chat_column_width = width.map(|w| w as f32);
                    return Vec::new();
                }
                self.patch(SettingsPatch { chat_column_width: Some(width), ..SettingsPatch::default() })
            }
            C::StepTerminalFont(step) => {
                let current = self.settings.terminal_font_size;
                let base = if current.is_finite() && current > 0.0 { current } else { Settings::default().terminal_font_size };
                let next = (base.round() + f64::from(step.signum())).clamp(MIN_TERMINAL_FONT, MAX_TERMINAL_FONT);
                if step == 0 || next == current {
                    return Vec::new();
                }
                self.patch(SettingsPatch { terminal_font_size: Some(next), ..SettingsPatch::default() })
            }
            C::ListKey(key) => {
                let mut effects = vec![Effect::Platform(PlatformEffect::ShowWindow)];
                if let Some(host_id) = self.list_target(key) {
                    effects.extend(self.open_session(&host_id, true));
                }
                effects
            }

            C::ActivateTab(host_id) => {
                self.focus_request += 1;
                self.sidebar_reveal += 1;
                let changed = self.deck.activate(&host_id);
                let mut effects = self.deck_changed(changed);
                if let Some(sid) = self.session(&host_id).filter(|s| s.is_unread).map(|s| s.session_id.clone()) {
                    effects.extend(self.mark_read(&sid));
                }
                effects
            }
            C::CloseTab(host_id) => {
                let changed = self.deck.close(&host_id).is_some();
                self.deck_changed(changed)
            }
            C::CloseOtherTabs(host_id) => {
                if self.deck.find_by_host(&host_id).is_none() {
                    return Vec::new();
                }
                let others: Vec<String> =
                    self.deck.all_tabs().map(|t| t.host_id.clone()).filter(|id| *id != host_id).collect();
                for id in &others {
                    self.deck.close(id);
                }
                self.deck.activate(&host_id);
                self.deck_changed(!others.is_empty())
            }
            C::CloseAllTabs => {
                let ids: Vec<String> = self.deck.all_tabs().map(|t| t.host_id.clone()).collect();
                for id in &ids {
                    self.deck.close(id);
                }
                self.deck_changed(!ids.is_empty())
            }
            C::SplitTabRight(host_id) => {
                let Some(gi) = self.deck.group_of(&host_id) else { return Vec::new() };
                let changed = self.deck.split_at(&host_id, gi + 1, gi);
                self.deck_changed(changed)
            }
            C::MoveTab { host_id, group_idx, index } => {
                let changed = self.deck.move_to(&host_id, group_idx, index);
                self.deck_changed(changed)
            }
            C::DropTab { host_id, pinned_group, side } => {
                let changed = self.deck.drop_tab(&host_id, pinned_group, side);
                self.deck_changed(changed)
            }
            C::DropSpacer { group_idx, pinned_group, side } => {
                let changed = self.deck.drop_spacer(group_idx, pinned_group, side);
                self.deck_changed(changed)
            }
            C::AddSpacer { at } => {
                self.deck.add_spacer(at);
                self.deck_changed(true)
            }
            C::RemoveSpacer(gi) => {
                let changed = self.deck.remove_spacer(gi);
                self.deck_changed(changed)
            }
            C::AddPrPane { at } => {
                let changed = self.deck.add_pr_pane(at).is_some();
                self.deck_changed(changed)
            }
            C::RemovePrPane => {
                let changed = self.deck.remove_pr_pane();
                self.deck_changed(changed)
            }
            C::PinGroup(gi) => {
                let changed = self.deck.pin(gi);
                if self.active_flyout == Some(gi) {
                    self.active_flyout = None;
                }
                self.deck_changed(changed)
            }
            C::UnpinGroup(gi) => {
                let changed = self.deck.unpin(gi);
                self.deck_changed(changed)
            }
            C::OpenFlyout(target) => {
                self.active_flyout = target.filter(|&i| self.deck.group(i).is_some_and(|g| g.is_unpinned()));
                if self.active_flyout.is_none() {
                    self.deck.focus_pinned();
                }
                self.mark_shown_read()
            }
            C::ApplyFractions(fractions) => {
                self.deck.apply_pinned_fractions(&fractions);
                self.deck_changed(true)
            }
            C::CycleTab(delta) => {
                let Some(id) = self.deck.cycle_target(delta as isize).map(|t| t.host_id.clone()) else {
                    return Vec::new();
                };
                self.handle(C::ActivateTab(id))
            }
            C::CloseActiveTab => match self.active_host_id().map(str::to_string) {
                Some(id) => self.handle(C::CloseTab(id)),
                None => Vec::new(),
            },
            C::SetTabTitle { host_id, title } => {
                self.set_live_title(&host_id, &title);
                Vec::new()
            }
            C::SetTabExited(host_id) => {
                self.set_tab_exited(&host_id);
                Vec::new()
            }
            C::SetWindowVisible(visible) => {
                self.window_visible = visible;
                self.mark_shown_read()
            }
            C::ClearStatus(generation) => {
                if generation == self.status_generation {
                    self.status_message = None;
                }
                Vec::new()
            }

            C::RefreshPrs => daemon(D::RefreshPrs),
            C::TogglePrSection(name) => daemon(D::TogglePrSection(name)),
            C::TogglePrSeries(key) => daemon(D::TogglePrSeries(key)),
            C::FocusSessionById(session_id) => {
                if let Some(host_id) =
                    self.session_by_session_id(&session_id).filter(|s| !s.host_exited).map(|s| s.host_id.clone())
                {
                    return self.open_session(&host_id, true);
                }
                if self.external.iter().any(|e| e.session_id == session_id) {
                    return vec![
                        Effect::Platform(PlatformEffect::AllowDaemonForeground),
                        Effect::Daemon(D::FocusExternal(session_id)),
                    ];
                }
                Vec::new()
            }

            C::OpenSettings => {
                if self.overlay != ActiveOverlay::Settings {
                    self.settings_notice = None;
                    self.pair_code = None;
                }
                self.overlay = ActiveOverlay::Settings;
                vec![Effect::Platform(PlatformEffect::ShowWindow), Effect::Daemon(D::ListDevices)]
            }
            C::CloseOverlay => {
                self.overlay = ActiveOverlay::None;
                self.pair_code = None;
                self.settings_notice = None;
                Vec::new()
            }
            C::PatchSettings(patch) => self.patch(*patch),
            C::IssuePairCode => daemon(D::IssuePairCode),
            C::ExpirePairCode(code) => {
                if self.pair_code.as_ref().is_some_and(|p| p.code == code) {
                    self.pair_code = None;
                }
                Vec::new()
            }
            C::RevokeDevice(id) => {
                if let Some(at) = self.devices.iter().position(|d| d.id == id) {
                    let device = self.devices.remove(at);
                    self.revoking.insert(id.clone(), (at, device));
                }
                daemon(D::RevokeDevice(id))
            }
            C::AllowFirewall(port) => daemon(D::AllowFirewall(port)),
            C::OpenLink(uri) => vec![Effect::Platform(PlatformEffect::AllowOpenLinkForeground), Effect::Daemon(D::OpenLink(uri))],
            C::CopyText(text) => vec![Effect::Platform(PlatformEffect::CopyText(text))],
            C::ToggleAlwaysOnTop => {
                let next = !self.settings.always_on_top;
                self.patch(SettingsPatch { always_on_top: Some(next), ..SettingsPatch::default() })
            }
            C::CheckUpdates => vec![Effect::Platform(PlatformEffect::CheckUpdates)],
            C::ApplyUpdate if self.update_ready_tag.is_some() => vec![Effect::Platform(PlatformEffect::ApplyUpdate)],
            C::ApplyUpdate => Vec::new(),
            C::Quit => vec![Effect::Platform(PlatformEffect::Quit)],
        }
    }

    /// `take_focus` hands the front pane the keyboard, as a click does; stepping through the list keeps it there.
    fn open_session(&mut self, host_id: &str, take_focus: bool) -> Vec<Effect> {
        self.sidebar_reveal += 1;
        if take_focus {
            self.focus_request += 1;
        }
        let Some(entry) = self.session(host_id).cloned() else {
            if self.deck.activate(host_id) {
                return self.deck_changed(true);
            }
            return Vec::new();
        };
        if !self.deck.activate(host_id) {
            let tab = self.tab_for(&entry);
            self.deck.add(tab, true);
        }
        self.active_flyout = self.deck.group_of(host_id).filter(|&gi| self.deck.groups()[gi].is_unpinned());
        let mut effects = self.deck_changed(true);
        if let Some(session_id) = self.session(host_id).filter(|s| s.is_unread).map(|s| s.session_id.clone()) {
            effects.extend(self.mark_read(&session_id));
        }
        effects
    }

    fn list_target(&self, key: ListNavKey) -> Option<String> {
        let ordered: Vec<&DesktopSessionEntry> =
            self.sorted_sessions().into_iter().filter(|r| !r.is_background_agent).collect();
        let front = self.active_host_id().unwrap_or_default();
        let current = ordered.iter().position(|r| r.host_id == front);
        let unread: Vec<bool> = ordered.iter().map(|r| r.is_unread).collect();
        let target = match key {
            ListNavKey::PrevRow => list_step(ordered.len(), current, -1),
            ListNavKey::NextRow => list_step(ordered.len(), current, 1),
            ListNavKey::PrevUnread => next_unread(&unread, current, -1),
            ListNavKey::NextUnread => next_unread(&unread, current, 1),
        }?;
        (Some(target) != current).then(|| ordered[target].host_id.clone())
    }
}

pub fn clamp_zoom(zoom: f32) -> f32 {
    if zoom.is_finite() { zoom.clamp(MIN_ZOOM, MAX_ZOOM) } else { 1.0 }
}

pub fn sidebar_width_of(width: f64) -> f32 {
    if width.is_finite() && width > 0.0 {
        (width as f32).clamp(SIDEBAR_RANGE.start, SIDEBAR_RANGE.end)
    } else {
        DEFAULT_SIDEBAR_WIDTH
    }
}

pub fn clamp_chat_zoom(zoom: f32) -> f32 {
    if zoom.is_finite() { zoom.clamp(MIN_CHAT_ZOOM, MAX_CHAT_ZOOM) } else { 1.0 }
}

pub const ZOOM_STEP: f32 = 0.1;

pub fn wheel_step(zoom: f32, delta_y: f32, clamp: impl Fn(f32) -> f32) -> Option<f32> {
    if delta_y == 0.0 || !delta_y.is_finite() {
        return None;
    }
    let step = if delta_y > 0.0 { ZOOM_STEP } else { -ZOOM_STEP };
    let next = (clamp(zoom + step) * 100.0).round() / 100.0;
    ((next - zoom).abs() > f32::EPSILON).then_some(next)
}

pub fn list_step(count: usize, current: Option<usize>, delta: i32) -> Option<usize> {
    if count == 0 || delta == 0 {
        return None;
    }
    match current.filter(|&at| at < count) {
        None => Some(if delta > 0 { 0 } else { count - 1 }),
        Some(at) => Some((at as i64 + i64::from(delta)).clamp(0, count as i64 - 1) as usize),
    }
}

pub fn next_unread(unread: &[bool], current: Option<usize>, direction: i32) -> Option<usize> {
    let count = unread.len() as i64;
    if count == 0 || direction == 0 {
        return None;
    }
    let step: i64 = if direction > 0 { 1 } else { -1 };
    let start = match current {
        Some(at) if (at as i64) < count => at as i64,
        _ if step > 0 => -1,
        _ => count,
    };
    let mut index = start + step;
    while (0..count).contains(&index) {
        if unread[index as usize] {
            return Some(index as usize);
        }
        index += step;
    }
    let end = if step > 0 { count - 1 } else { 0 };
    (end != start).then_some(end as usize)
}

pub fn apply_settings_patch(s: &mut Settings, p: &SettingsPatch) {
    fn set<T: Clone>(target: &mut T, value: &Option<T>) {
        if let Some(v) = value {
            *target = v.clone();
        }
    }
    set(&mut s.theme, &p.theme);
    set(&mut s.always_on_top, &p.always_on_top);
    set(&mut s.window_width, &p.window_width);
    set(&mut s.window_height, &p.window_height);
    set(&mut s.window_left, &p.window_left);
    set(&mut s.window_top, &p.window_top);
    set(&mut s.window_maximized, &p.window_maximized);
    set(&mut s.zoom, &p.zoom);
    set(&mut s.sidebar_width, &p.sidebar_width);
    set(&mut s.chat_zoom, &p.chat_zoom);
    set(&mut s.chat_column_width, &p.chat_column_width);
    set(&mut s.show_in_taskbar, &p.show_in_taskbar);
    set(&mut s.terminal_font, &p.terminal_font);
    set(&mut s.terminal_font_size, &p.terminal_font_size);
    set(&mut s.terminal_scheme, &p.terminal_scheme);
    set(&mut s.auto_restart_on_update, &p.auto_restart_on_update);
    set(&mut s.hibernate_idle_hours, &p.hibernate_idle_hours);
    set(&mut s.row_order, &p.row_order);
    set(&mut s.resume_flags, &p.resume_flags);
    set(&mut s.codex_flags, &p.codex_flags);
    set(&mut s.run_on_login, &p.run_on_login);
    set(&mut s.column_visible, &p.column_visible);
    set(&mut s.column_order, &p.column_order);
    set(&mut s.column_width, &p.column_width);
    set(&mut s.pr_repo_roots, &p.pr_repo_roots);
    set(&mut s.recent_folders, &p.recent_folders);
    set(&mut s.pr_pane_introduced, &p.pr_pane_introduced);
    set(&mut s.pr_expanded_series, &p.pr_expanded_series);
    set(&mut s.pr_collapsed_sections, &p.pr_collapsed_sections);
    if let Some(g) = &p.gateway {
        set(&mut s.gateway.enabled, &g.enabled);
        set(&mut s.gateway.port, &g.port);
        if let Some(r) = &g.relay {
            let relay = &mut s.gateway.relay;
            set(&mut relay.enabled, &r.enabled);
            set(&mut relay.ssh_host, &r.ssh_host);
            set(&mut relay.ssh_port, &r.ssh_port);
            set(&mut relay.ssh_user, &r.ssh_user);
            set(&mut relay.remote_port, &r.remote_port);
            set(&mut relay.public_url, &r.public_url);
            set(&mut relay.key, &r.key);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sd_protocol::{DeckColumn, DesktopSessionsPayload, GatewayPatch};

    fn entry(host: &str, session: &str, name: &str) -> DesktopSessionEntry {
        DesktopSessionEntry {
            host_id: host.into(),
            session_id: session.into(),
            name: name.into(),
            provider: "Claude".into(),
            kind: "chat".into(),
            state: "Working".into(),
            port: 4100,
            token: format!("tok-{host}"),
            group_order: 100,
            ..Default::default()
        }
    }

    fn state_with(sessions: Vec<DesktopSessionEntry>) -> AppState {
        let mut state = AppState::default();
        state.apply_snapshot(DesktopSnapshot { sessions, ..Default::default() });
        state
    }

    fn layouts(effects: &[Effect]) -> usize {
        effects.iter().filter(|e| matches!(e, Effect::Daemon(DaemonRequest::PutLayout(_)))).count()
    }

    #[test]
    fn a_tab_item_is_a_host_ref_and_a_deck_tab() {
        let mut e = entry("h1", "s1", "alpha");
        e.title = "Alpha title".into();
        let tab = TabItem::from_entry(&e);
        assert_eq!(HostRef::host_id(&tab), "h1");
        assert_eq!(HostRef::session_id(&tab), "s1");
        assert_eq!(DeckTab::host(&tab), &tab);
        assert_eq!(tab.title, "Alpha title");
        assert!(tab.is_chat());
        assert_eq!((tab.port, tab.token.as_str()), (4100, "tok-h1"));

        let mut deck: DeckModel<TabItem> = DeckModel::new();
        deck.add(tab.clone(), true);
        let layout = deck.snapshot(|h| h.session_id.clone(), |_| true);
        assert_eq!(layout.columns[0].hosts, vec!["h1"]);
        assert_eq!(layout.columns[0].sessions, vec!["s1"]);

        let mut renamed = tab.clone();
        renamed.host_id = "h2".into();
        let mut restored: DeckModel<TabItem> = DeckModel::new();
        restored.restore(&layout, &[renamed], |h| h);
        assert_eq!(restored.groups()[0].active_id(), Some("h2"), "a slot is found again by its session");
    }

    #[test]
    fn sessions_are_found_by_host_and_by_session_preferring_the_live_host() {
        let mut old = entry("h-old", "s1", "alpha");
        old.host_exited = true;
        let state = state_with(vec![old, entry("h-new", "s1", "alpha"), entry("h2", "s2", "beta")]);
        assert_eq!(state.session("h2").map(|s| s.name.as_str()), Some("beta"));
        assert!(state.session("nope").is_none());
        assert_eq!(state.session_by_session_id("s1").map(|s| s.host_id.as_str()), Some("h-new"));
        assert!(state.session_by_session_id("").is_none());
    }

    #[test]
    fn unread_counts_skip_background_agents_and_mark_read_is_optimistic() {
        let mut a = entry("h1", "s1", "a");
        a.is_unread = true;
        let mut b = entry("h2", "s2", "b");
        b.is_unread = true;
        b.is_background_agent = true;
        let mut c = entry("h3", "s3", "c");
        c.is_unread = true;
        c.state = "Completed".into();
        let mut state = state_with(vec![a, b, c]);
        assert_eq!(state.unread_count(), 2);

        let effects = state.handle(AppCommand::MarkRead("s1".into()));
        assert_eq!(effects, vec![Effect::Daemon(DaemonRequest::MarkRead("s1".into()))]);
        assert_eq!(state.unread_count(), 1);

        let effects = state.handle(AppCommand::MarkAllRead);
        assert_eq!(effects, vec![Effect::Daemon(DaemonRequest::MarkAllRead)]);
        assert_eq!(state.unread_count(), 0);
    }

    #[test]
    fn rows_sort_by_group_then_state_band_or_ended_last_then_name() {
        let mut a = entry("h1", "s1", "zeta");
        a.sort_priority = 0;
        let mut b = entry("h2", "s2", "Alpha");
        b.sort_priority = 2;
        b.host_exited = true;
        let mut c = entry("h3", "s3", "beta");
        c.sort_priority = 2;
        let mut d = entry("h4", "s4", "gamma");
        d.group = "Work".into();
        d.group_order = 0;
        let mut state = state_with(vec![a, b, c, d]);
        state.groups = vec![
            SessionGroup { name: "Work".into(), ..Default::default() },
            SessionGroup { name: "Empty".into(), collapsed: true, ..Default::default() },
        ];
        let names = |s: &AppState| s.sorted_sessions().iter().map(|r| r.name.clone()).collect::<Vec<_>>();
        assert_eq!(names(&state), vec!["gamma", "zeta", "Alpha", "beta"]);

        state.handle(AppCommand::SetRowOrder("Name".into()));
        assert_eq!(names(&state), vec!["gamma", "beta", "zeta", "Alpha"]);

        let sections = state.sidebar_sections();
        let shape: Vec<(&str, bool, usize)> = sections.iter().map(|s| (s.name, s.collapsed, s.rows.len())).collect();
        assert_eq!(shape, vec![("Work", false, 1), ("", false, 3), ("Empty", true, 0)]);
    }

    #[test]
    fn row_order_accepts_only_the_two_known_orders() {
        let mut state = AppState::default();
        assert!(state.handle(AppCommand::SetRowOrder("Bogus".into())).is_empty());
        let effects = state.handle(AppCommand::SetRowOrder("Name".into()));
        assert_eq!(state.settings.row_order, "Name");
        assert!(matches!(&effects[..], [Effect::Daemon(DaemonRequest::PatchSettings(p))] if p.row_order.as_deref() == Some("Name")));
    }

    #[test]
    fn a_snapshot_restores_the_deck_and_new_hosts_join_without_taking_the_front() {
        let layout = DeckLayout {
            columns: vec![DeckColumn {
                hosts: vec!["h1".into(), "h2".into()],
                sessions: vec!["s1".into(), "s2".into()],
                active: "h2".into(),
                fraction: 1.0,
                ..Default::default()
            }],
            ..Default::default()
        };
        let mut state = AppState::default();
        state.apply_snapshot(DesktopSnapshot {
            sessions: vec![entry("h1", "s1", "a"), entry("h2", "s2", "b")],
            deck: layout,
            ..Default::default()
        });
        assert_eq!(state.active_host_id(), Some("h2"));

        let mut renamed = entry("h1", "s1", "a");
        renamed.title = "Renamed".into();
        state.apply_event(DesktopEvent::Sessions(DesktopSessionsPayload {
            sessions: vec![renamed, entry("h2", "s2", "b"), entry("h3", "s3", "c")],
            external: vec![],
            external_count: 0,
        }));
        assert_eq!(state.deck.find_by_host("h1").map(|t| t.title.as_str()), Some("Renamed"));
        assert!(state.deck.find_by_host("h3").is_some());
        assert_eq!(state.active_host_id(), Some("h2"));
    }

    #[test]
    fn a_replaced_host_keeps_its_tab_place() {
        let mut state = state_with(vec![entry("h1", "s1", "a"), entry("h2", "s2", "b")]);
        state.handle(AppCommand::ActivateTab("h1".into()));
        state.apply_event(DesktopEvent::HostReplaced {
            old_host_id: "h1".into(),
            new_host_id: "h9".into(),
            host: Some(entry("h9", "s1", "a")),
        });
        assert_eq!(state.active_host_id(), Some("h9"));
        assert!(state.deck.find_by_host("h1").is_none());
        assert!(state.session("h9").is_some());
        assert!(state.session("h1").is_none());
    }

    #[test]
    fn opening_a_session_brings_its_tab_forward_marks_it_read_and_persists() {
        let mut b = entry("h2", "s2", "b");
        b.is_unread = true;
        let mut state = state_with(vec![entry("h1", "s1", "a"), b]);
        state.handle(AppCommand::CloseTab("h2".into()));
        assert!(state.deck.find_by_host("h2").is_none());

        let effects = state.handle(AppCommand::OpenSession("h2".into()));
        assert_eq!(state.active_host_id(), Some("h2"));
        assert_eq!(layouts(&effects), 1);
        assert!(effects.contains(&Effect::Daemon(DaemonRequest::MarkRead("s2".into()))));
        assert_eq!(state.unread_count(), 0);
        assert!(state.handle(AppCommand::OpenSession("missing".into())).is_empty());
    }

    #[test]
    fn deck_commands_change_the_model_and_ask_to_save_the_layout() {
        let mut state = state_with(vec![entry("h1", "s1", "a"), entry("h2", "s2", "b"), entry("h3", "s3", "c")]);
        assert_eq!(state.deck.groups().len(), 1);

        let effects = state.handle(AppCommand::SplitTabRight("h3".into()));
        assert_eq!(layouts(&effects), 1);
        assert_eq!(state.deck.groups().len(), 2);
        assert_eq!(state.deck.group_of("h3"), Some(1));

        state.handle(AppCommand::ActivateTab("h1".into()));
        state.handle(AppCommand::CycleTab(1));
        assert_eq!(state.active_host_id(), Some("h2"));

        state.handle(AppCommand::CloseOtherTabs("h2".into()));
        assert_eq!(state.deck.groups()[0].tabs().len(), 1);

        state.handle(AppCommand::CloseActiveTab);
        assert!(state.deck.find_by_host("h2").is_none());

        state.handle(AppCommand::AddPrPane { at: 0 });
        assert_eq!(state.deck.pr_pane(), Some(0));
        assert!(state.visibility(true, true).has_pr_pane);
        assert!(state.handle(AppCommand::AddPrPane { at: 0 }).is_empty(), "only one PR column");
        state.handle(AppCommand::RemovePrPane);
        assert_eq!(state.deck.pr_pane(), None);

        let layout = state.layout();
        assert_eq!(layout.closed_hosts.len(), 3, "closed tabs of live hosts are remembered, from every column");
    }

    #[test]
    fn a_flyout_opens_only_on_an_unpinned_column_and_closes_when_it_is_pinned() {
        let mut state = state_with(vec![entry("h1", "s1", "a"), entry("h2", "s2", "b")]);
        state.handle(AppCommand::SplitTabRight("h2".into()));
        state.handle(AppCommand::OpenFlyout(Some(1)));
        assert_eq!(state.active_flyout, None);

        state.handle(AppCommand::UnpinGroup(1));
        state.handle(AppCommand::OpenFlyout(Some(1)));
        assert_eq!(state.active_flyout, Some(1));

        state.handle(AppCommand::PinGroup(1));
        assert_eq!(state.active_flyout, None);
    }

    #[test]
    fn list_keys_step_through_rows_and_jump_to_unread_from_the_front_tab() {
        let mut c = entry("h3", "s3", "c");
        c.is_unread = true;
        let mut state = state_with(vec![entry("h1", "s1", "a"), entry("h2", "s2", "b"), c]);
        state.handle(AppCommand::ActivateTab("h1".into()));

        let effects = state.handle(AppCommand::ListKey(ListNavKey::NextRow));
        assert_eq!(effects[0], Effect::Platform(PlatformEffect::ShowWindow));
        assert_eq!(state.active_host_id(), Some("h2"));

        state.handle(AppCommand::ListKey(ListNavKey::NextUnread));
        assert_eq!(state.active_host_id(), Some("h3"));
        assert_eq!(state.unread_count(), 0);

        let effects = state.handle(AppCommand::ListKey(ListNavKey::NextRow));
        assert_eq!(effects, vec![Effect::Platform(PlatformEffect::ShowWindow)], "already at the bottom");
    }

    #[test]
    fn list_navigation_matches_the_csharp_rules() {
        assert_eq!(list_step(0, None, 1), None);
        assert_eq!(list_step(3, None, 1), Some(0));
        assert_eq!(list_step(3, None, -1), Some(2));
        assert_eq!(list_step(3, Some(2), 1), Some(2));
        assert_eq!(list_step(3, Some(1), -1), Some(0));
        assert_eq!(list_step(3, Some(9), 1), Some(0));

        let unread = [false, true, false, false, true];
        assert_eq!(next_unread(&unread, Some(0), 1), Some(1));
        assert_eq!(next_unread(&unread, Some(1), 1), Some(4));
        assert_eq!(next_unread(&unread, Some(4), 1), None);
        assert_eq!(next_unread(&unread, Some(3), -1), Some(1));
        assert_eq!(next_unread(&unread, Some(1), -1), Some(0));
        assert_eq!(next_unread(&unread, Some(0), -1), None);
        assert_eq!(next_unread(&unread, None, 1), Some(1));
        assert_eq!(next_unread(&unread, None, -1), Some(4));
        assert_eq!(next_unread(&[false, false], Some(0), 1), Some(1));
        assert_eq!(next_unread(&[], None, 1), None);
    }

    #[test]
    fn settings_patches_apply_locally_and_raise_platform_effects() {
        let mut state = AppState::default();
        let effects = state.handle(AppCommand::ToggleAlwaysOnTop);
        assert!(state.settings.always_on_top);
        assert_eq!(effects[0], Effect::Platform(PlatformEffect::SetAlwaysOnTop(true)));

        let patch = SettingsPatch {
            theme: Some("Light".into()),
            show_in_taskbar: Some(false),
            gateway: Some(GatewayPatch { port: Some(7500), ..Default::default() }),
            ..Default::default()
        };
        let effects = state.handle(AppCommand::PatchSettings(Box::new(patch.clone())));
        assert!(effects.contains(&Effect::Platform(PlatformEffect::ApplyTheme { dark: false })));
        assert!(effects.contains(&Effect::Platform(PlatformEffect::SetShowInTaskbar(false))));
        assert_eq!(effects.last(), Some(&Effect::Daemon(DaemonRequest::PatchSettings(Box::new(patch)))));
        assert_eq!(state.settings.theme, "Light");
        assert_eq!(state.settings.gateway.port, 7500);
        assert!(state.settings.gateway.enabled, "unset gateway keys stay");

        state.handle(AppCommand::SetZoom(9.0));
        assert_eq!(state.zoom, MAX_ZOOM);
        assert_eq!(state.settings.zoom, f64::from(MAX_ZOOM));
    }

    #[test]
    fn settings_from_the_daemon_move_the_window_only_when_they_change() {
        let mut state = AppState::default();
        let same = state.settings.clone();
        assert!(state.apply_inbound(DaemonInbound::Settings(Box::new(same))).is_empty());

        let mut changed = state.settings.clone();
        changed.theme = "Light".into();
        changed.always_on_top = !changed.always_on_top;
        changed.show_in_taskbar = !changed.show_in_taskbar;
        let effects = state.apply_inbound(DaemonInbound::Event(Box::new(DesktopEvent::Settings {
            settings: changed.clone(),
        })));
        assert_eq!(
            effects,
            vec![
                Effect::Platform(PlatformEffect::ApplyTheme { dark: false }),
                Effect::Platform(PlatformEffect::SetAlwaysOnTop(changed.always_on_top)),
                Effect::Platform(PlatformEffect::SetShowInTaskbar(changed.show_in_taskbar)),
            ]
        );
        assert_eq!(state.settings, changed);
    }

    #[test]
    fn groups_and_prompts_round_trip_through_the_overlay() {
        let mut state = AppState::default();
        state.handle(AppCommand::OpenRenameGroupPrompt("Work".into()));
        assert_eq!(state.overlay, ActiveOverlay::GroupPrompt(GroupPrompt::Rename { current: "Work".into() }));
        let groups = vec![SessionGroup { name: "Home".into(), ..Default::default() }];
        let effects = state.handle(AppCommand::UpdateGroups(groups.clone()));
        assert_eq!(effects, vec![Effect::Daemon(DaemonRequest::PutGroups(groups.clone()))]);
        assert_eq!(state.overlay, ActiveOverlay::None);
        assert_eq!(state.settings.session_groups, groups);
    }

    #[test]
    fn focusing_by_session_prefers_a_deck_tab_then_an_external_terminal() {
        let mut state = state_with(vec![entry("h1", "s1", "a")]);
        state.external = vec![ExternalSessionEntry { session_id: "ext".into(), ..Default::default() }];
        state.handle(AppCommand::CloseTab("h1".into()));
        state.handle(AppCommand::FocusSessionById("s1".into()));
        assert_eq!(state.active_host_id(), Some("h1"));

        let effects = state.handle(AppCommand::FocusSessionById("ext".into()));
        assert_eq!(
            effects,
            vec![
                Effect::Platform(PlatformEffect::AllowDaemonForeground),
                Effect::Daemon(DaemonRequest::FocusExternal("ext".into())),
            ]
        );
        assert!(state.handle(AppCommand::FocusSessionById("nobody".into())).is_empty());
    }

    #[test]
    fn opening_a_link_grants_foreground_handoff_before_asking_the_daemon() {
        let mut state = AppState::default();
        let effects = state.handle(AppCommand::OpenLink("https://example.com".into()));
        assert_eq!(
            effects,
            vec![
                Effect::Platform(PlatformEffect::AllowOpenLinkForeground),
                Effect::Daemon(DaemonRequest::OpenLink("https://example.com".into())),
            ]
        );
    }

    #[test]
    fn a_launched_host_opens_at_the_front_before_its_first_scan() {
        let mut state = state_with(vec![entry("h1", "s1", "a")]);
        let effects = state.apply_inbound(DaemonInbound::Launched(HostLaunchResult {
            host_id: "h7".into(),
            port: 4200,
            token: "t".into(),
            kind: "chat".into(),
            provider: "Agy".into(),
        }));
        assert_eq!(layouts(&effects), 1);
        assert_eq!(state.active_host_id(), Some("h7"));
        assert_eq!(state.deck.find_by_host("h7").map(|t| t.port), Some(4200));

        state.apply_inbound(DaemonInbound::Failed { request: "restart".into(), error: "busy".into() });
        assert_eq!(state.status_message.as_deref(), Some("restart: busy"));
        state.apply_inbound(DaemonInbound::Connected(true));
        assert_eq!(state.status_message, None);
    }

    #[test]
    fn a_channel_sink_delivers_commands_in_order() {
        let (tx, rx) = async_channel::unbounded();
        let sink = channel_sink(tx);
        sink(AppCommand::OpenSettings);
        sink(AppCommand::Quit);
        assert_eq!(rx.try_recv(), Ok(AppCommand::OpenSettings));
        assert_eq!(rx.try_recv(), Ok(AppCommand::Quit));
    }

    #[test]
    fn closing_the_flyout_moves_focus_back_to_a_pinned_column() {
        let mut state = state_with(vec![entry("h1", "s1", "a"), entry("h2", "s2", "b")]);
        state.handle(AppCommand::SplitTabRight("h2".into()));
        state.handle(AppCommand::UnpinGroup(1));
        state.handle(AppCommand::OpenSession("h2".into()));
        assert_eq!(state.active_flyout, Some(1));
        assert!(state.deck.focused_group().is_some_and(|g| g.is_unpinned()), "opening the session focused the slide-out");

        state.handle(AppCommand::OpenFlyout(None));
        assert_eq!(state.active_flyout, None);
        assert!(state.deck.focused_group().is_some_and(|g| !g.is_unpinned()), "focus never stays on a hidden column");
        assert_eq!(state.active_host_id(), Some("h1"));
    }

    #[test]
    fn a_new_group_prompt_remembers_the_row_it_was_opened_from() {
        let mut state = AppState::default();
        state.handle(AppCommand::OpenNewGroupPrompt(Some("h1".into())));
        assert_eq!(state.overlay, ActiveOverlay::GroupPrompt(GroupPrompt::New { initial_member: Some("h1".into()) }));
        state.handle(AppCommand::OpenNewGroupPrompt(None));
        assert_eq!(state.overlay, ActiveOverlay::GroupPrompt(GroupPrompt::New { initial_member: None }));
    }

    #[test]
    fn a_title_from_the_host_outlives_the_next_scan_and_empty_restores_the_scanned_one() {
        let mut state = state_with(vec![entry("h1", "s1", "alpha")]);
        assert!(state.handle(AppCommand::SetTabTitle { host_id: "h1".into(), title: "vim notes.md".into() }).is_empty());
        assert_eq!(state.deck.find_by_host("h1").map(|t| t.title.as_str()), Some("vim notes.md"));

        state.apply_event(DesktopEvent::Sessions(DesktopSessionsPayload {
            sessions: vec![entry("h1", "s1", "alpha")],
            external: vec![],
            external_count: 0,
        }));
        assert_eq!(state.deck.find_by_host("h1").map(|t| t.title.as_str()), Some("vim notes.md"));

        state.handle(AppCommand::SetTabTitle { host_id: "h1".into(), title: "  ".into() });
        assert_eq!(state.deck.find_by_host("h1").map(|t| t.title.as_str()), Some("alpha"));
        assert!(state.live_titles.is_empty());

        state.handle(AppCommand::SetTabTitle { host_id: "h1".into(), title: "top".into() });
        state.handle(AppCommand::RemoveSession("h1".into()));
        state.apply_event(DesktopEvent::Sessions(DesktopSessionsPayload::default()));
        assert!(state.live_titles.is_empty(), "titles of hosts that are gone are dropped");
    }

    fn scanned(sessions: Vec<DesktopSessionEntry>) -> DesktopEvent {
        DesktopEvent::Sessions(DesktopSessionsPayload { sessions, external: vec![], external_count: 0 })
    }

    fn daemon_requests(effects: &[Effect]) -> Vec<&DaemonRequest> {
        effects
            .iter()
            .filter_map(|e| match e {
                Effect::Daemon(DaemonRequest::PutLayout(_)) => None,
                Effect::Daemon(r) => Some(r),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn ending_a_session_closes_its_tab_and_its_row_at_once() {
        let mut state = state_with(vec![entry("h1", "s1", "a"), entry("h2", "s2", "b")]);
        state.handle(AppCommand::SplitTabRight("h2".into()));
        state.handle(AppCommand::UnpinGroup(1));
        state.handle(AppCommand::OpenSession("h2".into()));
        state.handle(AppCommand::SetTabTitle { host_id: "h2".into(), title: "vim".into() });
        assert_eq!(state.active_flyout, Some(1));

        let effects = state.handle(AppCommand::EndSession("h2".into()));
        assert_eq!(daemon_requests(&effects), vec![&DaemonRequest::EndSession("h2".into())]);
        assert_eq!(layouts(&effects), 1);
        assert!(state.deck.find_by_host("h2").is_none());
        assert!(state.session("h2").is_none());
        assert!(!state.live_titles.contains_key("h2"));
        assert_eq!(state.active_flyout, None, "the slide-out it was alone in went with it");
        assert!(state.session("h1").is_some() && state.deck.find_by_host("h1").is_some());
    }

    #[test]
    fn ending_a_session_with_no_tab_removes_its_row_and_saves_no_layout() {
        let mut state = state_with(vec![entry("h1", "s1", "a"), entry("h2", "s2", "b")]);
        state.handle(AppCommand::CloseTab("h2".into()));
        let effects = state.handle(AppCommand::EndSession("h2".into()));
        assert_eq!(effects, vec![Effect::Daemon(DaemonRequest::EndSession("h2".into()))]);
        assert!(state.session("h2").is_none());
    }

    #[test]
    fn a_scan_from_before_the_host_exited_does_not_bring_an_ended_session_back() {
        let mut state = state_with(vec![entry("h1", "s1", "a"), entry("h2", "s2", "b")]);
        state.handle(AppCommand::EndSession("h2".into()));

        state.apply_event(scanned(vec![entry("h1", "s1", "a"), entry("h2", "s2", "b")]));
        assert!(state.session("h2").is_none());
        assert!(state.deck.find_by_host("h2").is_none());
        assert!(state.ending.contains("h2"));

        state.apply_event(scanned(vec![entry("h1", "s1", "a")]));
        assert!(state.ending.is_empty(), "retired once the daemon stops listing it");

        state.handle(AppCommand::EndSession("h1".into()));
        state.apply_snapshot(DesktopSnapshot::default());
        assert!(state.ending.is_empty(), "a snapshot is the whole truth");
    }

    #[test]
    fn ending_a_session_whose_host_already_exited_removes_it() {
        let mut state = state_with(vec![entry("h1", "s1", "a"), entry("h2", "s2", "b")]);
        let mut gone = entry("h1", "s1", "a");
        gone.host_exited = true;
        state.apply_event(scanned(vec![gone, entry("h2", "s2", "b")]));
        assert!(state.deck.find_by_host("h1").is_some_and(|t| t.exited));

        let effects = state.handle(AppCommand::EndSession("h1".into()));
        assert_eq!(daemon_requests(&effects), vec![&DaemonRequest::RemoveSession("h1".into())]);
        assert_eq!(layouts(&effects), 1);
        assert!(state.deck.find_by_host("h1").is_none());
        assert!(state.session("h1").is_none());

        state.deck.add(TabItem { host_id: "h9".into(), exited: true, ..TabItem::default() }, false);
        let effects = state.handle(AppCommand::EndSession("h9".into()));
        assert_eq!(daemon_requests(&effects), vec![&DaemonRequest::RemoveSession("h9".into())], "an exited tab with no row");
        assert_eq!(layouts(&effects), 1);
        assert!(state.deck.find_by_host("h9").is_none());
    }

    #[test]
    fn a_failed_end_shows_the_session_again_on_the_next_scan() {
        let mut state = state_with(vec![entry("h1", "s1", "a")]);
        state.handle(AppCommand::EndSession("h1".into()));
        state.apply_inbound(DaemonInbound::Failed { request: "End session".into(), error: "refused".into() });
        assert!(state.ending.is_empty());
        state.apply_event(scanned(vec![entry("h1", "s1", "a")]));
        assert!(state.session("h1").is_some());
    }

    #[test]
    fn closing_a_tab_leaves_its_session_running() {
        let mut state = state_with(vec![entry("h1", "s1", "a"), entry("h2", "s2", "b")]);
        let effects = state.handle(AppCommand::CloseTab("h2".into()));
        assert!(daemon_requests(&effects).is_empty());
        assert_eq!(layouts(&effects), 1);
        assert!(state.deck.find_by_host("h2").is_none());
        assert!(state.session("h2").is_some());
        assert!(state.ending.is_empty());
        state.apply_event(scanned(vec![entry("h1", "s1", "a"), entry("h2", "s2", "b")]));
        assert!(state.session("h2").is_some());
    }

    #[test]
    fn a_restarted_host_is_reached_where_the_restart_said_before_its_first_scan() {
        let mut state = state_with(vec![entry("h1", "s1", "a")]);
        state.apply_inbound(DaemonInbound::Restarted(HostRestartResult {
            old_host_id: "h1".into(),
            new_host_id: "h9".into(),
            port: 5000,
            token: "t9".into(),
            kind: "terminal".into(),
            provider: String::new(),
        }));
        let tab = state.deck.find_by_host("h9").cloned().unwrap();
        assert_eq!((tab.port, tab.token.as_str(), tab.kind.as_str(), tab.provider.as_str()), (5000, "t9", "terminal", "Claude"));
        assert_eq!(tab.session_id, "s1", "the tab keeps its session");
        assert!(state.deck.find_by_host("h1").is_none());
    }

    #[test]
    fn no_layout_is_saved_before_the_daemon_layout_is_read() {
        let mut state = AppState::new(Settings::default());
        let effects = state.apply_inbound(DaemonInbound::Launched(HostLaunchResult {
            host_id: "h7".into(),
            port: 4200,
            token: "t".into(),
            kind: "chat".into(),
            provider: "Agy".into(),
        }));
        assert_eq!(layouts(&effects), 0, "a layout from the empty deck would replace the saved one");
        assert_eq!(layouts(&state.handle(AppCommand::AddSpacer { at: 0 })), 0);

        state.apply_inbound(DaemonInbound::Snapshot(Box::default()));
        assert!(state.has_snapshot);
        assert_eq!(layouts(&state.handle(AppCommand::AddSpacer { at: 0 })), 1);
    }

    #[test]
    fn ctrl_zero_resets_the_list_and_the_chat_panes_together() {
        let mut state = AppState::default();
        state.handle(AppCommand::SetChatZoom(9.0));
        assert_eq!(state.chat_zoom, MAX_CHAT_ZOOM);
        state.handle(AppCommand::SetChatZoom(f32::NAN));
        assert_eq!(state.chat_zoom, 1.0);
        state.handle(AppCommand::SetChatZoom(1.4));
        state.handle(AppCommand::SetZoom(1.8));
        let effects = state.handle(AppCommand::ResetZoom);
        assert_eq!((state.zoom, state.chat_zoom), (1.0, 1.0));
        assert!(matches!(&effects[..], [Effect::Daemon(DaemonRequest::PatchSettings(p))] if p.zoom == Some(1.0)));
    }

    #[test]
    fn the_terminal_font_steps_a_point_at_a_time_within_its_bounds() {
        let mut state = AppState::default();
        state.settings.terminal_font_size = 12.0;
        let effects = state.handle(AppCommand::StepTerminalFont(3));
        assert_eq!(state.settings.terminal_font_size, 13.0, "one notch is one point, however far the wheel says");
        assert!(matches!(&effects[..], [Effect::Daemon(DaemonRequest::PatchSettings(p))] if p.terminal_font_size == Some(13.0)));
        state.handle(AppCommand::StepTerminalFont(-1));
        assert_eq!(state.settings.terminal_font_size, 12.0);
        state.settings.terminal_font_size = MAX_TERMINAL_FONT;
        assert!(state.handle(AppCommand::StepTerminalFont(1)).is_empty(), "nothing is saved at the limit");
        state.settings.terminal_font_size = f64::NAN;
        state.handle(AppCommand::StepTerminalFont(-1));
        assert_eq!(state.settings.terminal_font_size, Settings::default().terminal_font_size - 1.0);
    }

    #[test]
    fn opening_or_activating_asks_for_focus_even_when_already_in_front() {
        let mut state = state_with_sessions_for_focus();
        let before = state.focus_request;
        state.handle(AppCommand::OpenSession("h1".into()));
        state.handle(AppCommand::OpenSession("h1".into()));
        state.handle(AppCommand::ActivateTab("h1".into()));
        assert_eq!(state.focus_request, before + 3);
        state.handle(AppCommand::SetChatZoom(1.2));
        assert_eq!(state.focus_request, before + 3, "nothing else moves it");
    }

    #[test]
    fn only_the_first_snapshot_and_a_launch_ask_for_focus_and_a_hovered_slide_out_does_not() {
        let mut state = AppState::default();
        let sessions = vec![entry("h1", "s1", "a"), entry("h2", "s2", "b")];
        state.apply_snapshot(DesktopSnapshot { sessions: sessions.clone(), ..Default::default() });
        assert_eq!(state.focus_request, 1, "the deck's first layout puts the front pane in front of the keyboard");
        state.apply_snapshot(DesktopSnapshot { sessions: sessions.clone(), ..Default::default() });
        state.apply_snapshot(DesktopSnapshot { sessions: vec![entry("h2", "s2", "b")], ..Default::default() });
        assert_eq!(state.focus_request, 1, "later snapshots move nothing, even when the front tab changes under them");

        state.apply_inbound(DaemonInbound::Launched(HostLaunchResult {
            host_id: "h7".into(),
            port: 4200,
            token: "t".into(),
            kind: "chat".into(),
            provider: "Claude".into(),
        }));
        assert_eq!(state.focus_request, 2, "a session this app launched is opened for typing");

        let mut state = state_with(vec![entry("h1", "s1", "a"), entry("h2", "s2", "b")]);
        state.handle(AppCommand::SplitTabRight("h2".into()));
        state.handle(AppCommand::UnpinGroup(1));
        state.handle(AppCommand::OpenFlyout(None));
        let (front, asked) = (state.active_host_id().map(str::to_string), state.focus_request);
        state.handle(AppCommand::OpenFlyout(Some(1)));
        assert_eq!((state.active_host_id().map(str::to_string), state.focus_request), (front, asked), "hovering opens it without the keyboard");
        state.handle(AppCommand::ActivateTab("h2".into()));
        assert_eq!(state.active_flyout, Some(1), "its tab taken by a click keeps it open");
        assert_eq!((state.active_host_id(), state.focus_request), (Some("h2"), asked + 1));
    }

    fn patches(effects: &[Effect]) -> Vec<SettingsPatch> {
        effects
            .iter()
            .filter_map(|e| if let Effect::Daemon(DaemonRequest::PatchSettings(p)) = e { Some((**p).clone()) } else { None })
            .collect()
    }

    #[test]
    fn the_list_width_chat_zoom_and_chat_width_come_back_from_the_settings() {
        let saved = Settings { sidebar_width: 515.0, chat_zoom: 1.3, chat_column_width: Some(960.0), ..Settings::default() };
        let state = AppState::new(saved.clone());
        assert_eq!((state.sidebar_width, state.chat_zoom, state.chat_column_width), (515.0, 1.3, Some(960.0)));

        let state = AppState::from_snapshot(DesktopSnapshot { settings: saved.clone(), ..Default::default() });
        assert_eq!((state.sidebar_width, state.chat_zoom, state.chat_column_width), (515.0, 1.3, Some(960.0)));

        let mut state = AppState::default();
        state.apply_inbound(DaemonInbound::Event(Box::new(DesktopEvent::Settings { settings: saved })));
        assert_eq!((state.sidebar_width, state.chat_zoom, state.chat_column_width), (515.0, 1.3, Some(960.0)));
    }

    #[test]
    fn unset_or_unreasonable_saved_sizes_fall_back_or_clamp() {
        let unset = AppState::new(Settings::default());
        assert_eq!((unset.sidebar_width, unset.chat_zoom, unset.chat_column_width), (DEFAULT_SIDEBAR_WIDTH, 1.0, None));

        let wild = |sidebar: f64, zoom: f64, column: Option<f64>| {
            let s = AppState::new(Settings { sidebar_width: sidebar, chat_zoom: zoom, chat_column_width: column, ..Settings::default() });
            (s.sidebar_width, s.chat_zoom, s.chat_column_width)
        };
        assert_eq!(wild(5000.0, 9.0, Some(100.0)), (SIDEBAR_RANGE.end, MAX_CHAT_ZOOM, None), "a column under the minimum is the default one");
        assert_eq!(wild(10.0, 0.1, Some(f64::NAN)), (SIDEBAR_RANGE.start, MIN_CHAT_ZOOM, None));
        assert_eq!(wild(f64::NAN, -1.0, Some(f64::INFINITY)), (DEFAULT_SIDEBAR_WIDTH, 1.0, None));
        assert_eq!(wild(-3.0, f64::NAN, None), (DEFAULT_SIDEBAR_WIDTH, 1.0, None));
    }

    #[test]
    fn a_dragged_list_edge_is_saved_once_and_not_again_unchanged() {
        let mut state = AppState::default();
        let effects = state.handle(AppCommand::SetSidebarWidth(512.4));
        assert_eq!(patches(&effects), vec![SettingsPatch { sidebar_width: Some(f64::from(512.4f32)), ..Default::default() }]);
        assert_eq!(state.sidebar_width, 512.4);
        assert_eq!(state.settings.sidebar_width, f64::from(512.4f32));
        assert!(state.handle(AppCommand::SetSidebarWidth(512.4)).is_empty(), "the same width again is not written");
        let effects = state.handle(AppCommand::SetSidebarWidth(4000.0));
        assert_eq!(patches(&effects)[0].sidebar_width, Some(f64::from(SIDEBAR_RANGE.end)));
    }

    #[test]
    fn chat_zoom_is_saved_and_ctrl_zero_saves_both_zooms_in_one_patch() {
        let mut state = AppState::default();
        let effects = state.handle(AppCommand::SetChatZoom(1.5));
        assert_eq!(patches(&effects), vec![SettingsPatch { chat_zoom: Some(1.5), ..Default::default() }]);
        assert_eq!((state.chat_zoom, state.settings.chat_zoom), (1.5, 1.5));
        assert!(state.handle(AppCommand::SetChatZoom(1.5)).is_empty(), "an unchanged zoom is not written");

        state.handle(AppCommand::SetZoom(1.4));
        let effects = state.handle(AppCommand::ResetZoom);
        let font = Settings::default().terminal_font_size;
        assert_eq!(
            patches(&effects),
            vec![SettingsPatch { zoom: Some(1.0), chat_zoom: Some(1.0), terminal_font_size: Some(font), ..Default::default() }]
        );
        assert_eq!((state.zoom, state.chat_zoom, state.settings.zoom, state.settings.chat_zoom), (1.0, 1.0, 1.0, 1.0));
    }

    #[test]
    fn a_chosen_chat_width_is_saved_and_a_reset_saves_null() {
        let mut state = AppState::default();
        let effects = state.handle(AppCommand::SetChatColumnWidth(Some(960.0)));
        assert_eq!(patches(&effects), vec![SettingsPatch { chat_column_width: Some(Some(960.0)), ..Default::default() }]);
        assert_eq!((state.chat_column_width, state.settings.chat_column_width), (Some(960.0), Some(960.0)));
        assert!(state.handle(AppCommand::SetChatColumnWidth(Some(960.0))).is_empty(), "a grip let go where it was is not written");

        let effects = state.handle(AppCommand::SetChatColumnWidth(Some(100.0)));
        assert_eq!(patches(&effects)[0].chat_column_width, Some(Some(f64::from(crate::views::chat::MIN_COLUMN_WIDTH))));

        let effects = state.handle(AppCommand::SetChatColumnWidth(None));
        assert_eq!(patches(&effects), vec![SettingsPatch { chat_column_width: Some(None), ..Default::default() }]);
        assert_eq!((state.chat_column_width, state.settings.chat_column_width), (None, None));
        assert!(state.handle(AppCommand::SetChatColumnWidth(None)).is_empty());
    }

    #[test]
    fn a_width_dragged_but_not_yet_saved_is_written_when_let_go_at_the_saved_width_is_not() {
        let mut state = AppState::new(Settings { chat_column_width: Some(900.0), ..Settings::default() });
        state.chat_column_width = Some(1000.0);
        assert!(state.handle(AppCommand::SetChatColumnWidth(Some(900.0))).is_empty());
        assert_eq!(state.chat_column_width, Some(900.0), "let go back where it started, the pane shows the saved width");
    }

    #[test]
    fn opening_a_session_in_a_pinned_column_closes_an_open_slide_out() {
        let mut state = state_with(vec![entry("h1", "s1", "a"), entry("h2", "s2", "b")]);
        state.handle(AppCommand::SplitTabRight("h2".into()));
        state.handle(AppCommand::UnpinGroup(1));
        state.handle(AppCommand::OpenSession("h2".into()));
        assert_eq!(state.active_flyout, Some(1), "a session in the slide-out opens it");

        state.handle(AppCommand::OpenSession("h1".into()));
        assert_eq!(state.active_flyout, None, "the slide-out no longer covers the pinned tab");
        assert_eq!(state.active_host_id(), Some("h1"));
    }

    fn unread(host: &str, session: &str, name: &str) -> DesktopSessionEntry {
        DesktopSessionEntry { is_unread: true, state: "Completed".into(), ..entry(host, session, name) }
    }

    fn mark_reads(effects: &[Effect]) -> Vec<String> {
        effects
            .iter()
            .filter_map(|e| if let Effect::Daemon(DaemonRequest::MarkRead(id)) = e { Some(id.clone()) } else { None })
            .collect()
    }

    /// h1 and h2 in the first column with h1 in front, h3 alone in the second: the two front tabs are h1 and h3.
    fn two_columns(visible: bool) -> AppState {
        let mut state = state_with(vec![entry("h1", "s1", "a"), entry("h2", "s2", "b"), entry("h3", "s3", "c")]);
        state.handle(AppCommand::SplitTabRight("h3".into()));
        state.handle(AppCommand::ActivateTab("h1".into()));
        state.handle(AppCommand::SetWindowVisible(visible));
        state
    }

    #[test]
    fn a_turn_that_ends_in_a_front_tab_of_any_column_is_read_at_once_while_the_window_shows() {
        let mut state = two_columns(true);
        assert_eq!(state.shown_hosts(), vec!["h1", "h3"]);
        let effects = state.apply_inbound(DaemonInbound::Event(Box::new(scanned(vec![
            unread("h1", "s1", "a"),
            unread("h2", "s2", "b"),
            unread("h3", "s3", "c"),
        ]))));
        assert_eq!(mark_reads(&effects), vec!["s1", "s3"], "both columns' front tabs, and not the tab behind h1");
        assert!(state.session("h2").is_some_and(|s| s.is_unread), "control: a tab behind another stays unread");
        assert_eq!(state.unread_count(), 1);

        let effects = state.apply_inbound(DaemonInbound::Event(Box::new(scanned(vec![
            entry("h1", "s1", "a"),
            unread("h2", "s2", "b"),
            entry("h3", "s3", "c"),
        ]))));
        assert!(mark_reads(&effects).is_empty(), "nothing is sent again for rows already read");
    }

    #[test]
    fn a_hidden_or_minimized_window_reads_nothing_until_it_shows_again() {
        let mut state = two_columns(false);
        let effects = state.apply_inbound(DaemonInbound::Event(Box::new(scanned(vec![
            unread("h1", "s1", "a"),
            entry("h2", "s2", "b"),
            unread("h3", "s3", "c"),
        ]))));
        assert!(mark_reads(&effects).is_empty(), "nobody is looking at a window in the tray");
        assert_eq!(state.unread_count(), 2);
        assert!(mark_reads(&state.handle(AppCommand::ActivateTab("h2".into()))).is_empty(), "nor on a tab switch");

        let effects = state.handle(AppCommand::SetWindowVisible(true));
        assert_eq!(mark_reads(&effects), vec!["s3"], "shown again: h3 is in front of its column (h2 now fronts the first)");
        assert!(state.session("h1").is_some_and(|s| s.is_unread), "h1 went behind h2 while hidden");
        assert!(mark_reads(&state.handle(AppCommand::SetWindowVisible(true))).is_empty(), "shown twice is read once");
        assert!(mark_reads(&state.handle(AppCommand::SetWindowVisible(false))).is_empty());
        assert!(!state.window_visible);
    }

    #[test]
    fn a_tab_switch_a_split_or_an_opened_slide_out_reads_what_comes_to_the_front() {
        let mut state = state_with(vec![entry("h1", "s1", "a"), unread("h2", "s2", "b"), unread("h3", "s3", "c")]);
        state.handle(AppCommand::ActivateTab("h1".into()));
        state.handle(AppCommand::SetWindowVisible(true));
        let effects = state.handle(AppCommand::SplitTabRight("h2".into()));
        assert_eq!(mark_reads(&effects), vec!["s2"], "a split puts h2 in front of a column of its own");

        state.handle(AppCommand::SetWindowVisible(false));
        state.handle(AppCommand::SplitTabRight("h3".into()));
        let gi = state.deck.group_of("h3").unwrap();
        state.handle(AppCommand::UnpinGroup(gi));
        state.handle(AppCommand::SetWindowVisible(true));
        assert!(state.session("h3").is_some_and(|s| s.is_unread), "control: an unpinned column out of sight is not read");
        let gi = state.deck.group_of("h3").unwrap();
        let effects = state.handle(AppCommand::OpenFlyout(Some(gi)));
        assert_eq!(mark_reads(&effects), vec!["s3"], "the slide-out's front tab is read once it is open");
    }

    #[test]
    fn opening_an_unread_session_in_a_visible_window_sends_one_mark() {
        let mut state = state_with(vec![entry("h1", "s1", "a"), unread("h2", "s2", "b")]);
        state.handle(AppCommand::ActivateTab("h1".into()));
        state.handle(AppCommand::SetWindowVisible(true));
        assert_eq!(mark_reads(&state.handle(AppCommand::OpenSession("h2".into()))), vec!["s2"]);
        state.sessions.iter_mut().filter(|s| s.host_id == "h1").for_each(|s| s.is_unread = true);
        assert_eq!(mark_reads(&state.handle(AppCommand::ActivateTab("h1".into()))), vec!["s1"]);
    }

    #[test]
    fn the_first_deck_gets_a_pr_column_once_and_says_so() {
        let mut state = AppState::new(Settings::default());
        let effects = state.apply_inbound(DaemonInbound::Snapshot(Box::new(DesktopSnapshot {
            sessions: vec![entry("h1", "s1", "a")],
            ..Default::default()
        })));
        assert!(state.deck.pr_pane().is_some(), "introduced on the first snapshot");
        assert!(state.settings.pr_pane_introduced);
        assert_eq!(patches(&effects), vec![SettingsPatch { pr_pane_introduced: Some(true), ..Default::default() }]);
        let saved = effects.iter().find_map(|e| if let Effect::Daemon(DaemonRequest::PutLayout(l)) = e { Some(l.clone()) } else { None });
        assert!(saved.is_some_and(|l| l.columns.iter().any(|c| c.is_pr_panel())), "and the layout with it is saved");

        state.handle(AppCommand::RemovePrPane);
        let again = DesktopSnapshot { settings: state.settings.clone(), ..Default::default() };
        let effects = state.apply_inbound(DaemonInbound::Snapshot(Box::new(again)));
        assert!(state.deck.pr_pane().is_none(), "a column removed after its introduction stays removed");
        assert!(patches(&effects).is_empty() && layouts(&effects) == 0);
    }

    #[test]
    fn a_status_message_is_cleared_only_by_its_own_timer() {
        let mut state = AppState::default();
        state.apply_inbound(DaemonInbound::Failed { request: "Restart".into(), error: "busy".into() });
        let first = state.status_generation;
        state.apply_inbound(DaemonInbound::Firewall(FirewallResult { ok: true, ..Default::default() }));
        let second = state.status_generation;
        assert!(second > first);
        state.handle(AppCommand::ClearStatus(first));
        assert_eq!(state.status_message.as_deref(), Some("Firewall rule added"), "an older message's timer leaves a newer one");
        state.handle(AppCommand::ClearStatus(second));
        assert_eq!(state.status_message, None);
        state.set_status("Could not copy to the clipboard");
        assert_eq!(state.status_generation, second + 1);
    }

    #[test]
    fn stepping_through_the_list_opens_sessions_without_taking_the_keyboard() {
        let mut state = state_with(vec![entry("h1", "s1", "a"), unread("h2", "s2", "b")]);
        state.handle(AppCommand::CloseTab("h2".into()));
        let asked = state.focus_request;
        state.handle(AppCommand::BrowseSession("h2".into()));
        assert_eq!(state.active_host_id(), Some("h2"), "the session is opened as a click opens it");
        assert_eq!(state.focus_request, asked, "but the keyboard stays in the list");
        assert_eq!(state.unread_count(), 0);
        state.handle(AppCommand::OpenSession("h1".into()));
        assert_eq!(state.focus_request, asked + 1);
    }

    #[test]
    fn close_other_tabs_and_close_all_tabs_reach_every_column() {
        let mut state = state_with(vec![entry("h1", "s1", "a"), entry("h2", "s2", "b"), entry("h3", "s3", "c")]);
        state.handle(AppCommand::SplitTabRight("h3".into()));
        state.handle(AppCommand::CloseOtherTabs("h2".into()));
        assert_eq!(state.deck.all_tabs().map(|t| t.host_id.as_str()).collect::<Vec<_>>(), vec!["h2"]);
        assert!(state.handle(AppCommand::CloseOtherTabs("gone".into())).is_empty());

        let mut state = state_with(vec![entry("h1", "s1", "a"), entry("h2", "s2", "b"), entry("h3", "s3", "c")]);
        state.handle(AppCommand::SplitTabRight("h3".into()));
        let effects = state.handle(AppCommand::CloseAllTabs);
        assert_eq!(state.deck.all_tabs().count(), 0);
        assert_eq!(layouts(&effects), 1);
        assert!(state.sessions.len() == 3, "every session keeps running");
    }

    #[test]
    fn a_closed_tab_reopened_from_the_list_keeps_the_title_its_host_last_reported() {
        let mut state = state_with(vec![entry("h1", "s1", "alpha"), entry("h2", "s2", "beta")]);
        state.handle(AppCommand::SetTabTitle { host_id: "h2".into(), title: "vim notes.md".into() });
        state.handle(AppCommand::CloseTab("h2".into()));
        state.handle(AppCommand::OpenSession("h2".into()));
        assert_eq!(state.deck.find_by_host("h2").map(|t| t.title.as_str()), Some("vim notes.md"));
    }

    #[test]
    fn tab_titles_lose_their_spinner_mark_and_a_shells_exe_path() {
        let mut claude = entry("h1", "s1", "alpha");
        claude.title = "✳ local chess".into();
        let shell = DesktopSessionEntry { provider: "Shell".into(), kind: "terminal".into(), ..entry("h2", "", "Terminal") };
        let mut state = state_with(vec![claude, shell]);
        assert_eq!(state.deck.find_by_host("h1").map(|t| t.title.as_str()), Some("local chess"));

        state.handle(AppCommand::SetTabTitle { host_id: "h1".into(), title: "◐ local chess".into() });
        assert_eq!(state.deck.find_by_host("h1").map(|t| t.title.as_str()), Some("local chess"), "a spinner frame is the same name");
        state.handle(AppCommand::SetTabTitle { host_id: "h1".into(), title: "C:\\Program Files\\PowerShell\\7\\pwsh.exe".into() });
        assert_eq!(state.deck.find_by_host("h1").map(|t| t.title.as_str()), Some("local chess"), "a host with a title ignores the shell's path");

        state.handle(AppCommand::SetTabTitle { host_id: "h2".into(), title: "C:\\Program Files\\PowerShell\\7\\pwsh.exe".into() });
        assert_eq!(state.deck.find_by_host("h2").map(|t| t.title.as_str()), Some("pwsh"), "with none, the path is shortened");
    }

    #[test]
    fn a_tab_whose_host_said_it_exited_stays_exited_until_its_session_is_gone() {
        let mut state = state_with(vec![entry("h1", "s1", "a"), entry("h2", "s2", "b")]);
        state.handle(AppCommand::SetTabExited("h1".into()));
        assert!(state.deck.find_by_host("h1").is_some_and(|t| t.exited));
        state.apply_event(scanned(vec![entry("h1", "s1", "a"), entry("h2", "s2", "b")]));
        assert!(state.deck.find_by_host("h1").is_some_and(|t| t.exited), "a scan from before the exit does not revive it");
        assert!(state.deck.find_by_host("h2").is_some_and(|t| !t.exited), "control: the other tab runs");

        state.handle(AppCommand::SetTabExited("nobody".into()));
        assert!(!state.exited_tabs.contains("nobody"), "a host the deck never knew is not remembered");
        state.handle(AppCommand::RemoveSession("h1".into()));
        state.apply_event(scanned(vec![entry("h2", "s2", "b")]));
        assert!(state.exited_tabs.is_empty());
    }

    #[test]
    fn ctrl_zero_also_puts_the_terminal_font_back_and_the_font_steps_within_the_settings_range() {
        let mut state = AppState::default();
        state.settings.terminal_font_size = 20.0;
        state.handle(AppCommand::ResetZoom);
        assert_eq!(state.settings.terminal_font_size, Settings::default().terminal_font_size);
        assert_eq!((MIN_TERMINAL_FONT, MAX_TERMINAL_FONT), (8.0, 28.0));
        state.settings.terminal_font_size = 8.0;
        assert!(state.handle(AppCommand::StepTerminalFont(-1)).is_empty(), "8 is as small as Settings allows");
        state.settings.terminal_font_size = 28.0;
        assert!(state.handle(AppCommand::StepTerminalFont(1)).is_empty(), "28 is as large");
    }

    fn device(id: &str) -> DeviceInfo {
        DeviceInfo { id: id.into(), name: format!("phone {id}"), ..DeviceInfo::default() }
    }

    fn ids(state: &AppState) -> Vec<&str> {
        state.devices.iter().map(|d| d.id.as_str()).collect()
    }

    fn code(code: &str) -> PairCodeResponse {
        PairCodeResponse { code: code.into(), expires_at_utc: Some("2026-12-18T10:05:00Z".into()), ..PairCodeResponse::default() }
    }

    #[test]
    fn opening_settings_asks_for_the_devices_and_every_list_or_frame_replaces_them() {
        let mut state = AppState::default();
        let effects = state.handle(AppCommand::OpenSettings);
        assert_eq!(effects, vec![Effect::Platform(PlatformEffect::ShowWindow), Effect::Daemon(DaemonRequest::ListDevices)]);
        state.apply_inbound(DaemonInbound::Devices(vec![device("a"), device("b")]));
        assert_eq!(ids(&state), ["a", "b"]);
        state.apply_inbound(DaemonInbound::Event(Box::new(DesktopEvent::Devices { devices: vec![device("c")] })));
        assert_eq!(ids(&state), ["c"], "a phone paired or revoked elsewhere shows at once");
        state.apply_inbound(DaemonInbound::Snapshot(Box::new(DesktopSnapshot { devices: vec![device("d")], ..Default::default() })));
        assert_eq!(ids(&state), ["d"]);
    }

    #[test]
    fn a_failed_revoke_puts_the_device_back_where_it_was_and_says_why_inside_settings() {
        let mut state = AppState::default();
        state.handle(AppCommand::OpenSettings);
        state.apply_inbound(DaemonInbound::Devices(vec![device("a"), device("b"), device("c")]));

        assert_eq!(state.handle(AppCommand::RevokeDevice("b".into())), vec![Effect::Daemon(DaemonRequest::RevokeDevice("b".into()))]);
        assert_eq!(ids(&state), ["a", "c"], "the row goes at once");
        state.apply_inbound(DaemonInbound::Event(Box::new(DesktopEvent::Devices { devices: vec![device("a"), device("b"), device("c")] })));
        assert_eq!(ids(&state), ["a", "c"], "a list read before the revoke landed does not bring the row back");

        let effects = state.apply_inbound(DaemonInbound::Revoked { device_id: "b".into(), error: Some("daemon answered 500: boom".into()) });
        assert_eq!(effects, vec![Effect::Daemon(DaemonRequest::ListDevices)], "the list is read again either way");
        assert_eq!(ids(&state), ["a", "b", "c"]);
        let notice = state.settings_notice.clone().expect("the failure is said inside Settings");
        assert_eq!((notice.action, notice.error), (SettingsAction::Revoke, true));
        assert_eq!(notice.text, "Revoke device: daemon answered 500: boom");
        assert_eq!(state.status_message.as_deref(), Some("Revoke device: daemon answered 500: boom"));
        assert!(state.revoking.is_empty());

        state.handle(AppCommand::RevokeDevice("a".into()));
        let effects = state.apply_inbound(DaemonInbound::Revoked { device_id: "a".into(), error: None });
        assert_eq!(effects, vec![Effect::Daemon(DaemonRequest::ListDevices)]);
        assert_eq!(ids(&state), ["b", "c"], "a device that is gone stays gone");
        assert_eq!(state.settings_notice, None, "a revoke that worked takes the last revoke error away");
        state.apply_inbound(DaemonInbound::Devices(vec![device("b"), device("c")]));
        assert_eq!(ids(&state), ["b", "c"]);
    }

    #[test]
    fn a_failed_revoke_of_a_device_already_back_in_the_list_is_not_doubled() {
        let mut state = AppState::default();
        state.apply_inbound(DaemonInbound::Devices(vec![device("a")]));
        state.handle(AppCommand::RevokeDevice("a".into()));
        state.devices.push(device("a"));
        state.apply_inbound(DaemonInbound::Revoked { device_id: "a".into(), error: Some("refused".into()) });
        assert_eq!(ids(&state), ["a"]);
    }

    #[test]
    fn the_pairing_code_goes_when_settings_close_the_gateway_moves_or_it_runs_out() {
        let mut state = AppState::default();
        state.settings.gateway.enabled = true;
        state.settings.gateway.port = 7420;
        state.handle(AppCommand::OpenSettings);
        state.apply_inbound(DaemonInbound::PairCode(code("AAAA")));
        assert_eq!(state.pair_code.as_ref().map(|c| c.code.as_str()), Some("AAAA"));
        state.handle(AppCommand::CloseOverlay);
        assert_eq!(state.pair_code, None, "closing Settings takes the code away");
        state.apply_inbound(DaemonInbound::PairCode(code("LATE")));
        assert_eq!(state.pair_code, None, "a code that answers after Settings closed is not kept for the next open");

        state.handle(AppCommand::OpenSettings);
        state.apply_inbound(DaemonInbound::PairCode(code("BBBB")));
        state.handle(AppCommand::PatchSettings(Box::new(SettingsPatch { theme: Some("Light".into()), ..SettingsPatch::default() })));
        assert!(state.pair_code.is_some(), "a change that leaves the listener alone keeps the code");
        state.handle(AppCommand::PatchSettings(Box::new(SettingsPatch {
            gateway: Some(GatewayPatch { port: Some(7500), ..GatewayPatch::default() }),
            ..SettingsPatch::default()
        })));
        assert_eq!(state.pair_code, None, "a code for the old port is wrong");

        state.apply_inbound(DaemonInbound::PairCode(code("CCCC")));
        let mut off = state.settings.clone();
        off.gateway.enabled = false;
        state.apply_inbound(DaemonInbound::Settings(Box::new(off.clone())));
        assert_eq!(state.pair_code, None, "a gateway turned off from elsewhere takes the code too");

        state.apply_inbound(DaemonInbound::PairCode(code("DDDD")));
        state.apply_inbound(DaemonInbound::Event(Box::new(DesktopEvent::Settings { settings: off.clone() })));
        assert!(state.pair_code.is_some(), "the same gateway settings again keep it");
        state.handle(AppCommand::ExpirePairCode("OLD".into()));
        assert!(state.pair_code.is_some(), "an older code's timer leaves a newer code");
        state.handle(AppCommand::ExpirePairCode("DDDD".into()));
        assert_eq!(state.pair_code, None);

        state.apply_inbound(DaemonInbound::PairCode(code("EEEE")));
        let mut moved = off;
        moved.gateway.port = 7600;
        state.apply_inbound(DaemonInbound::Snapshot(Box::new(DesktopSnapshot { settings: moved, ..Default::default() })));
        assert_eq!(state.pair_code, None, "a reconnect that finds the gateway moved drops it");

        state.apply_inbound(DaemonInbound::PairCode(code("FFFF")));
        assert!(state.pair_code.is_some());
        state.handle(AppCommand::OpenRenameGroupPrompt("Work".into()));
        state.handle(AppCommand::OpenSettings);
        assert_eq!(state.pair_code, None, "Settings left for another overlay opens again without the old code");
        state.apply_inbound(DaemonInbound::PairCode(code("GGGG")));
        state.handle(AppCommand::OpenSettings);
        assert!(state.pair_code.is_some(), "opening Settings while it is open keeps the code");
    }

    #[test]
    fn settings_failures_are_said_inside_settings_and_go_when_that_action_works() {
        let mut state = AppState::default();
        state.apply_inbound(DaemonInbound::Failed { request: "Pairing code".into(), error: "down".into() });
        assert_eq!(state.settings_notice, None, "with Settings closed only the title bar says it");
        assert_eq!(state.status_message.as_deref(), Some("Pairing code: down"));

        state.handle(AppCommand::OpenSettings);
        for (request, action) in [
            ("Pairing code", SettingsAction::PairCode),
            ("Save settings", SettingsAction::Save),
            ("Firewall rule", SettingsAction::Firewall),
        ] {
            state.apply_inbound(DaemonInbound::Failed { request: request.into(), error: "refused".into() });
            assert_eq!(
                state.settings_notice,
                Some(SettingsNotice { action, text: format!("{request}: refused"), error: true }),
                "{request}"
            );
            assert_eq!(state.status_message.as_deref(), Some(format!("{request}: refused").as_str()));
        }
        state.apply_inbound(DaemonInbound::Failed { request: "Restart session".into(), error: "busy".into() });
        assert_eq!(state.settings_notice.as_ref().map(|n| n.action), Some(SettingsAction::Firewall), "not a Settings action");

        state.apply_inbound(DaemonInbound::Firewall(FirewallResult { ok: true, ..Default::default() }));
        assert_eq!(state.settings_notice, Some(SettingsNotice { action: SettingsAction::Firewall, text: "Firewall rule added".into(), error: false }));

        state.apply_inbound(DaemonInbound::Failed { request: "Save settings".into(), error: "bad port".into() });
        state.apply_inbound(DaemonInbound::PairCode(code("AAAA")));
        assert!(state.settings_notice.is_some(), "a pairing code says nothing about a failed save");
        state.apply_inbound(DaemonInbound::Settings(Box::new(state.settings.clone())));
        assert_eq!(state.settings_notice, None, "a save that worked takes the save error away");

        state.apply_inbound(DaemonInbound::Failed { request: "Pairing code".into(), error: "down".into() });
        state.apply_inbound(DaemonInbound::PairCode(code("BBBB")));
        assert_eq!(state.settings_notice, None);

        state.settings_failed(SettingsAction::RunOnLogin, "Failed to save the startup entry: access denied");
        assert_eq!(state.settings_notice.as_ref().map(|n| (n.action, n.error)), Some((SettingsAction::RunOnLogin, true)));
        assert_eq!(state.status_message.as_deref(), Some("Failed to save the startup entry: access denied"));
        state.handle(AppCommand::OpenSettings);
        assert!(state.settings_notice.is_some(), "opening Settings again while it is open keeps what it says");
        state.settings_succeeded(SettingsAction::Save);
        assert!(state.settings_notice.is_some(), "another action working leaves the run-on-login error");
        state.settings_succeeded(SettingsAction::RunOnLogin);
        assert_eq!(state.settings_notice, None, "run on login working takes its own error away");
        state.settings_failed(SettingsAction::RunOnLogin, "denied");
        state.handle(AppCommand::CloseOverlay);
        assert_eq!(state.settings_notice, None);
        state.handle(AppCommand::OpenSettings);
        assert_eq!(state.settings_notice, None);
    }

    #[test]
    fn a_dev_builds_run_at_login_answer_is_information_not_a_failure() {
        let mut state = AppState::default();
        state.handle(AppCommand::OpenSettings);
        state.settings_noted(SettingsAction::RunOnLogin, crate::platform::RUN_AT_LOGIN_INSTALLED_ONLY);
        assert_eq!(
            state.settings_notice,
            Some(SettingsNotice { action: SettingsAction::RunOnLogin, text: crate::platform::RUN_AT_LOGIN_INSTALLED_ONLY.into(), error: false })
        );
        assert_eq!(state.status_message, None, "the title bar is behind the modal and says nothing");
        state.handle(AppCommand::CloseOverlay);
        state.settings_noted(SettingsAction::RunOnLogin, "unseen");
        assert_eq!(state.settings_notice, None, "said only while Settings is open");
    }

    #[test]
    fn the_update_button_applies_only_a_staged_update_and_the_tray_still_checks() {
        let mut state = AppState::default();
        assert_eq!(state.handle(AppCommand::ApplyUpdate), Vec::new(), "nothing staged, nothing to apply");
        state.update_ready_tag = Some("v0.5.147".into());
        assert_eq!(state.handle(AppCommand::ApplyUpdate), vec![Effect::Platform(PlatformEffect::ApplyUpdate)]);
        assert_eq!(state.handle(AppCommand::CheckUpdates), vec![Effect::Platform(PlatformEffect::CheckUpdates)]);
        assert!(!state.run_on_login_applies, "a deck is a dev build until it says otherwise");
    }

    fn state_with_sessions_for_focus() -> AppState {
        let mut state = AppState::default();
        state.apply_snapshot(DesktopSnapshot {
            sessions: vec![DesktopSessionEntry { host_id: "h1".into(), session_id: "s1".into(), name: "a".into(), ..Default::default() }],
            ..Default::default()
        });
        state
    }

    #[test]
    fn hibernating_and_waking_track_state_without_waking_on_tab_click() {
        let mut state = AppState::default();
        state.apply_snapshot(DesktopSnapshot {
            sessions: vec![DesktopSessionEntry {
                host_id: "h1".into(),
                session_id: "s1".into(),
                name: "Old Agy".into(),
                provider: "Agy".into(),
                kind: "chat".into(),
                state: "Hibernated".into(),
                hibernated: true,
                ..Default::default()
            }],
            ..Default::default()
        });

        // Opening / activating a hibernated tab must never emit WakeSession.
        let open_effects = state.handle(AppCommand::OpenSession("h1".into()));
        assert!(!open_effects.iter().any(|e| matches!(e, Effect::Daemon(DaemonRequest::WakeSession { .. }))));
        assert!(!state.is_waking("h1"));
        assert!(state.deck.find_by_host("h1").unwrap().hibernated);

        // Explicit wake marks the host waking and dispatches WakeSession with the prompt.
        let wake_effects = state.handle(AppCommand::WakeSession { host_id: "h1".into(), prompt: Some("hi".into()) });
        assert!(state.is_waking("h1"));
        assert!(wake_effects.contains(&Effect::Daemon(DaemonRequest::WakeSession { host_id: "h1".into(), prompt: "hi".into() })));

        // A failed wake clears waking ONLY for the failing host and bumps its failure sequence.
        state.waking.insert("other".into());
        state.apply_inbound(DaemonInbound::WakeFailed { host_id: "h1".into(), error: "boom".into() });
        assert!(!state.is_waking("h1"));
        assert!(state.is_waking("other"), "unrelated waking host stays marked waking");
        assert_eq!(state.wake_failure_seq("h1"), 1);

        // Re-wake then resolve via DaemonInbound::Restarted.
        state.handle(AppCommand::WakeSession { host_id: "h1".into(), prompt: None });
        assert!(state.is_waking("h1"));
        state.apply_inbound(DaemonInbound::Restarted(HostRestartResult {
            old_host_id: "h1".into(),
            new_host_id: "h2".into(),
            port: 41234,
            token: "tok".into(),
            kind: "chat".into(),
            provider: "Agy".into(),
        }));
        assert!(!state.is_waking("h1"));
        let awake = state.deck.find_by_host("h2").expect("tab swapped to new host");
        assert!(!awake.hibernated && awake.port == 41234);

        // Transitioning live -> hibernated clears both exited_tabs and stale live_titles so renames show on the tab strip.
        state.handle(AppCommand::SetTabTitle { host_id: "h2".into(), title: "Stale Live Title".into() });
        state.handle(AppCommand::SetTabExited("h2".into()));
        assert!(state.deck.find_by_host("h2").unwrap().exited);
        state.apply_event(DesktopEvent::Sessions(DesktopSessionsPayload {
            sessions: vec![DesktopSessionEntry {
                host_id: "h2".into(),
                session_id: "s1".into(),
                name: "Renamed Parked".into(),
                provider: "Agy".into(),
                kind: "chat".into(),
                state: "Hibernated".into(),
                hibernated: true,
                host_exited: false,
                ..Default::default()
            }],
            ..Default::default()
        }));
        let parked = state.deck.find_by_host("h2").unwrap();
        assert!(parked.hibernated && !parked.exited);
        assert_eq!(parked.title, "Renamed Parked", "stale live_titles must clear on hibernation");

        // Bulk hibernate updates both status bar and Settings modal notice.
        state.handle(AppCommand::OpenSettings);
        state.apply_inbound(DaemonInbound::HibernatedIdle(3));
        assert_eq!(state.status_message.as_deref(), Some("Hibernated 3 idle chat sessions"));
        assert_eq!(
            state.settings_notice,
            Some(SettingsNotice { action: SettingsAction::HibernateIdle, text: "Hibernated 3 idle chat sessions".into(), error: false })
        );
    }
}
