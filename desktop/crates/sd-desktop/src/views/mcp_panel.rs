use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use chrono::Utc;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, App, Context, Div, Entity, FocusHandle, FontWeight, Hsla, KeyDownEvent, SharedString, Subscription,
    Window, div, px,
};
use sd_chat_core::slash::parse_shell_args;
use sd_protocol::{McpMutateRequest, McpScope, McpServerStatus, McpSnapshot, McpTransport};
use serde_json::{Value, json};

use super::modals::{Tone, button, dot, is_escape, pill, tip};
use crate::state::{AppActionSink, AppCommand, AppState};
use crate::theme::DeckPalette;

const TOOL_FILTER_FROM: usize = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StatusTone {
    Ok,
    Warn,
    Bad,
    Muted,
    Info,
}

/// `mcpStatusInfo` in chat.js, for a server Antigravity's config describes.
pub fn agy_status(status: McpServerStatus) -> (&'static str, StatusTone) {
    match status {
        McpServerStatus::Reachable => ("Reachable", StatusTone::Ok),
        McpServerStatus::Authenticated => ("Signed in", StatusTone::Ok),
        McpServerStatus::NeedsAuth => ("Needs auth", StatusTone::Warn),
        McpServerStatus::Unreachable => ("Unreachable", StatusTone::Bad),
        McpServerStatus::Error => ("Error", StatusTone::Bad),
        McpServerStatus::Disabled => ("Disabled", StatusTone::Muted),
        McpServerStatus::Shadowed => ("Shadowed", StatusTone::Muted),
        McpServerStatus::Configured | McpServerStatus::Unknown => ("Configured", StatusTone::Info),
    }
}

/// A live Claude or Codex server's status word (`connected`, `needs-auth`, `notLoggedIn`, `failed`, ...).
pub fn live_status(status: &str, needs_auth: bool, disabled: bool) -> (&'static str, StatusTone) {
    let s = status.to_ascii_lowercase().replace(['-', '_'], "");
    match s.as_str() {
        _ if disabled || s == "disabled" => ("Disabled", StatusTone::Muted),
        "connected" | "loggedin" | "authenticated" => ("Connected", StatusTone::Ok),
        "needsauth" | "notloggedin" | "expired" => ("Needs auth", StatusTone::Warn),
        _ if needs_auth => ("Needs auth", StatusTone::Warn),
        "failed" | "error" => ("Error", StatusTone::Bad),
        "pending" | "connecting" => ("Connecting", StatusTone::Info),
        _ => ("Unknown", StatusTone::Info),
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ToolView {
    pub name: String,
    pub summary: String,
    pub disabled: bool,
    pub eager: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServerView {
    pub name: String,
    pub scope: String,
    pub plugin: String,
    pub transport: String,
    pub target: String,
    pub editable: bool,
    pub disabled: bool,
    pub shadowed: bool,
    pub needs_auth: bool,
    pub has_oauth_token: bool,
    pub has_manual_oauth: bool,
    pub has_headers: bool,
    pub auth_provider_type: String,
    pub status_label: &'static str,
    pub tone: StatusTone,
    pub status_detail: String,
    pub timeout_seconds: Option<i32>,
    pub header_keys: Vec<String>,
    pub env_keys: Vec<String>,
    pub tools: Vec<ToolView>,
    pub tools_cached_at: Option<String>,
    pub can_toggle: bool,
    pub can_reconnect: bool,
}

impl ServerView {
    pub fn key(&self) -> String {
        format!("{}:{}", self.scope, self.name)
    }

    pub fn scope_label(&self) -> String {
        if self.scope == "plugin" && !self.plugin.is_empty() { format!("Plugin: {}", self.plugin) } else { self.scope.clone() }
    }

    /// Whether the AGY CLI can run an OAuth sign-in for it: plain HTTP with no headers or provider of its own.
    pub fn can_oauth(&self) -> bool {
        self.transport == "http" && !self.disabled && !self.shadowed && !self.has_headers && self.auth_provider_type.is_empty()
    }

    pub fn detail(&self) -> String {
        let mut parts = Vec::new();
        if !self.status_detail.is_empty() {
            parts.push(self.status_detail.clone());
        }
        if let Some(t) = self.timeout_seconds.filter(|t| *t != 0) {
            parts.push(format!("timeout {t}s"));
        }
        if !self.header_keys.is_empty() {
            parts.push(format!("headers: {}", self.header_keys.join(", ")));
        }
        if !self.env_keys.is_empty() {
            parts.push(format!("env: {}", self.env_keys.join(", ")));
        }
        if self.has_manual_oauth {
            parts.push("custom OAuth client".into());
        }
        parts.join(" · ")
    }

    pub fn tools_label(&self) -> String {
        let active = self.tools.iter().filter(|t| !t.disabled).count();
        let eager = self.tools.iter().filter(|t| t.eager && !t.disabled).count();
        let eager = if eager > 0 { format!(", {eager} eager") } else { String::new() };
        format!("Tools ({active}/{} cached{eager})", self.tools.len())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Source {
    Agy,
    Live { agent: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PanelData {
    pub source: Source,
    pub global_config_path: String,
    pub has_global_config: bool,
    pub workspace_config_path: String,
    pub has_workspace_config: bool,
    pub servers: Vec<ServerView>,
    pub orphaned_caches: Vec<String>,
    pub can_toggle: bool,
    pub can_reconnect: bool,
}

impl PanelData {
    pub fn from_agy(s: &McpSnapshot) -> Self {
        let servers = s
            .servers
            .iter()
            .map(|srv| {
                let (status_label, tone) = agy_status(srv.status);
                ServerView {
                    name: srv.name.clone(),
                    scope: srv.scope.clone(),
                    plugin: srv.plugin.clone(),
                    transport: srv.transport.clone(),
                    target: srv.target.clone(),
                    editable: srv.editable,
                    disabled: srv.disabled,
                    shadowed: srv.shadowed,
                    needs_auth: srv.needs_auth,
                    has_oauth_token: srv.has_oauth_token,
                    has_manual_oauth: srv.has_manual_oauth,
                    has_headers: srv.has_headers,
                    auth_provider_type: srv.auth_provider_type.clone(),
                    status_label,
                    tone,
                    status_detail: srv.status_detail.clone(),
                    timeout_seconds: srv.timeout_seconds,
                    header_keys: srv.header_keys.clone(),
                    env_keys: srv.env_keys.clone(),
                    tools: srv
                        .tools
                        .iter()
                        .map(|t| ToolView { name: t.name.clone(), summary: t.summary.clone(), disabled: t.disabled, eager: t.eager })
                        .collect(),
                    tools_cached_at: srv.tools_cached_at.clone(),
                    can_toggle: false,
                    can_reconnect: false,
                }
            })
            .collect();
        Self {
            source: Source::Agy,
            global_config_path: s.global_config_path.clone(),
            has_global_config: s.has_global_config,
            workspace_config_path: s.workspace_config_path.clone(),
            has_workspace_config: s.has_workspace_config,
            servers,
            orphaned_caches: s.orphaned_caches.clone(),
            can_toggle: false,
            can_reconnect: false,
        }
    }

    /// A host's `{type:"mcp"}` reply (`ChatStream.ClaudeMcpFrame`, `CodexChat`): `Err` carries its error.
    pub fn from_live(v: &Value) -> Result<Self, String> {
        let text = |o: &Value, k: &str| o.get(k).and_then(Value::as_str).unwrap_or_default().to_string();
        let flag = |o: &Value, k: &str| o.get(k).and_then(Value::as_bool).unwrap_or(false);
        if !v.get("ok").and_then(Value::as_bool).unwrap_or(false) {
            let error = text(v, "error");
            return Err(if error.is_empty() { "MCP request failed.".into() } else { error });
        }
        let servers = v
            .get("servers")
            .and_then(Value::as_array)
            .map(|list| {
                list.iter()
                    .filter(|s| !text(s, "name").is_empty())
                    .map(|s| {
                        let disabled = flag(s, "disabled");
                        let needs_auth = flag(s, "needsAuth");
                        let (status_label, tone) = live_status(&text(s, "status"), needs_auth, disabled);
                        let url = text(s, "url");
                        let command = text(s, "command");
                        ServerView {
                            name: text(s, "name"),
                            scope: text(s, "scope"),
                            plugin: String::new(),
                            transport: text(s, "transport"),
                            target: if url.is_empty() { command } else { url },
                            editable: flag(s, "editable"),
                            disabled,
                            shadowed: false,
                            needs_auth,
                            has_oauth_token: false,
                            has_manual_oauth: false,
                            has_headers: false,
                            auth_provider_type: String::new(),
                            status_label,
                            tone,
                            status_detail: text(s, "error"),
                            timeout_seconds: None,
                            header_keys: Vec::new(),
                            env_keys: Vec::new(),
                            tools: s
                                .get("tools")
                                .and_then(Value::as_array)
                                .map(|ts| {
                                    ts.iter()
                                        .filter_map(|t| {
                                            let name = t.as_str().map(str::to_string).unwrap_or_else(|| text(t, "name"));
                                            (!name.is_empty()).then(|| ToolView {
                                                name,
                                                summary: first_line(&text(t, "description"), 160),
                                                ..ToolView::default()
                                            })
                                        })
                                        .collect()
                                })
                                .unwrap_or_default(),
                            tools_cached_at: None,
                            can_toggle: flag(s, "canToggle"),
                            can_reconnect: flag(s, "canReconnect"),
                        }
                    })
                    .collect()
            })
            .unwrap_or_default();
        Ok(Self {
            source: Source::Live { agent: text(v, "agent") },
            global_config_path: String::new(),
            has_global_config: false,
            workspace_config_path: String::new(),
            has_workspace_config: false,
            servers,
            orphaned_caches: Vec::new(),
            can_toggle: flag(v, "canToggle"),
            can_reconnect: flag(v, "canReconnect"),
        })
    }

    pub fn is_live(&self) -> bool {
        matches!(self.source, Source::Live { .. })
    }

    pub fn agent(&self) -> &str {
        match &self.source {
            Source::Agy => "Antigravity",
            Source::Live { agent } if !agent.is_empty() => agent,
            Source::Live { .. } => "Agent",
        }
    }

    pub fn summary(&self) -> String {
        let enabled = self.servers.iter().filter(|s| !s.disabled && !s.shadowed).count();
        let needs = self.servers.iter().filter(|s| s.needs_auth).count();
        if needs > 0 { format!("{enabled} enabled · {needs} needs auth") } else { format!("{enabled} enabled") }
    }
}

fn first_line(text: &str, most: usize) -> String {
    let line = text.lines().next().unwrap_or_default().trim();
    if line.chars().count() <= most { line.to_string() } else { line.chars().take(most).collect() }
}

pub fn scope_of(scope: &str) -> Option<McpScope> {
    match scope {
        "workspace" => Some(McpScope::Workspace),
        "global" => Some(McpScope::Global),
        _ => None,
    }
}

pub fn toggle_request(srv: &ServerView) -> McpMutateRequest {
    McpMutateRequest::Toggle { name: srv.name.clone(), scope: scope_of(&srv.scope), disabled: !srv.disabled }
}

pub fn remove_request(srv: &ServerView) -> McpMutateRequest {
    McpMutateRequest::Remove { name: srv.name.clone(), scope: scope_of(&srv.scope) }
}

pub fn tool_toggle_request(srv: &ServerView, tool: &ToolView) -> McpMutateRequest {
    McpMutateRequest::ToggleTool { name: srv.name.clone(), scope: scope_of(&srv.scope), tool: tool.name.clone(), enabled: tool.disabled }
}

pub fn tool_eager_request(srv: &ServerView, tool: &ToolView) -> McpMutateRequest {
    McpMutateRequest::ToggleEager { name: srv.name.clone(), scope: scope_of(&srv.scope), tool: tool.name.clone(), eager: !tool.eager }
}

pub fn live_status_request() -> Value {
    json!({ "action": "status" })
}

pub fn live_reload_request() -> Value {
    json!({ "action": "reload" })
}

pub fn live_toggle_request(srv: &ServerView) -> Value {
    json!({ "action": "toggle", "name": srv.name, "enabled": srv.disabled })
}

pub fn live_reconnect_request(srv: &ServerView) -> Value {
    json!({ "action": "reconnect", "name": srv.name })
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AddForm {
    pub name: String,
    pub workspace: bool,
    pub stdio: bool,
    pub url: String,
    pub command: String,
    pub args: String,
    pub timeout: String,
}

/// The `add` the form asks for. Workspace scope falls back to global when the session has no workspace folder.
pub fn add_request(form: &AddForm, has_workspace: bool) -> Result<McpMutateRequest, String> {
    let name = form.name.trim();
    if name.is_empty() {
        return Err("Give the server a name.".into());
    }
    let (url, command, args) = if form.stdio {
        let command = form.command.trim();
        if command.is_empty() {
            return Err("Enter the command that starts the server.".into());
        }
        (String::new(), command.to_string(), parse_shell_args(form.args.trim()))
    } else {
        let url = form.url.trim();
        if url.is_empty() {
            return Err("Enter the server URL.".into());
        }
        (url.to_string(), String::new(), Vec::new())
    };
    let timeout_seconds = form.timeout.trim().parse::<f64>().ok().filter(|t| t.is_finite() && *t != 0.0).map(|t| t.trunc() as i32);
    Ok(McpMutateRequest::Add {
        name: name.into(),
        scope: Some(if form.workspace && has_workspace { McpScope::Workspace } else { McpScope::Global }),
        transport: Some(if form.stdio { McpTransport::Stdio } else { McpTransport::Http }),
        url,
        command,
        args,
        timeout_seconds,
        headers: Default::default(),
        env: Default::default(),
    })
}

/// The first press arms a card's Remove; a second press on the same card fires it.
pub fn press_remove(armed: &mut Option<String>, key: &str) -> bool {
    if armed.as_deref() == Some(key) {
        *armed = None;
        true
    } else {
        *armed = Some(key.to_string());
        false
    }
}

pub fn filter_tools<'a>(tools: &'a [ToolView], query: &str) -> Vec<&'a ToolView> {
    let q = query.trim().to_lowercase();
    tools.iter().filter(|t| q.is_empty() || format!("{} {}", t.name, t.summary).to_lowercase().contains(&q)).collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FormField {
    Name,
    Url,
    Command,
    Args,
    Timeout,
}

type Callback = Arc<dyn Fn() + Send + Sync>;
type MutateCallback = Arc<dyn Fn(McpMutateRequest) + Send + Sync>;
type LiveCallback = Arc<dyn Fn(Value) + Send + Sync>;

pub struct McpPanelView {
    state: Entity<AppState>,
    sink: AppActionSink,
    focus: FocusHandle,
    host_id: String,
    data: Option<PanelData>,
    loading: bool,
    busy: bool,
    error: String,
    dirty: bool,
    auth_launched: String,
    adding: bool,
    form_workspace: bool,
    form_stdio: bool,
    form_error: String,
    form_submitted: bool,
    armed_remove: Option<String>,
    opened_tools: HashSet<String>,
    form: Vec<(FormField, Entity<InputState>)>,
    tool_filters: HashMap<String, (Entity<InputState>, Subscription)>,
    pending_focus: bool,
    on_close: Option<Callback>,
    on_refresh: Option<Callback>,
    on_mutate_agy: Option<MutateCallback>,
    on_live_mcp_cmd: Option<LiveCallback>,
    _subscriptions: Vec<Subscription>,
}

impl McpPanelView {
    pub fn new(state: Entity<AppState>, sink: AppActionSink, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut subscriptions = vec![cx.observe(&state, |_, _, cx| cx.notify())];
        let specs = [
            (FormField::Name, "e.g. suno or github"),
            (FormField::Url, "https://example.com/mcp"),
            (FormField::Command, "npx"),
            (FormField::Args, "-y @modelcontextprotocol/server-filesystem ."),
            (FormField::Timeout, "300 (optional)"),
        ];
        let mut form = Vec::new();
        for (field, placeholder) in specs {
            let input = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder));
            subscriptions.push(cx.subscribe_in(&input, window, |this, _, ev: &InputEvent, _, cx| match ev {
                InputEvent::PressEnter { .. } => this.submit_form(cx),
                InputEvent::Change if !this.form_error.is_empty() => {
                    this.form_error.clear();
                    cx.notify();
                }
                _ => {}
            }));
            form.push((field, input));
        }
        Self {
            state,
            sink,
            focus: cx.focus_handle(),
            host_id: String::new(),
            data: None,
            loading: false,
            busy: false,
            error: String::new(),
            dirty: false,
            auth_launched: String::new(),
            adding: false,
            form_workspace: false,
            form_stdio: false,
            form_error: String::new(),
            form_submitted: false,
            armed_remove: None,
            opened_tools: HashSet::new(),
            form,
            tool_filters: HashMap::new(),
            pending_focus: false,
            on_close: None,
            on_refresh: None,
            on_mutate_agy: None,
            on_live_mcp_cmd: None,
            _subscriptions: subscriptions,
        }
    }

    pub fn state(&self) -> &Entity<AppState> {
        &self.state
    }

    pub fn sink(&self) -> &AppActionSink {
        &self.sink
    }

    /// Opens the manager on a session: everything shown before belongs to the previous one.
    pub fn set_host(&mut self, host_id: String, cx: &mut Context<Self>) {
        if host_id != self.host_id {
            self.data = None;
            self.dirty = false;
            self.auth_launched.clear();
            self.opened_tools.clear();
            self.tool_filters.clear();
        }
        self.host_id = host_id;
        self.error.clear();
        self.adding = false;
        self.armed_remove = None;
        self.loading = true;
        self.pending_focus = true;
        cx.notify();
    }

    pub fn set_callbacks(
        &mut self,
        on_close: Callback,
        on_refresh: Callback,
        on_mutate_agy: MutateCallback,
        on_live_mcp_cmd: LiveCallback,
    ) {
        self.on_close = Some(on_close);
        self.on_refresh = Some(on_refresh);
        self.on_mutate_agy = Some(on_mutate_agy);
        self.on_live_mcp_cmd = Some(on_live_mcp_cmd);
    }

    pub fn apply_agy_snapshot(&mut self, snapshot: McpSnapshot, cx: &mut Context<Self>) {
        let data = PanelData::from_agy(&snapshot);
        if !self.auth_launched.is_empty()
            && data.servers.iter().any(|s| s.name == self.auth_launched && !s.needs_auth && s.has_oauth_token)
        {
            self.dirty = true;
        }
        if self.busy {
            self.dirty = true;
            self.armed_remove = None;
        }
        if self.form_submitted {
            self.adding = false;
            self.form_submitted = false;
        }
        self.data = Some(data);
        self.loading = false;
        self.busy = false;
        cx.notify();
    }

    pub fn apply_live_mcp_json(&mut self, payload: Value, cx: &mut Context<Self>) {
        match PanelData::from_live(&payload) {
            Ok(data) => {
                self.data = Some(data);
                self.armed_remove = None;
            }
            Err(error) => self.error = error,
        }
        self.loading = false;
        self.busy = false;
        cx.notify();
    }

    /// A request that failed before any snapshot came back (`400 {error}`, network).
    pub fn apply_error(&mut self, error: String, cx: &mut Context<Self>) {
        if self.form_submitted {
            self.form_error = error;
            self.form_submitted = false;
        } else {
            self.error = error;
        }
        self.loading = false;
        self.busy = false;
        cx.notify();
    }

    fn is_live(&self) -> bool {
        self.data.as_ref().is_some_and(PanelData::is_live)
    }

    fn has_workspace(&self) -> bool {
        self.data.as_ref().is_some_and(|d| !d.workspace_config_path.is_empty())
    }

    fn close(&self) {
        if let Some(f) = &self.on_close {
            f();
        }
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        self.loading = true;
        self.error.clear();
        if self.is_live() {
            if let Some(f) = &self.on_live_mcp_cmd {
                f(live_status_request());
            }
        } else if let Some(f) = &self.on_refresh {
            f();
        }
        cx.notify();
    }

    fn mutate(&mut self, req: McpMutateRequest, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        if let Some(f) = &self.on_mutate_agy {
            self.busy = true;
            self.error.clear();
            f(req);
        }
        cx.notify();
    }

    fn live(&mut self, payload: Value, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        if let Some(f) = &self.on_live_mcp_cmd {
            self.busy = true;
            self.error.clear();
            f(payload);
        }
        cx.notify();
    }

    fn reconnect_host(&mut self, cx: &mut Context<Self>) {
        if self.host_id.is_empty() {
            return;
        }
        self.dirty = false;
        self.auth_launched.clear();
        (self.sink)(AppCommand::RestartSession(self.host_id.clone()));
        self.close();
        cx.notify();
    }

    fn form_input(&self, field: FormField) -> &Entity<InputState> {
        &self.form.iter().find(|(f, _)| *f == field).expect("every form field has an input").1
    }

    fn form_value(&self, field: FormField, cx: &App) -> String {
        self.form_input(field).read(cx).value().to_string()
    }

    fn open_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.adding = !self.adding;
        self.form_error.clear();
        if self.adding {
            for (_, input) in &self.form {
                input.update(cx, |i, cx| i.set_value("", window, cx));
            }
            self.form_input(FormField::Name).update(cx, |i, cx| i.focus(window, cx));
        }
        cx.notify();
    }

    fn submit_form(&mut self, cx: &mut Context<Self>) {
        if !self.adding || self.busy {
            return;
        }
        let form = AddForm {
            name: self.form_value(FormField::Name, cx),
            workspace: self.form_workspace,
            stdio: self.form_stdio,
            url: self.form_value(FormField::Url, cx),
            command: self.form_value(FormField::Command, cx),
            args: self.form_value(FormField::Args, cx),
            timeout: self.form_value(FormField::Timeout, cx),
        };
        match add_request(&form, self.has_workspace()) {
            Ok(req) => {
                self.form_submitted = true;
                self.mutate(req, cx);
            }
            Err(e) => self.form_error = e,
        }
        cx.notify();
    }

    fn act(
        &self,
        cx: &mut Context<Self>,
        f: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static,
    ) -> impl Fn(&mut Window, &mut App) + 'static {
        let listener = cx.listener(move |this, _: &(), window, cx| f(this, window, cx));
        move |window, cx| listener(&(), window, cx)
    }

    fn tool_filter(&mut self, key: &str, window: &mut Window, cx: &mut Context<Self>) -> Entity<InputState> {
        if let Some((input, _)) = self.tool_filters.get(key) {
            return input.clone();
        }
        let input = cx.new(|cx| InputState::new(window, cx));
        let sub = cx.subscribe(&input, |_, _, ev: &InputEvent, cx| {
            if matches!(ev, InputEvent::Change) {
                cx.notify();
            }
        });
        self.tool_filters.insert(key.to_string(), (input.clone(), sub));
        input
    }

    fn tone_color(tone: StatusTone, p: &DeckPalette) -> Hsla {
        match tone {
            StatusTone::Ok => p.green,
            StatusTone::Warn => p.amber,
            StatusTone::Bad => p.red,
            StatusTone::Muted => p.fg3,
            StatusTone::Info => p.blue,
        }
    }

    fn header(&self, p: &DeckPalette, cx: &mut Context<Self>) -> Div {
        let live = self.is_live();
        let (mode, text) = if self.busy {
            (p.blue, "Saving…".to_string())
        } else if self.loading {
            (p.blue, "Checking…".to_string())
        } else if !self.error.is_empty() {
            (p.amber, "Offline".to_string())
        } else if let Some(d) = &self.data {
            (p.green, d.summary())
        } else {
            (p.fg3, "Ready".to_string())
        };
        let mut actions = div().flex().items_center().gap_2().ml_auto().child(button(
            "sd-mcp-refresh",
            "Refresh",
            Tone::Plain,
            !self.loading && !self.busy,
            self.act(cx, |this, _, cx| this.refresh(cx)),
        ));
        if !live {
            actions = actions.child(button(
                "sd-mcp-add",
                if self.adding { "Cancel add" } else { "+ Add server" },
                Tone::Plain,
                !self.busy,
                self.act(cx, |this, w, cx| this.open_form(w, cx)),
            ));
            if !self.host_id.is_empty() {
                actions = actions.child(
                    div().id("sd-mcp-reconnect-wrap").tooltip(tip("Restart this Antigravity session to reload MCP configs and OAuth tokens")).child(
                        button(
                            "sd-mcp-reconnect",
                            "Reconnect",
                            if self.dirty { Tone::Primary } else { Tone::Plain },
                            !self.busy,
                            self.act(cx, |this, _, cx| this.reconnect_host(cx)),
                        ),
                    ),
                );
            }
        } else if self.data.as_ref().is_some_and(|d| d.can_reconnect && !d.can_toggle) {
            actions = actions.child(button(
                "sd-mcp-reload",
                "Reload MCP",
                Tone::Plain,
                !self.busy,
                self.act(cx, |this, _, cx| this.live(live_reload_request(), cx)),
            ));
        }
        actions = actions.child(button("sd-mcp-close", "Close", Tone::Ghost, true, self.act(cx, |this, _, _| this.close())));

        let mut meta = div().flex().flex_wrap().gap_2().mt_1();
        if let Some(d) = self.data.as_ref().filter(|d| !d.is_live()) {
            let links = [
                ("Global config", d.global_config_path.clone(), true),
                (
                    if d.has_workspace_config { "Workspace config" } else { "Workspace (.agents)" },
                    d.workspace_config_path.clone(),
                    !d.workspace_config_path.is_empty(),
                ),
            ];
            for (i, (label, path, shown)) in links.into_iter().enumerate() {
                if !shown || path.is_empty() {
                    continue;
                }
                let sink = self.sink.clone();
                let open = path.clone();
                meta = meta.child(
                    div()
                        .id(SharedString::from(format!("sd-mcp-link-{i}")))
                        .text_xs()
                        .text_color(p.blue)
                        .cursor_pointer()
                        .hover(|s| s.underline())
                        .tooltip(tip(path))
                        .child(label)
                        .on_click(move |_, _, _| sink(AppCommand::OpenLink(open.clone()))),
                );
            }
        }

        div()
            .flex_none()
            .border_b_1()
            .border_color(p.border)
            .px_4()
            .pt_3()
            .pb_2()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .child(div().text_base().font_weight(FontWeight::SEMIBOLD).child("MCP Servers"))
                    .child(div().flex().items_center().gap(px(6.)).text_xs().text_color(p.fg2).child(dot(mode, 8.)).child(text))
                    .child(actions),
            )
            .child(meta)
    }

    fn banner(&self, p: &DeckPalette, cx: &mut Context<Self>) -> Option<Div> {
        if self.is_live() || (self.auth_launched.is_empty() && !self.dirty) {
            return None;
        }
        let msg = if !self.auth_launched.is_empty() {
            let who = if self.auth_launched == "*" { String::new() } else { format!(" for {}", self.auth_launched) };
            format!("Opened AGY CLI /mcp{who} in a new tab. After completing sign-in, click Refresh and Reconnect to load the token here.")
        } else {
            "MCP configuration changed. Reconnect this session so Antigravity picks up the updated servers.".to_string()
        };
        Some(
            div()
                .flex()
                .items_center()
                .gap_3()
                .p_3()
                .rounded_md()
                .border_1()
                .border_color(p.blue)
                .bg(p.chat_raised)
                .child(div().flex_1().text_sm().child(msg))
                .child(button("sd-mcp-reconnect-now", "Reconnect now", Tone::Primary, !self.busy, self.act(cx, |this, _, cx| this.reconnect_host(cx)))),
        )
    }

    fn form_view(&self, p: &DeckPalette, cx: &mut Context<Self>) -> Div {
        let field = |label: &str, f: FormField| {
            div()
                .flex()
                .flex_col()
                .gap_1()
                .min_w(px(180.))
                .flex_1()
                .child(div().text_xs().text_color(p.fg2).child(label.to_string()))
                .child(Input::new(self.form_input(f)))
        };
        let seg = |id: &'static str, label: &'static str, on: bool, enabled: bool, f: fn(&mut Self)| {
            let listener = cx.listener(move |this: &mut Self, _: &(), _, cx| {
                f(this);
                cx.notify();
            });
            button(id, label, if on { Tone::Primary } else { Tone::Plain }, enabled, move |w, cx| listener(&(), w, cx))
        };
        let has_ws = self.has_workspace();
        let workspace = self.form_workspace && has_ws;
        let mut grid = div()
            .flex()
            .flex_wrap()
            .gap_3()
            .child(field("Name", FormField::Name))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(div().text_xs().text_color(p.fg2).child("Scope"))
                    .child(
                        div()
                            .flex()
                            .gap_1()
                            .child(seg("sd-mcp-scope-global", "Global (~/.gemini/config)", !workspace, true, |t| t.form_workspace = false))
                            .child(seg("sd-mcp-scope-ws", "Workspace (.agents)", workspace, has_ws, |t| t.form_workspace = true)),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(div().text_xs().text_color(p.fg2).child("Transport"))
                    .child(
                        div()
                            .flex()
                            .gap_1()
                            .child(seg("sd-mcp-http", "HTTP (Streamable HTTP)", !self.form_stdio, true, |t| t.form_stdio = false))
                            .child(seg("sd-mcp-stdio", "Stdio (Local command)", self.form_stdio, true, |t| t.form_stdio = true)),
                    ),
            );
        if self.form_stdio {
            grid = grid.child(field("Command", FormField::Command)).child(field("Arguments", FormField::Args));
        } else {
            grid = grid.child(field("Server URL", FormField::Url));
        }
        grid = grid.child(field("Timeout (s)", FormField::Timeout));
        div()
            .flex()
            .flex_col()
            .gap_3()
            .p_4()
            .rounded_lg()
            .bg(p.chat_raised)
            .border_1()
            .border_color(p.border2)
            .child(div().font_weight(FontWeight::SEMIBOLD).child("Add MCP server"))
            .child(grid)
            .when(!self.form_error.is_empty(), |d| d.child(div().text_xs().text_color(p.red).child(self.form_error.clone())))
            .child(
                div()
                    .flex()
                    .gap_2()
                    .child(button("sd-mcp-save", "Save server", Tone::Primary, !self.busy, self.act(cx, |this, _, cx| this.submit_form(cx))))
                    .child(button("sd-mcp-cancel", "Cancel", Tone::Plain, true, self.act(cx, |this, _, cx| {
                        this.adding = false;
                        this.form_error.clear();
                        cx.notify();
                    }))),
            )
    }

    fn server_card(&mut self, ix: usize, srv: &ServerView, p: &DeckPalette, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let key = srv.key();
        let live = self.is_live();
        let tone = Self::tone_color(srv.tone, p);
        let ident = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_2()
            .min_w_0()
            .child(dot(tone, 8.))
            .child(div().font_weight(FontWeight::SEMIBOLD).child(srv.name.clone()))
            .when(!srv.scope.is_empty(), |d| d.child(pill(srv.scope_label(), p.fg2, p.chat_tint)))
            .when(!srv.transport.is_empty(), |d| d.child(pill(srv.transport.to_uppercase(), p.fg2, p.chat_tint)))
            .child(pill(srv.status_label, tone, p.chat_tint));

        let mut actions = div().flex().flex_wrap().gap_2().ml_auto();
        if !live && srv.can_oauth() && !self.host_id.is_empty() {
            let (host, name) = (self.host_id.clone(), srv.name.clone());
            let label = if srv.has_oauth_token { "Re-authenticate…" } else { "Authenticate in AGY CLI…" };
            actions = actions.child(
                div().id(SharedString::from(format!("sd-mcp-auth-wrap-{ix}"))).tooltip(tip("Open an AGY CLI terminal at /mcp to run OAuth sign-in")).child(button(
                    SharedString::from(format!("sd-mcp-auth-{ix}")),
                    label,
                    if srv.needs_auth { Tone::Primary } else { Tone::Plain },
                    true,
                    self.act(cx, move |this, _, cx| {
                        this.auth_launched = if name.is_empty() { "*".into() } else { name.clone() };
                        (this.sink)(AppCommand::SpawnMcpAuth(host.clone(), name.clone()));
                        cx.notify();
                    }),
                )),
            );
        }
        if live && srv.can_toggle && !srv.editable {
            let s = srv.clone();
            actions = actions.child(button(
                SharedString::from(format!("sd-mcp-ltoggle-{ix}")),
                if srv.disabled { "Enable" } else { "Disable" },
                Tone::Plain,
                !self.busy,
                self.act(cx, move |this, _, cx| this.live(live_toggle_request(&s), cx)),
            ));
        }
        if live && srv.can_reconnect && !srv.editable {
            let s = srv.clone();
            actions = actions.child(button(
                SharedString::from(format!("sd-mcp-lreconnect-{ix}")),
                "Reconnect",
                Tone::Plain,
                !self.busy,
                self.act(cx, move |this, _, cx| this.live(live_reconnect_request(&s), cx)),
            ));
        }
        if !live && srv.editable {
            let s = srv.clone();
            actions = actions.child(button(
                SharedString::from(format!("sd-mcp-toggle-{ix}")),
                if srv.disabled { "Enable" } else { "Disable" },
                Tone::Plain,
                !self.busy,
                self.act(cx, move |this, _, cx| this.mutate(toggle_request(&s), cx)),
            ));
            let confirming = self.armed_remove.as_deref() == Some(key.as_str());
            let (s, k) = (srv.clone(), key.clone());
            actions = actions.child(button(
                SharedString::from(format!("sd-mcp-remove-{ix}")),
                if confirming { "Confirm remove" } else { "Remove" },
                if confirming { Tone::Danger } else { Tone::Plain },
                !self.busy,
                self.act(cx, move |this, _, cx| {
                    if press_remove(&mut this.armed_remove, &k) {
                        this.mutate(remove_request(&s), cx);
                    }
                    cx.notify();
                }),
            ));
        }

        let mut card = div()
            .flex()
            .flex_col()
            .gap_2()
            .p_3()
            .rounded_lg()
            .bg(p.chat_raised)
            .border_1()
            .border_color(if srv.tone == StatusTone::Warn { p.amber } else if srv.tone == StatusTone::Bad { p.red } else { p.border })
            .child(div().flex().flex_wrap().items_center().gap_2().child(ident).child(actions))
            .when(!srv.target.is_empty(), |d| {
                d.child(div().text_xs().font_family(crate::theme::mono_font()).text_color(p.fg2).child(srv.target.clone()))
            });
        let detail = srv.detail();
        if !detail.is_empty() {
            card = card.child(div().text_xs().text_color(p.fg3).child(detail));
        }

        if !srv.tools.is_empty() {
            let open = self.opened_tools.contains(&key);
            let k = key.clone();
            let mut summary = div()
                .id(SharedString::from(format!("sd-mcp-tools-{ix}")))
                .flex()
                .items_center()
                .gap_2()
                .cursor_pointer()
                .text_sm()
                .text_color(p.fg2)
                .child(format!("{} {}", if open { "▾" } else { "▸" }, srv.tools_label()))
                .on_click(cx.listener(move |this, _, _, cx| {
                    if !this.opened_tools.remove(&k) {
                        this.opened_tools.insert(k.clone());
                    }
                    cx.notify();
                }));
            if let Some(at) = srv.tools_cached_at.as_deref() {
                let ago = super::pr_pane::ago(Some(at), Utc::now());
                if !ago.is_empty() {
                    summary = summary.child(div().text_xs().text_color(p.fg3).child(format!("cached {ago}")));
                }
            }
            card = card.child(summary);
            if open {
                let mut body = div().flex().flex_col().gap_1().pl_3();
                let mut query = String::new();
                if srv.tools.len() > TOOL_FILTER_FROM {
                    let input = self.tool_filter(&key, window, cx);
                    input.update(cx, |i, cx| i.set_placeholder(format!("Filter {} tools…", srv.tools.len()), window, cx));
                    query = input.read(cx).value().to_string();
                    body = body.child(Input::new(&input));
                }
                let shown = filter_tools(&srv.tools, &query);
                if shown.is_empty() {
                    body = body.child(div().text_xs().text_color(p.fg3).child("No tools match that filter."));
                }
                for (ti, t) in shown.into_iter().enumerate() {
                    let mut row = div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .py_1()
                        .when(t.disabled, |d| d.opacity(0.55))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .child(div().text_sm().font_family(crate::theme::mono_font()).child(t.name.clone()))
                                .when(!t.summary.is_empty(), |d| d.child(div().text_xs().text_color(p.fg3).child(t.summary.clone()))),
                        );
                    if !live && srv.editable {
                        let (s1, t1) = (srv.clone(), t.clone());
                        let (s2, t2) = (srv.clone(), t.clone());
                        row = row
                            .child(
                                div()
                                    .id(SharedString::from(format!("sd-mcp-eager-wrap-{ix}-{ti}")))
                                    .tooltip(tip(if t.eager { "Preloaded in every turn (click for lazy)" } else { "Loaded on demand (click for eager)" }))
                                    .child(button(
                                        SharedString::from(format!("sd-mcp-eager-{ix}-{ti}")),
                                        if t.eager { "Eager" } else { "Lazy" },
                                        if t.eager { Tone::Primary } else { Tone::Plain },
                                        !self.busy && !t.disabled,
                                        self.act(cx, move |this, _, cx| this.mutate(tool_eager_request(&s1, &t1), cx)),
                                    )),
                            )
                            .child(
                                div()
                                    .id(SharedString::from(format!("sd-mcp-tool-wrap-{ix}-{ti}")))
                                    .tooltip(tip(if t.disabled { "Enable this tool" } else { "Disable this tool" }))
                                    .child(button(
                                        SharedString::from(format!("sd-mcp-tool-{ix}-{ti}")),
                                        if t.disabled { "Off" } else { "On" },
                                        if t.disabled { Tone::Plain } else { Tone::Primary },
                                        !self.busy,
                                        self.act(cx, move |this, _, cx| this.mutate(tool_toggle_request(&s2, &t2), cx)),
                                    )),
                            );
                    }
                    body = body.child(row);
                }
                card = card.child(body);
            }
        }
        card.into_any_element()
    }
}

impl Render for McpPanelView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.pending_focus {
            self.pending_focus = false;
            cx.defer_in(window, |this, window, cx| this.focus.focus(window, cx));
        }
        let p = DeckPalette::get(cx);
        let header = self.header(&p, cx);
        let banner = self.banner(&p, cx);
        let form = self.adding.then(|| self.form_view(&p, cx));

        let mut list = div().flex().flex_col().gap_3();
        let agent = self.data.as_ref().map(|d| d.agent().to_string()).unwrap_or_else(|| "Agent".into());
        let servers = self.data.as_ref().map(|d| d.servers.clone()).unwrap_or_default();
        if self.data.is_none() && self.loading {
            list = list.child(div().py_8().text_center().text_color(p.fg3).child(format!("Loading {agent} MCP servers…")));
        } else if servers.is_empty() {
            let live = self.is_live();
            list = list.child(
                div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(10.))
                    .py_8()
                    .child(div().font_weight(FontWeight::SEMIBOLD).child("No MCP servers configured"))
                    .child(div().text_sm().text_color(p.fg3).child(if live {
                        format!("No active MCP servers reported by this {agent} session.")
                    } else {
                        "Add a Streamable HTTP or local stdio MCP server to expose external tools to Antigravity.".to_string()
                    }))
                    .when(!live && self.data.is_some(), |d| {
                        d.child(button("sd-mcp-add-empty", "+ Add MCP server", Tone::Primary, !self.busy, self.act(cx, |this, w, cx| {
                            if !this.adding {
                                this.open_form(w, cx);
                            }
                        })))
                    }),
            );
        } else {
            for (ix, srv) in servers.iter().enumerate() {
                list = list.child(self.server_card(ix, srv, &p, window, cx));
            }
        }
        let orphans = self.data.as_ref().map(|d| d.orphaned_caches.clone()).unwrap_or_default();

        let error = (!self.error.is_empty()).then(|| {
            div()
                .flex()
                .items_center()
                .gap_3()
                .p_3()
                .rounded_md()
                .border_1()
                .border_color(p.red)
                .child(div().flex_1().text_sm().text_color(p.red).child(self.error.clone()))
                .child(button("sd-mcp-dismiss", "Dismiss", Tone::Plain, true, self.act(cx, |this, _, cx| {
                    this.error.clear();
                    cx.notify();
                })))
        });

        let close = self.on_close.clone();
        div()
            .id("sd-mcp")
            .size_full()
            .flex()
            .flex_col()
            .bg(p.chat_bg)
            .text_color(p.chat_fg)
            .track_focus(&self.focus)
            .on_key_down(move |ev: &KeyDownEvent, _, cx| {
                if is_escape(ev) {
                    if let Some(f) = &close {
                        f();
                    }
                    cx.stop_propagation();
                }
            })
            .child(header)
            .child(
                div()
                    .id("sd-mcp-body")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .px_4()
                    .py_3()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_3()
                            .children(banner)
                            .children(error)
                            .children(form)
                            .child(list)
                            .when(!orphans.is_empty(), |d| {
                                d.child(div().text_xs().text_color(p.fg3).child(format!(
                                    "Cached tool schemas from unconfigured servers: {}",
                                    orphans.join(", ")
                                )))
                            }),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sd_protocol::{McpServer, McpTool};

    fn agy_server(name: &str, scope: &str) -> McpServer {
        McpServer {
            name: name.into(),
            scope: scope.into(),
            transport: "http".into(),
            editable: scope != "plugin",
            status: McpServerStatus::Authenticated,
            tools: vec![
                McpTool { name: "create_issue".into(), summary: "Create an issue".into(), eager: true, ..McpTool::default() },
                McpTool { name: "delete_repo".into(), disabled: true, ..McpTool::default() },
            ],
            ..McpServer::default()
        }
    }

    fn view(name: &str, scope: &str) -> ServerView {
        PanelData::from_agy(&McpSnapshot { servers: vec![agy_server(name, scope)], ..McpSnapshot::default() }).servers.remove(0)
    }

    #[test]
    fn server_mutations_build_the_payloads_mutate_reads() {
        let srv = view("github", "global");
        assert_eq!(serde_json::to_value(toggle_request(&srv)).unwrap(), json!({"action":"toggle","name":"github","scope":"global","disabled":true}));
        assert_eq!(serde_json::to_value(remove_request(&srv)).unwrap(), json!({"action":"remove","name":"github","scope":"global"}));
        let eager = &srv.tools[0];
        assert_eq!(
            serde_json::to_value(tool_eager_request(&srv, eager)).unwrap(),
            json!({"action":"toggleEager","name":"github","scope":"global","tool":"create_issue","eager":false})
        );
        let off = &srv.tools[1];
        assert_eq!(
            serde_json::to_value(tool_toggle_request(&srv, off)).unwrap(),
            json!({"action":"toggleTool","name":"github","scope":"global","tool":"delete_repo","enabled":true})
        );
        let ws = view("local", "workspace");
        assert_eq!(serde_json::to_value(remove_request(&ws)).unwrap()["scope"], "workspace");
        let plugin = view("linear", "plugin");
        assert!(serde_json::to_value(remove_request(&plugin)).unwrap().get("scope").is_none(), "a plugin scope is never sent");
    }

    #[test]
    fn the_add_form_builds_http_and_stdio_servers() {
        let http = AddForm { name: " github ".into(), url: " https://api.githubcopilot.com/mcp/ ".into(), timeout: "60".into(), ..AddForm::default() };
        assert_eq!(
            serde_json::to_value(add_request(&http, true).unwrap()).unwrap(),
            json!({"action":"add","name":"github","scope":"global","transport":"http","url":"https://api.githubcopilot.com/mcp/","timeoutSeconds":60})
        );
        let stdio = AddForm {
            name: "fs".into(),
            workspace: true,
            stdio: true,
            command: "npx".into(),
            args: r#"-y "@scope/server fs" ."#.into(),
            timeout: "12.9".into(),
            ..AddForm::default()
        };
        assert_eq!(
            serde_json::to_value(add_request(&stdio, true).unwrap()).unwrap(),
            json!({"action":"add","name":"fs","scope":"workspace","transport":"stdio","command":"npx","args":["-y","@scope/server fs","."],"timeoutSeconds":12})
        );
        let no_ws = serde_json::to_value(add_request(&stdio, false).unwrap()).unwrap();
        assert_eq!(no_ws["scope"], "global", "no workspace folder means global");
        let zero = AddForm { timeout: "0".into(), ..http.clone() };
        assert!(serde_json::to_value(add_request(&zero, true).unwrap()).unwrap().get("timeoutSeconds").is_none());
        assert!(add_request(&AddForm { name: " ".into(), ..http.clone() }, true).is_err());
        assert!(add_request(&AddForm { url: String::new(), ..http }, true).is_err());
        assert!(add_request(&AddForm { command: String::new(), ..stdio }, true).is_err());
    }

    #[test]
    fn remove_needs_two_presses_on_the_same_card() {
        let mut armed = None;
        assert!(!press_remove(&mut armed, "global:github"));
        assert_eq!(armed.as_deref(), Some("global:github"));
        assert!(!press_remove(&mut armed, "workspace:local"), "another card re-arms instead");
        assert_eq!(armed.as_deref(), Some("workspace:local"));
        assert!(press_remove(&mut armed, "workspace:local"));
        assert_eq!(armed, None, "firing disarms");
        assert!(!press_remove(&mut armed, "workspace:local"), "and the next press arms again");
    }

    #[test]
    fn a_live_reply_becomes_the_same_cards() {
        let reply = json!({
            "type": "mcp", "request": "m3", "ok": true, "agent": "Claude", "live": true, "canToggle": true, "canReconnect": true,
            "servers": [
                {"name": "github", "scope": "user", "transport": "http", "url": "https://x/mcp", "command": "", "disabled": false, "needsAuth": false,
                 "connected": true, "status": "connected", "error": "", "editable": false, "canToggle": true, "canReconnect": true,
                 "tools": [{"name": "create_issue", "description": "Create an issue.\nMore."}, "bare_tool"]},
                {"name": "linear", "scope": "session", "transport": "stdio", "url": "", "command": "node", "disabled": false, "needsAuth": true,
                 "status": "needs-auth", "error": "", "editable": false, "canToggle": true, "canReconnect": true, "tools": []},
                {"name": "", "status": "connected"}
            ]
        });
        let d = PanelData::from_live(&reply).unwrap();
        assert!(d.is_live());
        assert_eq!(d.agent(), "Claude");
        assert_eq!(d.servers.len(), 2, "a server without a name is skipped");
        assert_eq!((d.servers[0].status_label, d.servers[0].tone), ("Connected", StatusTone::Ok));
        assert_eq!(d.servers[0].tools[0].summary, "Create an issue.");
        assert_eq!(d.servers[0].tools[1].name, "bare_tool");
        assert_eq!(d.servers[1].target, "node");
        assert_eq!((d.servers[1].status_label, d.servers[1].tone), ("Needs auth", StatusTone::Warn));
        assert_eq!(d.summary(), "2 enabled · 1 needs auth");
        assert_eq!(live_toggle_request(&d.servers[0]), json!({"action":"toggle","name":"github","enabled":false}));
        assert_eq!(live_reconnect_request(&d.servers[1]), json!({"action":"reconnect","name":"linear"}));
        assert_eq!(live_status_request(), json!({"action":"status"}));
        assert_eq!(live_reload_request(), json!({"action":"reload"}));

        let failed = json!({"type":"mcp","request":"m4","ok":false,"error":"Codex MCP supports status and reload (not toggle)."});
        assert_eq!(PanelData::from_live(&failed), Err("Codex MCP supports status and reload (not toggle).".into()));
        assert_eq!(PanelData::from_live(&json!({"ok": false})), Err("MCP request failed.".into()));
    }

    #[test]
    fn statuses_read_as_their_badges() {
        assert_eq!(agy_status(McpServerStatus::Authenticated), ("Signed in", StatusTone::Ok));
        assert_eq!(agy_status(McpServerStatus::NeedsAuth), ("Needs auth", StatusTone::Warn));
        assert_eq!(agy_status(McpServerStatus::Unknown), ("Configured", StatusTone::Info));
        assert_eq!(live_status("notLoggedIn", false, false).0, "Needs auth");
        assert_eq!(live_status("failed", false, false), ("Error", StatusTone::Bad));
        assert_eq!(live_status("connected", false, true).0, "Disabled");
        assert_eq!(live_status("weird", false, false), ("Unknown", StatusTone::Info));
    }

    #[test]
    fn cards_describe_auth_detail_and_tools() {
        let mut srv = view("github", "global");
        assert!(srv.can_oauth());
        srv.has_headers = true;
        assert!(!srv.can_oauth(), "a server with its own headers signs in some other way");
        srv.timeout_seconds = Some(30);
        srv.header_keys = vec!["Authorization".into()];
        srv.status_detail = "OAuth signed in".into();
        assert_eq!(srv.detail(), "OAuth signed in · timeout 30s · headers: Authorization");
        assert_eq!(srv.tools_label(), "Tools (1/2 cached, 1 eager)");
        assert_eq!(view("linear", "plugin").scope_label(), "plugin");
        let tools = vec![
            ToolView { name: "create_issue".into(), summary: "Create an issue".into(), ..ToolView::default() },
            ToolView { name: "list_repos".into(), summary: "List repositories".into(), ..ToolView::default() },
        ];
        assert_eq!(filter_tools(&tools, " ISSUE ").len(), 1);
        assert_eq!(filter_tools(&tools, "repositories")[0].name, "list_repos");
        assert_eq!(filter_tools(&tools, "").len(), 2);
    }
}
