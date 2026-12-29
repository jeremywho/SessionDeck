//! One deck host and what the scanner knows about the CLI in it, tracked across refreshes (`SessionRow.cs`).
//!
//! Rows are kept and updated in place: `state_since` is the time a state began, and a fresh row
//! would restart it on every build, turning Claude's idle notification a minute after a turn into a
//! new "unread". What another module of the daemon knows (installed CLI versions, routing
//! variables, whether a transcript can be resumed) comes in through `RowEnv`.

use std::cmp::Ordering;
use std::sync::{Arc, LazyLock};

use chrono::{DateTime, Utc};
use regex::Regex;

use sd_host::HostRecord;
use sd_host::chat_frames::CHAT_REVISION;
use sd_host::title_marks;

use crate::types::{SessionInfo, SessionProvider, SessionState};

/// Context-window size used as the Context % divisor when the session reports none: the 1M max.
pub const CONTEXT_WINDOW: i64 = 1_000_000;

/// `AutoRestartLedger` kinds an automatic restart is recorded against (`AutoRestartLedger.cs`).
pub const LEDGER_HOST_PROTOCOL: &str = "host";
pub const LEDGER_CHAT_HOST: &str = "chat";

pub fn ledger_env_kind(provider: SessionProvider) -> String {
    format!("env-{provider}")
}

type Shared<F> = Arc<F>;
pub type InstalledVersionFn = dyn Fn(SessionProvider) -> String + Send + Sync;
pub type IsBehindFn = dyn Fn(SessionProvider, &str) -> bool + Send + Sync;
pub type CanResumeFn = dyn Fn(&str, bool) -> bool + Send + Sync;
pub type RoutingVarFn = dyn Fn(&str) -> String + Send + Sync;
pub type ReadCurrentFn = dyn Fn(&str) -> Option<String> + Send + Sync;
pub type LegacyRoutingFn = dyn Fn(&HostRecord, &str) -> Option<String> + Send + Sync;

/// What a row asks of the rest of the daemon. The defaults know nothing: no CLI is behind, nothing
/// can be resumed, and no provider has a routing variable.
#[derive(Clone)]
pub struct RowEnv {
    /// `InstalledVersions.For`: the CLI version on disk, or empty.
    pub installed_version: Shared<InstalledVersionFn>,
    /// `InstalledVersions.IsBehind`: the running version is older than the one on disk.
    pub is_behind: Shared<IsBehindFn>,
    /// `SessionScanner.CanResume(transcript, chat)`.
    pub can_resume: Shared<CanResumeFn>,
    /// `FreshEnvironment.RoutingVarFor(hostProvider)`: the variable that routes this provider, or empty.
    pub routing_var: Shared<RoutingVarFn>,
    /// `FreshEnvironment.ReadCurrent(name)`: the variable's current Registry value.
    pub read_current: Shared<ReadCurrentFn>,
    /// `FreshEnvironment.ReadHostProcessEnvVar`: the variable as a host from before `RoutingEnv` started with it.
    pub legacy_routing: Shared<LegacyRoutingFn>,
}

impl Default for RowEnv {
    fn default() -> Self {
        Self {
            installed_version: Arc::new(|_| String::new()),
            is_behind: Arc::new(|_, _| false),
            can_resume: Arc::new(|_, _| false),
            routing_var: Arc::new(|_| String::new()),
            read_current: Arc::new(|_| None),
            legacy_routing: Arc::new(|_, _| None),
        }
    }
}

impl RowEnv {
    pub fn shared_default() -> Arc<RowEnv> {
        static DEFAULT: LazyLock<Arc<RowEnv>> = LazyLock::new(|| Arc::new(RowEnv::default()));
        DEFAULT.clone()
    }

    /// `FreshEnvironment.RoutingEnvFor`: `NAME=VALUE` for the provider's routing variable, or empty when unset.
    pub fn routing_env_for(&self, host_provider: &str) -> String {
        let name = (self.routing_var)(host_provider);
        if name.is_empty() {
            return String::new();
        }
        let value = (self.read_current)(&name).unwrap_or_default();
        let value = value.trim();
        if value.is_empty() { String::new() } else { format!("{name}={value}") }
    }
}

/// When the session was last in view, in the three states the C# row keeps in one `DateTime`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReadMark {
    /// Never told (`DateTime.MaxValue`): nothing is unread.
    Unset,
    /// Never seen (`DateTime.MinValue`).
    Never,
    At(DateTime<Utc>),
}

const TURN_EVENTS: [&str; 6] = ["UserPromptSubmit", "PreToolUse", "PostToolUse", "PermissionRequest", "Stop", "Interrupt"];

#[derive(Clone)]
pub struct SessionRow {
    host: HostRecord,
    info: SessionInfo,
    env: Arc<RowEnv>,
    read_at: ReadMark,
    state_since: Option<DateTime<Utc>>,
    state_for: SessionState,
    front: bool,
    held: Option<DateTime<Utc>>,
    held_priority: Option<i32>,
    /// The key this row was grouped under last time; when the key changes (the session switched
    /// conversation, or first learned its id) the membership is moved to the new key.
    pub grouped_as: String,
    group_name: String,
    group_order: i32,
}

impl std::fmt::Debug for SessionRow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionRow").field("host", &self.host.id).field("session", &self.info.session_id).finish()
    }
}

impl SessionRow {
    pub fn new(host: HostRecord, info: SessionInfo) -> Self {
        Self::with_env(host, info, RowEnv::shared_default())
    }

    pub fn with_env(host: HostRecord, info: SessionInfo, env: Arc<RowEnv>) -> Self {
        let mut row = Self {
            host,
            info,
            env,
            read_at: ReadMark::Unset,
            state_since: None,
            state_for: SessionState::Idle,
            front: false,
            held: None,
            held_priority: None,
            grouped_as: String::new(),
            group_name: String::new(),
            group_order: 0,
        };
        row.track_state(false);
        row
    }

    /// A row with no real host behind it, for tests of the row's own derivations.
    pub fn from_info(info: SessionInfo) -> Self {
        let host = HostRecord {
            id: info.session_id.clone(),
            session_id: info.session_id.clone(),
            provider: info.provider.to_string(),
            cwd: info.cwd.clone(),
            child_pid: info.pid,
            ..Default::default()
        };
        Self::new(host, info)
    }

    /// What the scanner has not told us yet: a row for a host whose CLI has not written its registry
    /// entry (a Codex TUI before its first turn, a Claude that is still starting).
    pub fn placeholder(h: &HostRecord) -> SessionInfo {
        SessionInfo {
            provider: provider_of(&h.provider),
            pid: h.child_pid,
            session_id: h.session_id.clone(),
            cwd: h.cwd.clone(),
            status: if h.has_exited() { "exited".into() } else { String::new() },
            kind: "interactive".into(),
            started_at: Some(h.started_at),
            updated_at: Some(h.started_at),
            ..Default::default()
        }
    }

    /// The host id: what the row is kept by.
    pub fn id(&self) -> &str {
        &self.host.id
    }

    pub fn host(&self) -> &HostRecord {
        &self.host
    }

    pub fn info(&self) -> &SessionInfo {
        &self.info
    }

    pub fn env(&self) -> &Arc<RowEnv> {
        &self.env
    }

    /// Take the latest scan and the host record as it is on disk now: the host follows the session's
    /// id through /resume and /clear, and the row's group key has to follow with it. Returns the
    /// names of the displayed properties that changed.
    pub fn update(&mut self, info: SessionInfo, host: Option<&HostRecord>) -> Vec<&'static str> {
        let now = Utc::now();
        let before = self.tracked(now);
        self.info = info;
        if let Some(h) = host
            && h.id == self.host.id
        {
            self.host = h.clone();
        }
        if self.held.is_some() && self.has_taken_a_turn() {
            self.held = None;
            self.held_priority = None;
        }
        self.track_state(false);
        let after = self.tracked(now);
        before.iter().zip(after.iter()).filter(|(b, a)| b.1 != a.1).map(|(b, _)| b.0).collect()
    }

    fn tracked(&self, now: DateTime<Utc>) -> Vec<(&'static str, String)> {
        vec![
            ("Pid", self.pid().to_string()),
            ("Name", self.name()),
            ("Status", self.status().to_string()),
            ("State", self.state().to_string()),
            ("StateTooltip", self.state_tooltip().to_string()),
            ("IsUnread", self.is_unread().to_string()),
            ("SortPriority", self.sort_priority().to_string()),
            ("ShortId", self.short_id().to_string()),
            ("Model", self.model().to_string()),
            ("ModelChip", self.model_chip()),
            ("Effort", self.effort().to_string()),
            ("HasEffort", self.has_effort().to_string()),
            ("HasModel", self.has_model().to_string()),
            ("ModelTooltip", self.model_tooltip()),
            ("Provider", self.provider().to_string()),
            ("ProviderGlyph", self.provider_glyph().to_string()),
            ("IsCodex", self.is_codex().to_string()),
            ("ContextPct", self.context_pct().to_string()),
            ("ContextDisplay", self.context_display()),
            ("ContextTokensDisplay", self.context_tokens_display()),
            ("IdleDisplay", self.idle_display(now)),
            ("LastTool", self.last_tool().to_string()),
            ("Cwd", self.cwd().to_string()),
            ("Version", self.version().to_string()),
            ("ApiError", self.api_error().to_string()),
            ("RowTooltip", self.row_tooltip()),
            ("LastChanged", format!("{:?}", self.last_changed())),
            ("SubagentsActive", self.subagents_active().to_string()),
            ("HasActiveSubagents", self.has_active_subagents().to_string()),
            ("SubagentTooltip", self.subagent_tooltip()),
            ("IsBackgroundAgent", self.is_background_agent().to_string()),
            ("HostExited", self.host_exited().to_string()),
        ]
    }

    pub fn pid(&self) -> u32 {
        self.info.pid
    }

    pub fn name(&self) -> String {
        let s = &self.info;
        if self.is_background_agent() {
            companion_name(s.display_name())
        } else if !s.name.is_empty() {
            s.name.clone()
        } else if !s.title.is_empty() && !looks_like_id(&s.title) {
            title_marks::strip(&s.title)
        } else if !self.host.title.is_empty() && !looks_like_id(&self.host.title) {
            title_marks::strip(&self.host.title)
        } else if s.provider == SessionProvider::Codex {
            "Codex".into()
        } else if !s.session_id.is_empty() {
            s.short_id().to_string()
        } else {
            self.host.provider.clone()
        }
    }

    /// A thread another app is driving through the codex app server: live and worth listing, but it
    /// has no terminal window, so the row wears an agent badge.
    pub fn is_background_agent(&self) -> bool {
        self.info.kind == "companion"
    }

    pub fn status(&self) -> &str {
        &self.info.status
    }

    pub fn host_exited(&self) -> bool {
        self.host.has_exited()
    }

    /// A session whose own turn is over but whose subagents are still streaming, or whose Codex
    /// tasks are still running, is not done: it shows as Scheduled, since their end brings it back.
    /// A background shell does not: it counts in the badge only.
    pub fn state(&self) -> SessionState {
        if self.host.has_exited() {
            return SessionState::Idle;
        }
        if self.host.hibernated {
            return SessionState::Hibernated;
        }
        if self.info.api_error {
            return SessionState::Error;
        }
        let state = SessionState::from_status(&self.info.status);
        if matches!(state, SessionState::Completed | SessionState::Idle) && self.info.subagents_active + self.info.background_tasks > 0 {
            return SessionState::Scheduled;
        }
        state
    }

    /// What the status glyph means, for its tooltip.
    pub fn state_tooltip(&self) -> &'static str {
        if self.host.has_exited() {
            return "Ended";
        }
        if self.host.hibernated {
            return if self.is_unread() { "Hibernated · Unread" } else { "Hibernated" };
        }
        match self.state() {
            SessionState::Working => "Working",
            SessionState::Awaiting => "Awaiting you",
            SessionState::Scheduled => "Scheduled",
            SessionState::Completed => {
                if self.is_unread() {
                    "Unread"
                } else {
                    "Completed"
                }
            }
            SessionState::Error => "Error",
            SessionState::Hibernated => "Hibernated",
            SessionState::Idle => "Idle",
        }
    }

    /// When the row entered its current state. `last_changed` moves on every hook event, the idle
    /// notification a minute after a turn included, so it cannot say when the turn ended.
    pub fn state_since(&self) -> Option<DateTime<Utc>> {
        self.state_since
    }

    fn track_state(&mut self, force: bool) {
        let state = self.state();
        if !force && self.state_since.is_some() && state == self.state_for {
            if state == SessionState::Completed
                && self.held.is_none()
                && self.host.agent_status == "idle"
                && matches!(self.host.last_event.as_str(), "Stop" | "Interrupt")
                && let Some(host_at) = self.host.status_at
                && self.state_since.is_some_and(|since| host_at > since)
            {
                self.state_since = Some(host_at);
            }
            return;
        }
        self.state_for = state;
        self.state_since = self.last_changed();
    }

    /// This session's tab is the one in front of the deck: where typing goes.
    pub fn is_front(&self) -> bool {
        self.front
    }

    /// Returns whether it changed.
    pub fn set_front(&mut self, value: bool) -> bool {
        let changed = self.front != value;
        self.front = value;
        changed
    }

    /// Finished a turn since it was last in view: results are waiting.
    pub fn is_unread(&self) -> bool {
        if !matches!(self.state(), SessionState::Completed | SessionState::Hibernated) || self.host.has_exited() {
            return false;
        }
        match self.read_at {
            ReadMark::Unset => false,
            ReadMark::Never => self.state_since.is_some(),
            ReadMark::At(read) => self.state_since.is_some_and(|since| since > read),
        }
    }

    /// When the session was last in view; `None` for never. Returns whether the badge changed.
    pub fn set_read_at(&mut self, read_at_utc: Option<DateTime<Utc>>) -> bool {
        let was = self.is_unread();
        self.read_at = match read_at_utc {
            Some(at) => ReadMark::At(at),
            None => ReadMark::Never,
        };
        was != self.is_unread()
    }

    pub fn api_error(&self) -> bool {
        self.info.api_error
    }

    /// When the status last changed: secondary sort key (most-recent-first within each group).
    pub fn last_changed(&self) -> Option<DateTime<Utc>> {
        self.held.or(self.info.status_updated_at).or(self.info.updated_at)
    }

    /// The host has run a turn since it started; a resume or an idle notification is not one.
    fn has_taken_a_turn(&self) -> bool {
        TURN_EVENTS.contains(&self.host.last_event.as_str())
    }

    /// A session brought back in a new host (restart, reboot resume) reports its startup as a
    /// status change. Until it takes a turn, it keeps `settled_at`, the time it last settled before
    /// this host, so it keeps its place in its group.
    pub fn hold(&mut self, settled_at: Option<DateTime<Utc>>) {
        let Some(settled_at) = settled_at else {
            return;
        };
        if self.has_taken_a_turn() || settled_at >= self.host.started_at {
            return;
        }
        self.held = Some(settled_at);
        self.track_state(true);
    }

    /// This row stands for a session restarted out of the row that had `grouped_as`, `last_changed`
    /// and `sort_priority`. It keeps that row's place in the list until it takes a turn: a restart
    /// passes through starting-up states that would otherwise bounce the row between bands.
    pub fn inherit(&mut self, grouped_as: &str, last_changed: Option<DateTime<Utc>>, sort_priority: Option<i32>) {
        self.grouped_as = grouped_as.to_string();
        self.hold(last_changed);
        if self.held.is_some()
            && let Some(p) = sort_priority
        {
            self.held_priority = Some(p);
        }
    }

    /// What a group membership is keyed on: the conversation running in the pane once known, else the host.
    pub fn group_key(&self) -> String {
        let live = self.live_session_id();
        if live.is_empty() { self.host.id.clone() } else { live.to_string() }
    }

    /// The key by the host record alone; a membership stored under it moves to `group_key`.
    pub fn host_group_key(&self) -> String {
        if self.host.session_id.is_empty() { self.host.id.clone() } else { self.host.session_id.clone() }
    }

    /// `""` for ungrouped, which sorts first.
    pub fn group_name(&self) -> &str {
        &self.group_name
    }

    pub fn group_order(&self) -> i32 {
        self.group_order
    }

    /// Returns whether it changed.
    pub fn set_group(&mut self, name: &str, order: i32) -> bool {
        if self.group_name == name && self.group_order == order {
            return false;
        }
        self.group_name = name.to_string();
        self.group_order = order;
        true
    }

    /// Shell chains under the CLI, less the one that is a foreground Bash call in progress.
    fn background_shells(&self) -> i32 {
        let s = &self.info;
        if s.status == "busy" && s.last_tool.eq_ignore_ascii_case("Bash") {
            (s.background_shells - 1).max(0)
        } else {
            s.background_shells
        }
    }

    /// One badge for everything this session has running elsewhere: its own Task subagents, plus
    /// any headless Codex threads it started, plus background work.
    pub fn subagents_active(&self) -> i32 {
        let s = &self.info;
        s.subagents_active + s.background_tasks + s.background_work.max(self.background_shells())
    }

    pub fn has_active_subagents(&self) -> bool {
        self.subagents_active() > 0
    }

    pub fn subagent_tooltip(&self) -> String {
        let s = &self.info;
        let plural = |n: i32| if n == 1 { "" } else { "s" };
        let mut parts = Vec::new();
        if s.subagents_total > 0 {
            parts.push(format!(
                "{} subagent{} working · {} this session",
                s.subagents_active,
                plural(s.subagents_active),
                s.subagents_total
            ));
        }
        if s.background_tasks > 0 {
            parts.push(format!("{} Codex task{} running (no terminal)", s.background_tasks, plural(s.background_tasks)));
        }
        if s.background_work > 0 {
            parts.push(format!(
                "{} background task{} (shell, monitor or loop) still writing output",
                s.background_work,
                plural(s.background_work)
            ));
        }
        let shells = self.background_shells();
        if shells > 0 {
            parts.push(format!("{shells} background shell{} running", plural(shells)));
        }
        parts.join("\n")
    }

    /// Multi-line hover summary so anything odd can be eyeballed (model / context / cwd / ids).
    pub fn row_tooltip(&self) -> String {
        let s = &self.info;
        let model = if s.model.is_empty() { "—" } else { s.model.as_str() };
        let effort = if self.has_effort() { format!(" · {} effort", s.effort) } else { String::new() };
        let mut lines = vec![s.display_name().to_string(), format!("Model: {model}{effort}")];
        if self.is_background_agent() {
            lines.insert(1, "Background agent — driven by another app; no terminal window".into());
        }
        if self.host.has_exited() {
            lines.insert(1, "Session ended — click the X to remove".into());
        } else if self.host.hibernated {
            lines.insert(1, "Hibernated (0 MB) — send a message or click Wake to resume".into());
        }
        let api = if s.api_error { " · API ERROR" } else { "" };
        let tool = if self.last_tool().is_empty() { String::new() } else { format!(" · {}", self.last_tool()) };
        lines.push(format!(
            "Context: {}% ({} of {}k)",
            self.context_pct(),
            self.context_tokens_display(),
            self.window() / 1000
        ));
        lines.push(format!("Status: {}{api}{tool}", s.status));
        lines.push(format!("Folder: {}", s.cwd));
        lines.push(format!("{} · PID {} · {} · v{}", self.provider_name(), s.pid, self.short_id(), s.version));
        if self.update_pending() {
            lines.push(format!(
                "Update installed: v{} · restarts when idle, or right-click to restart now",
                (self.env.installed_version)(s.provider)
            ));
        }
        if self.host_behind() {
            let line = if self.host.is_chat() && self.host.protocol >= HostRecord::CURRENT_PROTOCOL {
                if (self.env.can_resume)(&self.transcript_path(), true) {
                    "Deck updated: this chat is missing newer features until it restarts · restarts when idle, or right-click to restart now"
                } else {
                    "Deck updated: this chat can show different things here and on the phone until it restarts · right-click to restart now"
                }
            } else {
                "Deck updated: this pane cannot open on the phone until it restarts · restarts when idle, or right-click to restart now"
            };
            lines.push(line.into());
        }
        if s.subagents_active > 0 {
            lines.push(format!("Subagents: {} working / {} this session", s.subagents_active, s.subagents_total));
        }
        if s.api_error && !s.error_text.is_empty() {
            lines.push(s.error_text.clone());
        }
        lines.join("\n")
    }

    pub fn sort_priority(&self) -> i32 {
        if let Some(p) = self.held_priority
            && self.held.is_some()
        {
            return p;
        }
        if self.host.has_exited() {
            return 8;
        }
        sort_priority_of(self.state())
    }

    pub fn short_id(&self) -> &str {
        self.info.short_id()
    }

    pub fn model(&self) -> &str {
        &self.info.model
    }

    pub fn model_chip(&self) -> String {
        model_chip(&self.info.model)
    }

    pub fn has_model(&self) -> bool {
        !self.info.model.is_empty()
    }

    /// Reasoning effort of the latest turn; empty means none was seen.
    pub fn effort(&self) -> &str {
        &self.info.effort
    }

    pub fn has_effort(&self) -> bool {
        !self.info.effort.is_empty()
    }

    pub fn model_tooltip(&self) -> String {
        if !self.has_model() {
            return String::new();
        }
        let effort = if self.has_effort() { format!(" · {} effort", self.info.effort) } else { String::new() };
        format!("{} · {}{effort}", self.provider_name(), self.info.model)
    }

    pub fn provider(&self) -> SessionProvider {
        self.info.provider
    }

    pub fn is_codex(&self) -> bool {
        self.info.provider == SessionProvider::Codex
    }

    pub fn provider_name(&self) -> &'static str {
        match self.info.provider {
            SessionProvider::Codex => "Codex",
            SessionProvider::Agy => "Antigravity",
            SessionProvider::OpenCode => "OpenCode",
            SessionProvider::Aeh => "AEH",
            SessionProvider::Claude => "Claude Code",
        }
    }

    /// Marker inside the model pill: shapes rather than letters, since two of the CLIs start with a C.
    pub fn provider_glyph(&self) -> &'static str {
        match self.info.provider {
            SessionProvider::Codex => "◆",
            SessionProvider::Agy => "◈",
            SessionProvider::OpenCode => "◇",
            SessionProvider::Aeh => "✦",
            SessionProvider::Claude => "✳",
        }
    }

    /// This session's context size: the model's own when known, otherwise the app-wide default.
    fn window(&self) -> i64 {
        if self.info.context_window > 0 { self.info.context_window } else { CONTEXT_WINDOW }
    }

    /// Rounded half away from zero (matching the status line), never above 100.
    pub fn context_pct(&self) -> i32 {
        let window = self.window();
        if window <= 0 {
            return 0;
        }
        (self.info.context_tokens as f64 * 100.0 / window as f64).round().min(100.0) as i32
    }

    pub fn context_display(&self) -> String {
        format!("{}%", self.context_pct())
    }

    pub fn context_tokens_display(&self) -> String {
        self.info.context_display()
    }

    pub fn idle_display(&self, now: DateTime<Utc>) -> String {
        humanize_idle(self.info.idle_seconds(now))
    }

    pub fn last_tool(&self) -> &str {
        &self.info.last_tool
    }

    pub fn cwd(&self) -> &str {
        &self.info.cwd
    }

    pub fn version(&self) -> &str {
        &self.info.version
    }

    /// The CLI on disk is newer than the one this session is running; a restart picks it up.
    pub fn update_pending(&self) -> bool {
        !self.host.has_exited() && !self.host.hibernated && (self.env.is_behind)(self.info.provider, &self.info.version)
    }

    /// The host runs from a copy older than this deck and lacks something the deck now relies on.
    pub fn host_behind(&self) -> bool {
        !self.host.has_exited() && !self.host.hibernated && is_behind(&self.host)
    }

    /// The host started with a different routing variable than the current Registry value.
    pub fn env_behind(&self) -> bool {
        !self.host.has_exited() && !self.host.hibernated && is_env_behind(&self.host, &self.env)
    }

    /// What an automatic restart for routing-env drift is recorded against, per provider.
    pub fn env_upkeep_target(&self) -> (String, String) {
        env_target(self.provider(), &self.host, &self.env)
    }

    /// What an automatic restart of this host is recorded against, so it happens once per thing to catch up to.
    pub fn host_upkeep_target(&self) -> (String, String) {
        upkeep_target(&self.host)
    }

    /// Restart means end the child and start the same session again; both CLIs need the id for that.
    pub fn can_restart(&self) -> bool {
        !self.live_session_id().is_empty()
    }

    /// The conversation actually running in the pane: the live process's registry entry wins over
    /// the host record.
    pub fn live_session_id(&self) -> &str {
        if self.info.session_id.is_empty() { &self.host.session_id } else { &self.info.session_id }
    }

    /// Where the CLI keeps this session's conversation, from the hook if the scanner has not said.
    pub fn transcript_path(&self) -> String {
        if self.info.transcript_path.is_empty() { self.host.transcript_path.clone() } else { self.info.transcript_path.clone() }
    }
}

pub fn sort_priority_of(state: SessionState) -> i32 {
    match state {
        SessionState::Error => 0,
        SessionState::Awaiting => 1,
        SessionState::Working => 2,
        SessionState::Scheduled => 3,
        SessionState::Completed => 4,
        SessionState::Idle => 5,
        SessionState::Hibernated => 6,
    }
}

/// The host's provider word as a `SessionProvider`; anything unknown (a shell) is Claude.
pub fn provider_of(host_provider: &str) -> SessionProvider {
    match host_provider.to_ascii_lowercase().as_str() {
        "codex" => SessionProvider::Codex,
        "agy" => SessionProvider::Agy,
        "opencode" => SessionProvider::OpenCode,
        "aeh" => SessionProvider::Aeh,
        _ => SessionProvider::Claude,
    }
}

/// A bare uuid or hex handle is not a name worth showing; the provider's word is.
pub(crate) fn looks_like_id(s: &str) -> bool {
    static ID: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^[0-9a-fA-F]{8}(-[0-9a-fA-F]{4}){3}-[0-9a-fA-F]{12}$|^[0-9a-fA-F]{12,}$").expect("valid id pattern")
    });
    ID.is_match(s.trim())
}

/// The Codex plugin names its threads "Codex Companion Task: <task>…"; the badge already says
/// "agent", so the row shows just the task text.
pub fn companion_name(name: &str) -> String {
    const PREFIX: &str = "Codex Companion Task";
    let mut n = name.trim().to_string();
    if n.len() >= PREFIX.len() && n.is_char_boundary(PREFIX.len()) && n[..PREFIX.len()].eq_ignore_ascii_case(PREFIX) {
        n = n[PREFIX.len()..].trim_start_matches([':', ' ']).to_string();
        if n.len() >= 6 && n.is_char_boundary(6) && n[..6].eq_ignore_ascii_case("<task>") {
            n = n[6..].to_string();
        }
        n = n.trim().to_string();
    }
    if n.is_empty() { "Codex agent".into() } else { n }
}

fn humanize_idle(sec: i64) -> String {
    if sec < 0 {
        String::new()
    } else if sec < 60 {
        format!("{sec}s")
    } else if sec < 3600 {
        format!("{}m", sec / 60)
    } else {
        format!("{}h {}m", sec / 3600, sec % 3600 / 60)
    }
}

fn title_case(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) => c.to_uppercase().collect::<String>() + &chars.as_str().to_lowercase(),
        None => String::new(),
    }
}

/// Model id to short pill text (`FriendlyModel`). The minor version is optional on purpose:
/// `claude-opus-4-8` is "Opus 4.8" and `claude-opus-5` is "Opus 5". A trailing date and a bracketed
/// variant (`claude-opus-5[1m]`) are ignored; the tooltip carries the full id.
pub fn model_chip(id: &str) -> String {
    static CLAUDE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)\b(opus|sonnet|haiku|fable)-(\d+)(?:-(\d+))?").expect("valid pattern"));
    static GPT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^gpt-([\d.]+)(?:-([a-z0-9]+))?$").expect("valid pattern"));
    static GEMINI: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)^gemini-([\d.]+)-([a-z]+)(?:-(?:low|medium|high|xhigh|max))?$").expect("valid pattern")
    });
    if id.is_empty() {
        return String::new();
    }
    let raw = match id.find('[') {
        Some(bracket) if bracket > 0 => &id[..bracket],
        _ => id,
    };
    if let Some(m) = CLAUDE.captures(raw) {
        let ver = match m.get(3) {
            Some(minor) => format!("{}.{}", &m[2], minor.as_str()),
            None => m[2].to_string(),
        };
        return format!("{} {ver}", title_case(&m[1]));
    }
    if let Some(m) = GPT.captures(raw) {
        return match m.get(2) {
            Some(variant) if !variant.as_str().is_empty() => title_case(variant.as_str()),
            _ => format!("GPT-{}", &m[1]),
        };
    }
    if let Some(m) = GEMINI.captures(raw) {
        return format!("{} {}", title_case(&m[2]), &m[1]);
    }
    raw.to_string()
}

/// The effort an Antigravity model id carries in its last segment, or empty.
pub fn effort_of_model(id: &str) -> String {
    static EFFORT: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)^gemini-[\d.]+-[a-z]+-(low|medium|high|xhigh|max)$").expect("valid pattern"));
    EFFORT.captures(id).map(|m| m[1].to_lowercase()).unwrap_or_default()
}

/// A host an update left behind: a terminal by its protocol, a chat also by what its chat side can do.
pub fn is_behind(host: &HostRecord) -> bool {
    host.protocol < HostRecord::CURRENT_PROTOCOL || (host.is_chat() && host.chat_revision < CHAT_REVISION)
}

/// Whether the host's routing variable differs from the current Registry value. Profile/wrapper
/// sessions manage their own endpoint and are excluded. For a host from before `RoutingEnv`, the
/// live host's environment block is read once; if unreadable, it is not behind.
pub fn is_env_behind(host: &HostRecord, env: &RowEnv) -> bool {
    if !host.profile.is_empty() {
        return false;
    }
    let name = (env.routing_var)(&host.provider);
    if name.is_empty() {
        return false;
    }
    let desired = env.routing_env_for(&host.provider);
    let actual = match &host.routing_env {
        Some(a) => a.clone(),
        None => {
            if host.host_pid == 0 {
                return false;
            }
            let Some(raw) = (env.legacy_routing)(host, &name) else {
                return false;
            };
            let trimmed = raw.trim();
            if trimmed.is_empty() { String::new() } else { format!("{name}={trimmed}") }
        }
    };
    actual != desired
}

pub fn env_target(provider: SessionProvider, host: &HostRecord, env: &RowEnv) -> (String, String) {
    let desired = env.routing_env_for(&host.provider);
    let target = if desired.is_empty() { "none".to_string() } else { desired };
    (ledger_env_kind(provider), format!("env-{target}"))
}

pub fn upkeep_target(host: &HostRecord) -> (String, String) {
    if host.is_chat() && host.protocol >= HostRecord::CURRENT_PROTOCOL {
        (LEDGER_CHAT_HOST.into(), format!("chat-host-{CHAT_REVISION}"))
    } else {
        (LEDGER_HOST_PROTOCOL.into(), format!("host-protocol-{}", HostRecord::CURRENT_PROTOCOL))
    }
}

/// `StringComparer.CurrentCulture` as far as names need it: letters without regard to case, then
/// lower case ahead of upper.
pub fn culture_cmp(a: &str, b: &str) -> Ordering {
    a.to_lowercase().cmp(&b.to_lowercase()).then_with(|| b.cmp(a))
}

/// The deck's row order: by group, then (by name) live before ended, or (by state) the state's
/// band, then name. Callers sort stably so rows that tie keep their first-seen order.
pub fn compare_rows(a: &SessionRow, b: &SessionRow, by_name: bool) -> Ordering {
    a.group_order()
        .cmp(&b.group_order())
        .then_with(|| {
            if by_name {
                a.host_exited().cmp(&b.host_exited())
            } else {
                a.sort_priority().cmp(&b.sort_priority())
            }
        })
        .then_with(|| culture_cmp(&a.name(), &b.name()))
}

#[cfg(test)]
mod tests {
    use chrono::{Duration, TimeZone};

    use super::*;

    fn with_model(model: &str, effort: &str, p: SessionProvider) -> SessionRow {
        SessionRow::from_info(SessionInfo {
            session_id: "x".into(),
            model: model.into(),
            effort: effort.into(),
            provider: p,
            ..Default::default()
        })
    }

    #[test]
    fn claude_model_ids_shorten_to_family_and_version() {
        for (id, expected) in [
            ("claude-opus-4-8", "Opus 4.8"),
            ("claude-opus-5", "Opus 5"),
            ("claude-fable-5", "Fable 5"),
            ("claude-sonnet-5", "Sonnet 5"),
            ("claude-haiku-4-5-20251001", "Haiku 4.5"),
            ("claude-opus-5[1m]", "Opus 5"),
        ] {
            assert_eq!(with_model(id, "", SessionProvider::Claude).model_chip(), expected, "{id}");
        }
    }

    #[test]
    fn codex_model_ids_prefer_the_named_variant() {
        for (id, expected) in [("gpt-5.6-sol", "Sol"), ("gpt-5.6-codex", "Codex"), ("gpt-5.6", "GPT-5.6")] {
            assert_eq!(with_model(id, "", SessionProvider::Codex).model_chip(), expected, "{id}");
        }
    }

    #[test]
    fn antigravity_model_ids_shorten_to_variant_and_version_and_carry_their_effort() {
        for (id, chip, effort) in [
            ("gemini-4-argon-medium", "Argon 4", "medium"),
            ("gemini-3.5-flash-high", "Flash 3.5", "high"),
            ("gemini-3.5-flash", "Flash 3.5", ""),
        ] {
            assert_eq!(with_model(id, "", SessionProvider::Agy).model_chip(), chip);
            assert_eq!(effort_of_model(id), effort);
        }
        assert_eq!(effort_of_model("GEMINI-4-ARGON-MAX"), "max");
    }

    #[test]
    fn a_host_from_before_the_current_protocol_is_behind_until_it_exits() {
        let info = SessionInfo { session_id: "s1".into(), kind: "interactive".into(), ..Default::default() };
        let host = |protocol: i32, exited: bool| HostRecord {
            id: "h".into(),
            session_id: "s1".into(),
            protocol,
            exit_code: exited.then_some(0),
            exited_at: exited.then(Utc::now),
            ..Default::default()
        };
        assert!(SessionRow::new(host(3, false), info.clone()).host_behind());
        assert!(!SessionRow::new(host(HostRecord::CURRENT_PROTOCOL, false), info.clone()).host_behind());
        assert!(!SessionRow::new(host(3, true), info).host_behind());
    }

    #[test]
    fn a_chat_host_is_also_behind_by_what_its_chat_side_can_do_and_is_caught_up_once_per_revision() {
        let info = SessionInfo { session_id: "s1".into(), kind: "interactive".into(), ..Default::default() };
        let protocol = HostRecord::CURRENT_PROTOCOL;
        let chat = |chat_revision: i32, p: i32| HostRecord {
            id: "h".into(),
            session_id: "s1".into(),
            protocol: p,
            kind: "chat".into(),
            chat_revision,
            ..Default::default()
        };
        assert!(SessionRow::new(chat(0, protocol), info.clone()).host_behind());
        assert!(SessionRow::new(chat(CHAT_REVISION - 1, protocol), info.clone()).host_behind());
        assert!(!SessionRow::new(chat(CHAT_REVISION, protocol), info.clone()).host_behind());
        let mut ended = chat(0, protocol);
        ended.exit_code = Some(0);
        assert!(!SessionRow::new(ended, info.clone()).host_behind());
        let terminal = HostRecord { id: "h".into(), session_id: "s1".into(), protocol, ..Default::default() };
        assert!(!SessionRow::new(terminal, info.clone()).host_behind());

        assert_eq!(
            SessionRow::new(chat(0, protocol), info.clone()).host_upkeep_target(),
            (LEDGER_CHAT_HOST.to_string(), format!("chat-host-{CHAT_REVISION}"))
        );
        let old = HostRecord { id: "h".into(), session_id: "s1".into(), protocol: 3, ..Default::default() };
        assert_eq!(
            SessionRow::new(old, info.clone()).host_upkeep_target(),
            (LEDGER_HOST_PROTOCOL.to_string(), format!("host-protocol-{protocol}"))
        );
        assert_eq!(
            SessionRow::new(chat(0, protocol - 1), info).host_upkeep_target(),
            (LEDGER_HOST_PROTOCOL.to_string(), format!("host-protocol-{protocol}"))
        );
        assert_ne!(LEDGER_CHAT_HOST, LEDGER_HOST_PROTOCOL);
    }

    #[test]
    fn an_unrecognised_model_id_is_shown_as_is_and_no_model_means_no_pill() {
        assert_eq!(with_model("some-new-model", "", SessionProvider::Claude).model_chip(), "some-new-model");
        let row = with_model("", "", SessionProvider::Claude);
        assert!(!row.has_model());
        assert_eq!(row.model_chip(), "");
        assert_eq!(row.model_tooltip(), "");
    }

    #[test]
    fn effort_shows_only_when_the_cli_reports_one_and_reaches_the_model_tooltip() {
        assert!(with_model("gpt-5.6-sol", "ultra", SessionProvider::Codex).has_effort());
        assert!(with_model("claude-opus-5", "max", SessionProvider::Claude).has_effort());
        assert!(!with_model("claude-opus-5", "", SessionProvider::Claude).has_effort());
        assert_eq!(
            with_model("claude-fable-5", "max", SessionProvider::Claude).model_tooltip(),
            "Claude Code · claude-fable-5 · max effort"
        );
    }

    #[test]
    fn provider_marks_differ_so_the_two_clis_are_distinguishable() {
        let claude = with_model("claude-opus-5", "", SessionProvider::Claude);
        let codex = with_model("gpt-5.6-sol", "ultra", SessionProvider::Codex);
        assert_ne!(claude.provider_glyph(), codex.provider_glyph());
        assert!(!claude.is_codex());
        assert!(codex.is_codex());
    }

    #[test]
    fn update_with_identical_data_changes_nothing() {
        let info = || SessionInfo { session_id: "x".into(), pid: 1, status: "busy".into(), model: "claude-opus-5".into(), ..Default::default() };
        let mut row = SessionRow::from_info(info());
        assert!(row.update(info(), None).is_empty());
    }

    #[test]
    fn update_with_a_status_change_reports_the_state_and_sort_properties() {
        let info = |status: &str| SessionInfo {
            session_id: "x".into(),
            pid: 1,
            status: status.into(),
            model: "claude-opus-5".into(),
            ..Default::default()
        };
        let mut row = SessionRow::from_info(info("busy"));
        let changed = row.update(info("waiting"), None);
        for name in ["Status", "State", "SortPriority"] {
            assert!(changed.contains(&name), "{name} in {changed:?}");
        }
        assert!(!changed.contains(&"Name"));
        assert!(!changed.contains(&"ContextPct"));
    }

    #[test]
    fn context_pct_uses_the_sessions_own_window_when_it_reports_one() {
        let codex = SessionRow::from_info(SessionInfo {
            session_id: "c".into(),
            provider: SessionProvider::Codex,
            model: "gpt-5.6-sol".into(),
            context_tokens: 129_200,
            context_window: 258_400,
            ..Default::default()
        });
        assert_eq!(codex.context_pct(), 50);
        let claude = SessionRow::from_info(SessionInfo {
            session_id: "a".into(),
            model: "claude-opus-5".into(),
            context_tokens: 500_000,
            ..Default::default()
        });
        assert_eq!(claude.context_pct(), 50);
        let half = SessionRow::from_info(SessionInfo { session_id: "h".into(), context_tokens: 5, context_window: 1000, ..Default::default() });
        assert_eq!(half.context_pct(), 1);
        let over = SessionRow::from_info(SessionInfo { session_id: "o".into(), context_tokens: 3_000_000, ..Default::default() });
        assert_eq!(over.context_pct(), 100);
    }

    #[test]
    fn a_name_falls_back_from_the_cli_name_to_titles_without_marks_to_the_provider() {
        let named = |name: &str, title: &str, host_title: &str, session: &str, provider: SessionProvider| {
            let info = SessionInfo { session_id: session.into(), name: name.into(), title: title.into(), provider, ..Default::default() };
            let host = HostRecord { id: "h".into(), title: host_title.into(), provider: provider.to_string(), ..Default::default() };
            SessionRow::new(host, info).name()
        };
        assert_eq!(named("set", "✳ title", "", "s1234567890", SessionProvider::Claude), "set");
        assert_eq!(named("", "✳ local chess", "", "s1234567890", SessionProvider::Claude), "local chess");
        assert_eq!(named("", "0b341f64-fa57-447d-9714-69ffdcf01e2d", "◆ pane", "", SessionProvider::Claude), "pane");
        assert_eq!(named("", "", "", "", SessionProvider::Codex), "Codex");
        assert_eq!(named("", "", "deadbeefdeadbeef", "abcdefghij", SessionProvider::Claude), "abcdefgh");
        assert_eq!(named("", "", "", "", SessionProvider::Agy), "Agy");
    }

    #[test]
    fn a_companion_thread_shows_its_task_text() {
        assert_eq!(companion_name("Codex Companion Task: <task>review the diff"), "review the diff");
        assert_eq!(companion_name("codex companion task:"), "Codex agent");
        assert_eq!(companion_name("plain"), "plain");
        let row = SessionRow::from_info(SessionInfo {
            session_id: "c1".into(),
            name: "Codex Companion Task: review".into(),
            kind: "companion".into(),
            provider: SessionProvider::Codex,
            ..Default::default()
        });
        assert!(row.is_background_agent());
        assert_eq!(row.name(), "review");
        assert!(row.row_tooltip().contains("Background agent"));
    }

    #[test]
    fn turn_end_with_subagents_running_is_scheduled_but_a_background_shell_is_not() {
        let row = |subagents: i32, shells: i32, status: &str, tool: &str| {
            SessionRow::from_info(SessionInfo {
                session_id: "s".into(),
                status: status.into(),
                last_tool: tool.into(),
                subagents_active: subagents,
                background_shells: shells,
                ..Default::default()
            })
        };
        assert_eq!(row(2, 0, "idle", "").state(), SessionState::Scheduled);
        assert_eq!(row(0, 1, "idle", "").state(), SessionState::Completed);
        assert_eq!(row(0, 1, "idle", "").subagents_active(), 1);
        assert_eq!(row(0, 1, "busy", "bash").subagents_active(), 0);
        assert_eq!(row(0, 2, "idle", "").subagent_tooltip(), "2 background shells running");
    }

    #[test]
    fn env_behind_compares_the_hosts_routing_with_the_registry_and_skips_profiles() {
        let env = RowEnv {
            routing_var: Arc::new(|p| if p == "Agy" { "CLOUD_CODE_URL".into() } else { String::new() }),
            read_current: Arc::new(|_| Some(" https://new ".into())),
            legacy_routing: Arc::new(|_, _| Some("https://old".into())),
            ..Default::default()
        };
        let host = |routing: Option<&str>, profile: &str, pid: u32| HostRecord {
            id: "h".into(),
            provider: "Agy".into(),
            routing_env: routing.map(str::to_string),
            profile: profile.into(),
            host_pid: pid,
            ..Default::default()
        };
        assert!(!is_env_behind(&host(Some("CLOUD_CODE_URL=https://new"), "", 1), &env));
        assert!(is_env_behind(&host(Some(""), "", 1), &env));
        assert!(!is_env_behind(&host(Some(""), "heretic", 1), &env));
        assert!(is_env_behind(&host(None, "", 1), &env));
        assert!(!is_env_behind(&host(None, "", 0), &env));
        assert!(!is_env_behind(&HostRecord { provider: "Shell".into(), routing_env: Some("x".into()), ..Default::default() }, &env));
        assert_eq!(
            env_target(SessionProvider::Agy, &host(None, "", 1), &env),
            ("env-Agy".to_string(), "env-CLOUD_CODE_URL=https://new".to_string())
        );
        assert_eq!(env_target(SessionProvider::Agy, &host(None, "", 1), &RowEnv::default()).1, "env-none");
    }

    // ---------------- read marks on rows (ReadLedgerTests) ----------------

    fn at(minutes: i64) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 10, 4, 9, 0, 0).unwrap() + Duration::minutes(minutes)
    }

    fn completed_info(id: &str, status: &str, finished: DateTime<Utc>) -> SessionInfo {
        SessionInfo {
            session_id: id.into(),
            status: status.into(),
            status_updated_at: Some(finished),
            updated_at: Some(finished),
            kind: "interactive".into(),
            name: id.into(),
            ..Default::default()
        }
    }

    #[test]
    fn a_row_badges_when_it_completed_after_the_read_mark_and_not_otherwise() {
        let mut row = SessionRow::from_info(completed_info("s1", "idle", at(10)));
        assert!(!row.is_unread());
        assert!(row.set_read_at(None));
        assert!(row.is_unread());
        assert_eq!(row.state_tooltip(), "Unread");
        assert!(row.set_read_at(Some(at(12))));
        assert!(!row.is_unread());
        assert_eq!(row.state_tooltip(), "Completed");
        assert!(row.set_read_at(Some(at(8))));
        assert!(row.is_unread());
        assert!(!row.set_read_at(Some(at(9))));
    }

    #[test]
    fn working_awaiting_and_ended_rows_never_badge() {
        for status in ["busy", "waiting", "exited"] {
            let mut row = SessionRow::from_info(completed_info("w", status, at(10)));
            row.set_read_at(None);
            assert!(!row.is_unread(), "{status}");
        }
    }

    #[test]
    fn a_viewed_session_that_works_again_and_finishes_out_of_sight_is_unread_again() {
        let mut row = SessionRow::from_info(completed_info("s1", "idle", at(10)));
        row.set_read_at(Some(at(11)));
        assert!(!row.is_unread());
        row.update(completed_info("s1", "busy", at(20)), None);
        assert!(!row.is_unread());
        row.update(completed_info("s1", "idle", at(25)), None);
        assert!(row.is_unread());
    }

    #[test]
    fn the_idle_notification_a_minute_after_a_turn_does_not_make_a_viewed_session_unread() {
        let mut row = SessionRow::from_info(completed_info("s1", "idle", at(10)));
        row.set_read_at(Some(at(11)));
        row.update(completed_info("s1", "idle", at(12)), None);
        assert!(!row.is_unread());
        assert_eq!(row.state_since(), Some(at(10)));
    }

    #[test]
    fn a_same_state_host_stop_with_newer_status_time_marks_a_viewed_session_unread() {
        let host = |event: &str, status_at: DateTime<Utc>| HostRecord {
            id: "h1".into(),
            session_id: "s1".into(),
            provider: "Agy".into(),
            kind: "chat".into(),
            agent_status: "idle".into(),
            last_event: event.into(),
            status_at: Some(status_at),
            started_at: at(0),
            ..Default::default()
        };
        let info = |updated: DateTime<Utc>| SessionInfo { provider: SessionProvider::Agy, name: "agy".into(), ..completed_info("s1", "idle", updated) };
        let mut row = SessionRow::new(host("Stop", at(10)), info(at(10)));
        row.set_read_at(Some(at(11)));
        assert!(!row.is_unread());

        row.update(info(at(12)), Some(&host("Notification", at(10))));
        assert!(!row.is_unread());
        assert_eq!(row.state_since(), Some(at(10)));

        row.update(info(at(13)), Some(&host("Stop", at(13))));
        assert!(row.is_unread());
        assert_eq!(row.state_since(), Some(at(13)));
    }

    #[test]
    fn a_held_restart_time_is_the_time_the_session_finished() {
        let host = HostRecord { id: "h1".into(), session_id: "s1".into(), started_at: at(9), last_event: "SessionStart".into(), ..Default::default() };
        let mut row = SessionRow::new(host, completed_info("s1", "idle", at(10)));
        row.hold(Some(at(3)));
        assert_eq!(row.state_since(), Some(at(3)));
        assert_eq!(row.last_changed(), Some(at(3)));
        row.set_read_at(Some(at(5)));
        assert!(!row.is_unread());
        row.hold(None);
        assert_eq!(row.last_changed(), Some(at(3)));
    }

    #[test]
    fn an_inherited_place_holds_until_the_session_takes_a_turn() {
        let host = |event: &str| HostRecord { id: "h2".into(), session_id: "s1".into(), started_at: at(9), last_event: event.into(), ..Default::default() };
        let mut row = SessionRow::new(host("SessionStart"), completed_info("s1", "busy", at(10)));
        row.inherit("s1", Some(at(3)), Some(4));
        assert_eq!((row.grouped_as.as_str(), row.sort_priority(), row.last_changed()), ("s1", 4, Some(at(3))));
        row.update(completed_info("s1", "busy", at(11)), Some(&host("UserPromptSubmit")));
        assert_eq!((row.sort_priority(), row.last_changed()), (2, Some(at(11))));
    }

    // ---------------- live order (LiveSortToggleTests) ----------------

    fn ordered(rows: &mut [SessionRow]) -> Vec<String> {
        rows.sort_by(|a, b| compare_rows(a, b, false));
        rows.iter().map(SessionRow::name).collect()
    }

    #[test]
    fn a_priority_change_moves_the_row_within_its_group() {
        let row = |group: i32, name: &str, status: &str| {
            let mut r = SessionRow::from_info(SessionInfo { session_id: name.into(), name: name.into(), status: status.into(), ..Default::default() });
            r.set_group(if group == 0 { "side" } else { "tr" }, group);
            r
        };
        let mut rows = vec![row(0, "chess database", "idle"), row(0, "flashpad", "idle"), row(0, "local chess", "idle"), row(1, "sweep", "idle")];
        assert_eq!(ordered(&mut rows), vec!["chess database", "flashpad", "local chess", "sweep"]);
        rows[2].update(SessionInfo { session_id: "local chess".into(), name: "local chess".into(), status: "busy".into(), ..Default::default() }, None);
        assert_eq!(ordered(&mut rows), vec!["local chess", "chess database", "flashpad", "sweep"]);
    }

    #[test]
    fn names_order_without_regard_to_case_lower_case_first() {
        let mut names = vec!["zeta", "Alpha", "alpha", "beta"];
        names.sort_by(|a, b| culture_cmp(a, b));
        assert_eq!(names, vec!["alpha", "Alpha", "beta", "zeta"]);
    }

    #[test]
    fn a_placeholder_is_what_the_host_record_says() {
        let host = HostRecord {
            id: "h".into(),
            session_id: "s".into(),
            provider: "codex".into(),
            child_pid: 42,
            cwd: r"C:\x".into(),
            exit_code: Some(1),
            started_at: at(1),
            ..Default::default()
        };
        let p = SessionRow::placeholder(&host);
        assert_eq!(
            (p.provider, p.pid, p.session_id.as_str(), p.cwd.as_str(), p.status.as_str(), p.kind.as_str(), p.updated_at),
            (SessionProvider::Codex, 42, "s", r"C:\x", "exited", "interactive", Some(at(1)))
        );
        assert_eq!(provider_of("OpenCode"), SessionProvider::OpenCode);
        assert_eq!(provider_of("Shell"), SessionProvider::Claude);
    }
}
