//! The deck's live panes: one chat or terminal view per host, each fed by its own attach socket, and the swarm
//! board and MCP manager overlays drawn over the chat they belong to.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use gpui_kit::prelude::*;
use gpui_kit::{AnyElement, App, Context, Entity, FocusHandle, SharedString, Subscription, Task, WeakEntity, Window, div};
use sd_chat_core::model::{ChatState, Tone};
use sd_chat_core::slash::McpAsk;
use sd_chat_core::wire::ClientMessage;
use sd_client::{ClientError, HostEvent, HostSender, HostStreamEvent};
use sd_protocol::{McpMutateRequest, McpSnapshot, Settings};
use sd_terminal::{PasteContent, TerminalCallbacks, TerminalLook, TerminalScheme, TerminalView};
use serde_json::{Map, Value};

use crate::daemon_bridge::{LiveBridgeHandle, Tagged};
use crate::platform::ListNavKey;
use crate::state::{ActiveOverlay, AppActionSink, AppCommand, AppState, TabItem};
use crate::views::chat::{ChatCallbacks, ChatView};
use crate::views::deck::PaneRenderer;
use crate::views::mcp_panel::{McpPanelView, PanelData, live_status_request, mutate_request_of, mutation_note, summary_note};
use crate::views::swarm_board::SwarmBoardView;

/// The agent name a chat host's catalog gives an Antigravity session, whose MCP manager is read from disk.
const AGY_AGENT: &str = "Antigravity";
const AGY_PROVIDER: &str = "Agy";
/// How long a live MCP request may go unanswered before the manager stops waiting (`sendLiveMcp`).
pub const MCP_ANSWER_WAIT: Duration = Duration::from_secs(15);
/// The prefix of the manager's own live MCP requests; the composer's `/mcp` subcommands use the model's ids.
const PANEL_REQUEST: &str = "sd-mcp-";

#[derive(Clone)]
pub enum LivePane {
    Chat(Entity<ChatView>),
    Terminal(Entity<TerminalView>),
}

impl LivePane {
    fn element(&self) -> AnyElement {
        match self {
            LivePane::Chat(chat) => chat.clone().into_any_element(),
            LivePane::Terminal(term) => term.clone().into_any_element(),
        }
    }
}

/// Which page a chat shows over its conversation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PaneOverlay {
    Swarm,
    Mcp,
}

/// A chat's pages over its conversation. Each chat has its own, so a board open in one column leaves every other
/// column, and every tab strip, as it was; the page is kept while the tab is behind another and is there again when
/// the tab comes back to the front.
#[derive(Default)]
struct HostOverlay {
    open: Option<PaneOverlay>,
    swarm: Option<Entity<SwarmBoardView>>,
    mcp: Option<Entity<McpPanelView>>,
}

impl HostOverlay {
    fn element(&self) -> Option<AnyElement> {
        match self.open? {
            PaneOverlay::Swarm => self.swarm.clone().map(IntoElement::into_any_element),
            PaneOverlay::Mcp => self.mcp.clone().map(IntoElement::into_any_element),
        }
    }

    fn focus_handle(&self, cx: &App) -> Option<FocusHandle> {
        match self.open? {
            PaneOverlay::Swarm => self.swarm.as_ref().map(|v| v.read(cx).focus_handle().clone()),
            PaneOverlay::Mcp => self.mcp.as_ref().map(|v| v.read(cx).focus_handle().clone()),
        }
    }
}

/// What panes and overlays ask of the host from callbacks that have no context of their own. Each names the chat
/// it came from: several can have a page open at once.
#[derive(Debug)]
enum PaneMsg {
    OpenSwarm { host_id: String, channel: Option<String> },
    OpenMcp { host_id: String },
    CloseOverlay { host_id: String },
    McpFrame { host_id: String, frame: Value },
    PollBoard { host_id: String, etag: Option<String> },
    PollMember { host_id: String, conversation: String, etag: Option<String> },
    McpRefresh { host_id: String },
    McpMutate { host_id: String, request: McpMutateRequest },
    McpLive { host_id: String, payload: Value },
    AgyMcp { host_id: String, ask: McpAsk },
}

struct PaneSlot {
    port: u16,
    token: String,
    hibernated: bool,
    pane: LivePane,
    /// `None` for a chat mounted after its host had ended or hibernated: nothing was attached.
    sender: Option<HostSender>,
    _pump: Task<()>,
    /// A chat's turn, watched so its MCP manager knows when a reconnect would cut a turn off.
    _turn: Option<Subscription>,
}

impl PaneSlot {
    fn is_unattached(&self) -> bool {
        self.sender.is_none()
    }
}

/// A terminal host's text frame, as far as the pane needs it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TerminalFrame {
    Snapshot { start: u64, cols: u16, rows: u16, title: String, cut: bool },
    Title(String),
    Exit(i32),
    Other,
}

pub fn parse_terminal_frame(raw: &str) -> TerminalFrame {
    let Ok(v) = serde_json::from_str::<Value>(raw) else { return TerminalFrame::Other };
    let text = |k: &str| v.get(k).and_then(Value::as_str).unwrap_or_default().to_string();
    let size = |k: &str| v.get(k).and_then(Value::as_u64).and_then(|n| u16::try_from(n).ok()).unwrap_or(0);
    match v.get("type").and_then(Value::as_str) {
        Some("snapshot") => TerminalFrame::Snapshot {
            start: v.get("start").and_then(Value::as_u64).unwrap_or(0),
            cols: size("cols"),
            rows: size("rows"),
            title: text("title"),
            cut: v.get("cut").and_then(Value::as_bool).unwrap_or(false),
        },
        Some("title") => TerminalFrame::Title(text("title")),
        Some("exit") => TerminalFrame::Exit(v.get("code").and_then(Value::as_i64).and_then(|c| i32::try_from(c).ok()).unwrap_or(0)),
        _ => TerminalFrame::Other,
    }
}

/// Whether a snapshot starts the screen over: it does unless its bytes continue exactly where this pane's left off.
pub fn snapshot_resets(stream_end: Option<u64>, start: u64, cut: bool) -> bool {
    start == 0 || cut || stream_end != Some(start)
}

/// The host writes `data` as UTF-8. Bytes that are not (an X10 mouse report past column 95) go one char per byte,
/// as xterm.js hands them over.
pub fn input_text(bytes: &[u8]) -> String {
    match std::str::from_utf8(bytes) {
        Ok(text) => text.to_string(),
        Err(_) => bytes.iter().map(|&b| char::from(b)).collect(),
    }
}

pub fn terminal_look(settings: &Settings) -> TerminalLook {
    let dark = crate::theme::is_dark_theme(&settings.theme);
    let size = settings.terminal_font_size as f32;
    let defaults = TerminalLook::default();
    TerminalLook {
        font_family: if settings.terminal_font.trim().is_empty() { defaults.font_family } else { settings.terminal_font.clone() },
        font_size_pt: if size.is_finite() && size > 0.0 { size } else { defaults.font_size_pt },
        scheme: TerminalScheme::from_name(&settings.terminal_scheme, dark),
    }
}

/// The hosts a pane is kept for: every tab in the deck, with where to reach it.
pub fn wanted_hosts<'a>(tabs: impl Iterator<Item = &'a TabItem>) -> HashMap<String, (u16, String)> {
    tabs.map(|t| (t.host_id.clone(), (t.port, t.token.clone()))).collect()
}

/// Panes to drop: hosts no longer in the deck, and hosts now reached at another port or with another token.
pub fn stale_panes<'a>(held: impl Iterator<Item = (&'a str, u16, &'a str)>, wanted: &HashMap<String, (u16, String)>) -> Vec<String> {
    held.filter(|(id, port, token)| wanted.get(*id).is_none_or(|(p, t)| p != port || t != token)).map(|(id, _, _)| id.to_string()).collect()
}

/// `{type:"mcp", request, …}` for an MCP manager command (`{action, name, …}`).
pub fn mcp_command(request: String, payload: Value) -> String {
    let payload = match payload {
        Value::Object(map) => map,
        _ => Map::new(),
    };
    ClientMessage::Mcp { request, payload }.encode()
}

pub fn paste_content() -> PasteContent {
    crate::clipboard::read_terminal_paste()
}

pub struct PaneHost {
    state: Entity<AppState>,
    sink: AppActionSink,
    bridge: LiveBridgeHandle,
    panes: HashMap<String, PaneSlot>,
    look: TerminalLook,
    /// The settings' terminal font as last handed to chats' code blocks.
    chat_font_seen: Option<String>,
    overlays: HashMap<String, HostOverlay>,
    msgs: async_channel::Sender<PaneMsg>,
    next_request: u64,
    /// The manager's live MCP requests still unanswered, with the chat each went to.
    mcp_pending: HashMap<String, String>,
    /// The front tab and focus request last acted on, so a pane is focused once per request, not on every change.
    focus_seen: u64,
    pending_focus: Option<String>,
    /// The tabs in front, and whether the window could be seen, as last seen: a page over a chat that comes back
    /// into view is brought up to date (`chat.js` `focus()` and its `visibilitychange` handlers).
    shown_seen: HashSet<String>,
    visible_seen: bool,
    _pump: Task<()>,
    _subscriptions: Vec<Subscription>,
}

impl PaneHost {
    pub fn new(state: Entity<AppState>, sink: AppActionSink, bridge: LiveBridgeHandle, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let (msgs, inbox) = async_channel::unbounded::<PaneMsg>();
        let pump = cx.spawn_in(window, async move |this: WeakEntity<Self>, cx| {
            while let Ok(msg) = inbox.recv().await {
                if this.update_in(cx, |this, window, cx| this.take(msg, window, cx)).is_err() {
                    break;
                }
            }
        });
        let look = terminal_look(&state.read(cx).settings);
        let chat_font = state.read(cx).settings.terminal_font.clone();
        crate::theme::set_chat_mono(&chat_font, cx);
        let subscriptions = vec![
            cx.observe_in(&state, window, |this, _, window, cx| {
                this.reconcile(cx);
                this.follow_focus(window, cx);
                this.follow_shown(cx);
            }),
            cx.observe_window_activation(window, |this, window, cx| {
                if window.is_window_active() {
                    this.refresh_overlays(this.shown_hosts(cx), cx);
                    this.ensure_active_pane_focused(window, cx);
                }
            }),
        ];
        Self {
            state,
            sink,
            bridge,
            panes: HashMap::new(),
            look,
            chat_font_seen: Some(chat_font),
            overlays: HashMap::new(),
            msgs,
            next_request: 0,
            mcp_pending: HashMap::new(),
            focus_seen: 0,
            pending_focus: None,
            shown_seen: HashSet::new(),
            visible_seen: false,
            _pump: pump,
            _subscriptions: subscriptions,
        }
    }

    /// The page open over a chat, if any.
    pub fn overlay_of(&self, host_id: &str) -> Option<PaneOverlay> {
        self.overlays.get(host_id).and_then(|o| o.open)
    }

    pub fn swarm_view(&self, host_id: &str) -> Option<Entity<SwarmBoardView>> {
        self.overlays.get(host_id).and_then(|o| o.swarm.clone())
    }

    pub fn mcp_view(&self, host_id: &str) -> Option<Entity<McpPanelView>> {
        self.overlays.get(host_id).and_then(|o| o.mcp.clone())
    }

    fn active_has_overlay(&self, cx: &App) -> bool {
        self.state.read(cx).active_host_id().is_some_and(|id| self.overlay_of(id).is_some())
    }

    fn shown_hosts(&self, cx: &App) -> Vec<String> {
        self.state.read(cx).shown_hosts().into_iter().map(str::to_string).collect()
    }

    /// The chat's swarm board, made the first time it is asked for, its callbacks naming the chat.
    fn swarm_for(&mut self, host_id: &str, window: &mut Window, cx: &mut Context<Self>) -> Entity<SwarmBoardView> {
        if let Some(view) = self.swarm_view(host_id) {
            return view;
        }
        let (state, sink) = (self.state.clone(), self.sink.clone());
        let (close, board, member) = (self.msgs.clone(), self.msgs.clone(), self.msgs.clone());
        let (h1, h2, h3) = (host_id.to_string(), host_id.to_string(), host_id.to_string());
        let view = cx.new(|cx| {
            let mut view = SwarmBoardView::new(state, sink, window, cx);
            view.set_callbacks(
                Arc::new(move || {
                    let _ = close.try_send(PaneMsg::CloseOverlay { host_id: h1.clone() });
                }),
                Arc::new(move |etag| {
                    let _ = board.try_send(PaneMsg::PollBoard { host_id: h2.clone(), etag });
                }),
                Arc::new(move |conversation, etag| {
                    let _ = member.try_send(PaneMsg::PollMember { host_id: h3.clone(), conversation, etag });
                }),
            );
            view
        });
        self.overlays.entry(host_id.to_string()).or_default().swarm = Some(view.clone());
        view
    }

    /// The chat's MCP manager, made the first time it is asked for, its callbacks naming the chat.
    fn mcp_for(&mut self, host_id: &str, window: &mut Window, cx: &mut Context<Self>) -> Entity<McpPanelView> {
        if let Some(view) = self.mcp_view(host_id) {
            return view;
        }
        let (state, sink) = (self.state.clone(), self.sink.clone());
        let (close, refresh, mutate, live) = (self.msgs.clone(), self.msgs.clone(), self.msgs.clone(), self.msgs.clone());
        let (h1, h2, h3, h4) = (host_id.to_string(), host_id.to_string(), host_id.to_string(), host_id.to_string());
        let view = cx.new(|cx| {
            let mut view = McpPanelView::new(state, sink, window, cx);
            view.set_callbacks(
                Arc::new(move || {
                    let _ = close.try_send(PaneMsg::CloseOverlay { host_id: h1.clone() });
                }),
                Arc::new(move || {
                    let _ = refresh.try_send(PaneMsg::McpRefresh { host_id: h2.clone() });
                }),
                Arc::new(move |request| {
                    let _ = mutate.try_send(PaneMsg::McpMutate { host_id: h3.clone(), request });
                }),
                Arc::new(move |payload| {
                    let _ = live.try_send(PaneMsg::McpLive { host_id: h4.clone(), payload });
                }),
            );
            view
        });
        let turn = self.turn_active(host_id, cx);
        view.update(cx, |v, cx| v.set_turn_active(turn, cx));
        self.overlays.entry(host_id.to_string()).or_default().mcp = Some(view.clone());
        view
    }

    fn turn_active(&self, host_id: &str, cx: &App) -> bool {
        match self.pane(host_id) {
            Some(LivePane::Chat(chat)) => matches!(chat.read(cx).model().state(), ChatState::Busy | ChatState::Waiting),
            _ => false,
        }
    }

    /// A chat's pane with the page open over it, if one is.
    fn with_overlay(&self, host_id: &str, pane: AnyElement) -> AnyElement {
        match self.overlays.get(host_id).and_then(HostOverlay::element) {
            Some(page) => {
                let id = format!("sd-pane-overlay-{host_id}");
                let selector = id.clone();
                div()
                    .relative()
                    .size_full()
                    .child(pane)
                    .child(div().id(SharedString::from(id)).debug_selector(move || selector).absolute().inset_0().occlude().child(page))
                    .into_any_element()
            }
            None => pane,
        }
    }

    /// Brings each page open over these chats up to date: the board polls, the manager asks again.
    fn refresh_overlays(&mut self, hosts: Vec<String>, cx: &mut Context<Self>) {
        for host_id in hosts {
            let Some(overlay) = self.overlays.get(&host_id) else { continue };
            match overlay.open {
                Some(PaneOverlay::Swarm) => {
                    if let Some(view) = overlay.swarm.clone() {
                        view.update(cx, |v, cx| v.poll_now(cx));
                    }
                }
                Some(PaneOverlay::Mcp) => {
                    if let Some(view) = overlay.mcp.clone() {
                        view.update(cx, |v, cx| v.refresh_quietly(cx));
                    }
                }
                None => {}
            }
        }
    }

    /// A chat with a page open that comes back to the front, or a window that can be seen again, refreshes it.
    fn follow_shown(&mut self, cx: &mut Context<Self>) {
        let visible = self.state.read(cx).window_visible;
        let shown: HashSet<String> = self.shown_hosts(cx).into_iter().collect();
        let back: Vec<String> = if visible && !self.visible_seen {
            shown.iter().cloned().collect()
        } else if visible {
            shown.difference(&self.shown_seen).cloned().collect()
        } else {
            Vec::new()
        };
        self.visible_seen = visible;
        self.shown_seen = shown;
        if !back.is_empty() {
            self.refresh_overlays(back, cx);
        }
    }

    /// A [`PaneRenderer`] for the deck that draws each tab's live pane, or `fallback` while there is none.
    pub fn renderer(this: &Entity<Self>, fallback: PaneRenderer) -> PaneRenderer {
        let host = this.downgrade();
        Arc::new(move |tab: &TabItem, window: &mut Window, cx: &mut App| {
            host.update(cx, |host, cx| host.pane_for(tab, window, cx)).ok().flatten().unwrap_or_else(|| fallback(tab, window, cx))
        })
    }

    pub fn pane(&self, host_id: &str) -> Option<&LivePane> {
        self.panes.get(host_id).map(|s| &s.pane)
    }

    /// The live pane for a tab, attaching to its host the first time, with the page open over it if one is. `None`
    /// for a host that cannot be reached.
    fn pane_for(&mut self, tab: &TabItem, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let pane = self.bare_pane_for(tab, window, cx)?;
        Some(self.with_overlay(&tab.host_id, pane))
    }

    fn bare_pane_for(&mut self, tab: &TabItem, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        if let Some(slot) = self.panes.get(&tab.host_id)
            && slot.port == tab.port
            && slot.token == tab.token
            && slot.hibernated == tab.hibernated
            && (tab.exited || tab.hibernated || !slot.is_unattached())
        {
            return Some(slot.pane.element());
        }
        let ended_chat = tab.exited && tab.is_chat();
        let hibernated_chat = tab.hibernated && tab.is_chat();
        if !ended_chat && !hibernated_chat && (tab.exited || tab.hibernated || tab.port == 0 || tab.token.is_empty()) {
            return None;
        }
        self.drop_pane(&tab.host_id);
        let slot = if hibernated_chat {
            self.hibernated_chat_pane(tab, window, cx)
        } else if ended_chat {
            self.ended_chat_pane(tab, window, cx)
        } else if tab.is_chat() {
            self.chat_pane(tab, window, cx)
        } else {
            self.terminal_pane(tab, window, cx)
        };
        let element = slot.pane.element();
        self.panes.insert(tab.host_id.clone(), slot);
        if self.pending_focus.as_deref() == Some(tab.host_id.as_str()) {
            cx.defer_in(window, |this, window, cx| this.focus_pending(window, cx));
        }
        Some(element)
    }

    fn follow_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let state = self.state.read(cx);
        if state.focus_request == self.focus_seen {
            return;
        }
        self.focus_seen = state.focus_request;
        self.pending_focus = None;
        if state.overlay != ActiveOverlay::None {
            return;
        }
        if let Some(host_id) = state.active_host_id().map(str::to_string) {
            self.pending_focus = Some(host_id);
            cx.defer_in(window, |this, window, cx| this.focus_pending(window, cx));
        }
    }

    /// The front tab takes the keyboard: its page when one is open over it (so Esc reaches the page), else the pane.
    fn focus_pending(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(handle) = self.pending_focus.as_deref().and_then(|id| self.overlays.get(id)).and_then(|o| o.focus_handle(cx)) {
            self.pending_focus = None;
            window.focus(&handle, cx);
            return;
        }
        let Some(pane) = self.pending_focus.as_deref().and_then(|id| self.pane(id)).cloned() else { return };
        self.pending_focus = None;
        match pane {
            LivePane::Chat(chat) => chat.update(cx, |chat, cx| chat.take_focus(window, cx)),
            LivePane::Terminal(term) => {
                let handle = term.read(cx).focus_handle();
                window.focus(&handle, cx);
            }
        }
    }

    pub fn is_terminal_focused(&self, window: &Window, cx: &App) -> bool {
        self.panes.values().any(|slot| matches!(&slot.pane, LivePane::Terminal(term) if term.read(cx).focus_handle().is_focused(window)))
    }

    /// Gives the front pane the keyboard when nothing that takes typing has it, so the deck brought forward shows a
    /// caret. `true` when it moved the keyboard. A page over the deck or over the front chat, a terminal or any text
    /// box keeps it; a page over a chat behind another tab does not.
    pub fn ensure_active_pane_focused(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.state.read(cx).overlay != ActiveOverlay::None {
            return false;
        }
        let page = self.state.read(cx).active_host_id().and_then(|id| self.overlays.get(id)).and_then(|o| o.focus_handle(cx));
        if let Some(page) = page {
            if page.contains_focused(window, cx) || self.is_terminal_focused(window, cx) || crate::app::has_input_context(&window.context_stack()) {
                return false;
            }
            window.focus(&page, cx);
            return true;
        }
        let state = self.state.read(cx);
        if self.is_terminal_focused(window, cx) || crate::app::has_input_context(&window.context_stack()) {
            return false;
        }
        match state.active_host_id().and_then(|id| self.pane(id)).cloned() {
            Some(LivePane::Chat(chat)) => {
                if chat.read(cx).has_text_input_focused(window, cx) {
                    return false;
                }
                chat.update(cx, |chat, cx| chat.take_focus(window, cx));
                true
            }
            Some(LivePane::Terminal(term)) => {
                let handle = term.read(cx).focus_handle();
                window.focus(&handle, cx);
                true
            }
            None => false,
        }
    }

    pub fn active_pane_kind(&self, cx: &App) -> &'static str {
        match self.state.read(cx).active_host_id().and_then(|id| self.pane(id)) {
            Some(LivePane::Chat(_)) => "chat",
            Some(LivePane::Terminal(_)) => "terminal",
            None => "none",
        }
    }

    /// A Ctrl+V that no text box or terminal took goes to the front pane. `false` when there is none to take it.
    pub fn paste_into_active_pane(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.active_has_overlay(cx) {
            return false;
        }
        let state = self.state.read(cx);
        if state.overlay != ActiveOverlay::None {
            return false;
        }
        match state.active_host_id().and_then(|id| self.pane(id)).cloned() {
            Some(LivePane::Chat(chat)) => chat.update(cx, |chat, cx| chat.paste_from_outside(window, cx)),
            Some(LivePane::Terminal(term)) => term.update(cx, |term, cx| term.paste_from_outside(window, cx)),
            None => false,
        }
    }

    fn chat_callbacks(&self, host_id: &str, sender: Option<HostSender>) -> ChatCallbacks {
        let (swarm, mcp, frames, agy) = (self.msgs.clone(), self.msgs.clone(), self.msgs.clone(), self.msgs.clone());
        let (titles, exits) = (self.sink.clone(), self.sink.clone());
        let (swarm_host, mcp_host, frame_host, title_host, exit_host, agy_host) = (
            host_id.to_string(),
            host_id.to_string(),
            host_id.to_string(),
            host_id.to_string(),
            host_id.to_string(),
            host_id.to_string(),
        );
        ChatCallbacks {
            send_host_json: Arc::new(move |json| {
                if let Some(out) = &sender {
                    out.send_raw_json(json);
                }
            }),
            open_swarm_board: Arc::new(move |channel| {
                let _ = swarm.try_send(PaneMsg::OpenSwarm { host_id: swarm_host.clone(), channel });
            }),
            open_mcp_panel: Arc::new(move || {
                let _ = mcp.try_send(PaneMsg::OpenMcp { host_id: mcp_host.clone() });
            }),
            run_agy_mcp: Arc::new(move |ask| {
                let _ = agy.try_send(PaneMsg::AgyMcp { host_id: agy_host.clone(), ask });
            }),
            mcp_frame: Arc::new(move |frame| {
                let _ = frames.try_send(PaneMsg::McpFrame { host_id: frame_host.clone(), frame });
            }),
            on_title: Arc::new(move |title| titles(AppCommand::SetTabTitle { host_id: title_host.clone(), title })),
            on_exit: Arc::new(move |_| exits(AppCommand::SetTabExited(exit_host.clone()))),
        }
    }

    /// The pane for a chat whose host had ended before it was shown: never attached, it says the session ended.
    fn ended_chat_pane(&mut self, tab: &TabItem, window: &mut Window, cx: &mut Context<Self>) -> PaneSlot {
        let callbacks = self.chat_callbacks(&tab.host_id, None);
        let (state, sink, host_id) = (self.state.clone(), self.sink.clone(), tab.host_id.clone());
        let chat = cx.new(|cx| {
            let mut chat = ChatView::for_host(host_id, state, sink, callbacks, window, cx);
            chat.show_ended(&tab.session_id, &tab.title, cx);
            chat
        });
        PaneSlot {
            port: tab.port,
            token: tab.token.clone(),
            hibernated: false,
            pane: LivePane::Chat(chat),
            sender: None,
            _pump: Task::ready(()),
            _turn: None,
        }
    }

    /// The pane for a hibernated chat: never wakes the agent on open; fetches its saved transcript from
    /// the daemon so the conversation stays readable at 0 MB until the user sends a message or clicks Wake.
    fn hibernated_chat_pane(&mut self, tab: &TabItem, window: &mut Window, cx: &mut Context<Self>) -> PaneSlot {
        let callbacks = self.chat_callbacks(&tab.host_id, None);
        let (state, sink, host_id) = (self.state.clone(), self.sink.clone(), tab.host_id.clone());
        let chat = cx.new(|cx| {
            let mut chat = ChatView::for_host(host_id.clone(), state, sink, callbacks, window, cx);
            chat.show_hibernated(&tab.session_id, &tab.title, cx);
            chat
        });
        let reply = self.bridge.hibernated_transcript(tab.host_id.clone());
        let weak = chat.downgrade();
        let pump = cx.spawn_in(window, async move |_, cx| {
            let Tagged { result, .. } = reply.await;
            if let Ok(transcript) = result {
                let _ = weak.update(cx, |chat, cx| chat.apply_hibernated_transcript(&transcript.lines, cx));
            }
        });
        PaneSlot {
            port: tab.port,
            token: tab.token.clone(),
            hibernated: true,
            pane: LivePane::Chat(chat),
            sender: None,
            _pump: pump,
            _turn: None,
        }
    }

    /// Tells the chat's MCP manager, when it has one, whether a turn is running.
    fn watch_turn(&mut self, host_id: String, chat: &Entity<ChatView>, cx: &mut Context<Self>) -> Subscription {
        cx.observe(chat, move |this, chat, cx| {
            let active = matches!(chat.read(cx).model().state(), ChatState::Busy | ChatState::Waiting);
            if let Some(view) = this.mcp_view(&host_id) {
                view.update(cx, |v, cx| v.set_turn_active(active, cx));
            }
        })
    }

    fn chat_pane(&mut self, tab: &TabItem, window: &mut Window, cx: &mut Context<Self>) -> PaneSlot {
        let host_id = tab.host_id.clone();
        let (events, rx) = async_channel::unbounded::<HostEvent>();
        let sender = self.bridge.attach(&host_id, tab.port, &tab.token, events);
        let callbacks = self.chat_callbacks(&host_id, Some(sender.clone()));
        let (state, sink) = (self.state.clone(), self.sink.clone());
        let chat = cx.new(|cx| ChatView::for_host(host_id.clone(), state, sink, callbacks, window, cx));
        let turn = self.watch_turn(host_id, &chat, cx);
        let weak = chat.downgrade();
        let pump = cx.spawn_in(window, async move |_, cx| {
            while let Ok(HostEvent { event, .. }) = rx.recv().await {
                let applied = weak.update(cx, |chat, cx| match event {
                    HostStreamEvent::Connected => chat.set_connected(true, cx),
                    HostStreamEvent::Disconnected { .. } => chat.set_connected(false, cx),
                    HostStreamEvent::TextFrame(raw) => chat.apply_text_frame(&raw, cx),
                    HostStreamEvent::BinaryData(bytes) => chat.apply_binary(&bytes, cx),
                });
                if applied.is_err() {
                    break;
                }
            }
        });
        PaneSlot {
            port: tab.port,
            token: tab.token.clone(),
            hibernated: false,
            pane: LivePane::Chat(chat),
            sender: Some(sender),
            _pump: pump,
            _turn: Some(turn),
        }
    }

    fn terminal_pane(&mut self, tab: &TabItem, window: &mut Window, cx: &mut Context<Self>) -> PaneSlot {
        let host_id = tab.host_id.clone();
        let (events, rx) = async_channel::unbounded::<HostEvent>();
        let sender = self.bridge.attach(&host_id, tab.port, &tab.token, events);
        let callbacks = {
            let (input, resize) = (sender.clone(), sender.clone());
            let (copy, link, keys, titles, zoom) =
                (self.sink.clone(), self.sink.clone(), self.sink.clone(), self.sink.clone(), self.sink.clone());
            let title_host = host_id.clone();
            TerminalCallbacks {
                on_input: Arc::new(move |bytes| {
                    input.send_input(&input_text(&bytes));
                }),
                on_resize: Arc::new(move |cols, rows| {
                    resize.send_resize(cols, rows);
                }),
                on_copy: Arc::new(move |text| copy(AppCommand::CopyText(text))),
                on_paste_request: Arc::new(paste_content),
                on_open_link: Arc::new(move |uri| link(AppCommand::OpenLink(uri))),
                on_list_key: Arc::new(move |name| {
                    if let Some(key) = ListNavKey::from_key_name(name) {
                        keys(AppCommand::ListKey(key));
                    }
                }),
                on_title: Arc::new(move |title| titles(AppCommand::SetTabTitle { host_id: title_host.clone(), title })),
                on_zoom: Some(Arc::new(move |step| zoom(AppCommand::StepTerminalFont(step)))),
            }
        };
        let look = self.look.clone();
        let term = cx.new(|cx| TerminalView::new(callbacks, look, cx));
        let weak = term.downgrade();
        let sink = self.sink.clone();
        let pump = cx.spawn_in(window, async move |_, cx| {
            let mut stream_end: Option<u64> = None;
            while let Ok(HostEvent { host_id, event }) = rx.recv().await {
                let applied = weak.update(cx, |term, cx| match event {
                    HostStreamEvent::BinaryData(bytes) => {
                        stream_end = stream_end.map(|end| end + bytes.len() as u64);
                        term.feed_bytes(&bytes, cx);
                    }
                    HostStreamEvent::TextFrame(raw) => match parse_terminal_frame(&raw) {
                        TerminalFrame::Snapshot { start, cols, rows, title, cut } => {
                            term.apply_snapshot(snapshot_resets(stream_end, start, cut), cols, rows, cx);
                            stream_end = Some(start);
                            if !title.is_empty() {
                                sink(AppCommand::SetTabTitle { host_id, title });
                            }
                        }
                        TerminalFrame::Title(title) => sink(AppCommand::SetTabTitle { host_id, title }),
                        TerminalFrame::Exit(code) => term.set_exited(code, cx),
                        TerminalFrame::Other => {}
                    },
                    HostStreamEvent::Connected | HostStreamEvent::Disconnected { .. } => {}
                });
                if applied.is_err() {
                    break;
                }
            }
        });
        PaneSlot {
            port: tab.port,
            token: tab.token.clone(),
            hibernated: false,
            pane: LivePane::Terminal(term),
            sender: Some(sender),
            _pump: pump,
            _turn: None,
        }
    }

    fn drop_pane(&mut self, host_id: &str) {
        if self.panes.remove(host_id).is_some_and(|slot| !slot.is_unattached()) {
            self.bridge.detach(host_id);
        }
    }

    /// Follows the deck: panes for hosts that left it (or moved) are dropped and detached, overlays on them close,
    /// and terminals take the settings' look.
    fn reconcile(&mut self, cx: &mut Context<Self>) {
        let state = self.state.read(cx);
        let wanted = wanted_hosts(state.deck.all_tabs());
        let look = terminal_look(&state.settings);
        let chat_font = state.settings.terminal_font.clone();
        let stale = stale_panes(self.panes.iter().map(|(id, s)| (id.as_str(), s.port, s.token.as_str())), &wanted);
        for id in stale {
            self.drop_pane(&id);
        }
        let before = self.overlays.len();
        self.overlays.retain(|id, _| wanted.contains_key(id));
        self.mcp_pending.retain(|_, host| wanted.contains_key(host));
        if self.overlays.len() != before {
            cx.notify();
        }
        if self.chat_font_seen.as_deref() != Some(chat_font.as_str()) {
            crate::theme::set_chat_mono(&chat_font, cx);
            self.chat_font_seen = Some(chat_font);
            for slot in self.panes.values() {
                if let LivePane::Chat(chat) = &slot.pane {
                    chat.update(cx, |_, cx| cx.notify());
                }
            }
        }
        if look != self.look {
            self.look = look;
            for slot in self.panes.values() {
                if let LivePane::Terminal(term) = &slot.pane {
                    let look = self.look.clone();
                    term.update(cx, |term, cx| term.set_look(look, cx));
                }
            }
        }
    }

    fn take(&mut self, msg: PaneMsg, window: &mut Window, cx: &mut Context<Self>) {
        match msg {
            PaneMsg::OpenSwarm { host_id, channel } => self.open_swarm(host_id, channel, window, cx),
            PaneMsg::OpenMcp { host_id } => self.open_mcp(host_id, window, cx),
            PaneMsg::CloseOverlay { host_id } => self.close_overlay(&host_id, window, cx),
            PaneMsg::McpFrame { host_id, frame } => self.take_mcp_frame(&host_id, frame, cx),
            PaneMsg::PollBoard { host_id, etag } => {
                if self.overlay_of(&host_id) != Some(PaneOverlay::Swarm) {
                    return;
                }
                let reply = self.bridge.swarm_board(host_id, etag);
                cx.spawn(async move |this: WeakEntity<Self>, cx| {
                    let Tagged { host_id, result } = reply.await;
                    let _ = this.update(cx, |this, cx| {
                        let Some(view) = this.swarm_view(&host_id) else { return };
                        view.update(cx, |view, cx| match result {
                            Ok(snapshot) => view.apply_board(snapshot, cx),
                            Err(_) => view.apply_poll_error(cx),
                        });
                    });
                })
                .detach();
            }
            PaneMsg::PollMember { host_id, conversation, etag } => {
                if self.overlay_of(&host_id) != Some(PaneOverlay::Swarm) {
                    return;
                }
                let reply = self.bridge.swarm_member(host_id, conversation.clone(), etag);
                cx.spawn(async move |this: WeakEntity<Self>, cx| {
                    let Tagged { host_id, result } = reply.await;
                    let _ = this.update(cx, |this, cx| {
                        let Some(view) = this.swarm_view(&host_id) else { return };
                        view.update(cx, |view, cx| match result {
                            Ok(transcript) => view.apply_member(conversation, transcript, cx),
                            Err(e) if e.status() == Some(404) => view.apply_member_missing(conversation, cx),
                            Err(_) => view.apply_poll_error(cx),
                        });
                    });
                })
                .detach();
            }
            PaneMsg::McpRefresh { host_id } => self.mcp_refresh(host_id, cx),
            PaneMsg::McpMutate { host_id, request } => {
                let reply = self.bridge.mcp_mutate(host_id, request, true);
                self.await_mcp(reply, cx);
            }
            PaneMsg::McpLive { host_id, payload } => self.send_mcp_live(&host_id, payload, cx),
            PaneMsg::AgyMcp { host_id, ask } => self.run_agy_mcp(host_id, ask, cx),
        }
    }

    fn open_swarm(&mut self, host_id: String, channel: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        let view = self.swarm_for(&host_id, window, cx);
        self.overlays.entry(host_id.clone()).or_default().open = Some(PaneOverlay::Swarm);
        view.update(cx, |view, cx| view.set_host(host_id, channel, cx));
        cx.notify();
    }

    fn open_mcp(&mut self, host_id: String, window: &mut Window, cx: &mut Context<Self>) {
        let view = self.mcp_for(&host_id, window, cx);
        self.overlays.entry(host_id.clone()).or_default().open = Some(PaneOverlay::Mcp);
        let (live, agent) = (!self.is_agy(&host_id, cx), self.agent_of(&host_id, cx));
        view.update(cx, |view, cx| view.set_host(host_id.clone(), live, agent, cx));
        self.mcp_refresh(host_id, cx);
        cx.notify();
    }

    /// Closes the page over a chat; the chat takes the keyboard back if it is the tab in front.
    fn close_overlay(&mut self, host_id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(overlay) = self.overlays.get_mut(host_id).filter(|o| o.open.is_some()) else { return };
        overlay.open = None;
        if self.state.read(cx).active_host_id() == Some(host_id) {
            self.pending_focus = Some(host_id.to_string());
            cx.defer_in(window, |this, window, cx| this.focus_pending(window, cx));
        }
        cx.notify();
    }

    /// A host's `mcp` frame: the answer to one of the manager's requests, or to a `/mcp` subcommand typed in the
    /// chat, whose servers the manager shows too. A manager request that already timed out is not taken late.
    fn take_mcp_frame(&mut self, host_id: &str, frame: Value, cx: &mut Context<Self>) {
        let request = frame.get("request").and_then(Value::as_str).unwrap_or_default().to_string();
        let asked = self.mcp_pending.remove(&request).is_some();
        let Some(view) = self.mcp_view(host_id) else { return };
        if asked {
            view.update(cx, |view, cx| view.apply_live_mcp_json(frame, cx));
        } else if !request.starts_with(PANEL_REQUEST) {
            view.update(cx, |view, cx| view.apply_live_servers(&frame, cx));
        }
    }

    fn agent_of(&self, host_id: &str, cx: &App) -> String {
        if self.is_agy(host_id, cx) {
            return AGY_AGENT.to_string();
        }
        match self.pane(host_id) {
            Some(LivePane::Chat(chat)) => chat.read(cx).model().catalog.agent.clone(),
            _ => String::new(),
        }
    }

    fn chat_note(&self, host_id: &str, tone: Tone, text: String, cx: &mut Context<Self>) {
        if let Some(LivePane::Chat(chat)) = self.pane(host_id).cloned() {
            chat.update(cx, |chat, cx| chat.post_note(tone, text, cx));
        }
    }

    /// An Antigravity `/mcp` subcommand (`runMcpCommand`): read or change its config through the daemon and say in
    /// the chat what came of it. The manager, when the chat has one, shows the change too.
    fn run_agy_mcp(&mut self, host_id: String, ask: McpAsk, cx: &mut Context<Self>) {
        let Some(request) = mutate_request_of(&ask) else {
            if ask != McpAsk::List {
                return;
            }
            let reply = self.bridge.mcp_snapshot(host_id, true);
            cx.spawn(async move |this: WeakEntity<Self>, cx| {
                let Tagged { host_id, result } = reply.await;
                let _ = this.update(cx, |this, cx| this.agy_listed(&host_id, result, cx));
            })
            .detach();
            return;
        };
        let done = mutation_note(&ask).unwrap_or_default();
        let reply = self.bridge.mcp_mutate(host_id, request, true);
        cx.spawn(async move |this: WeakEntity<Self>, cx| {
            let Tagged { host_id, result } = reply.await;
            let _ = this.update(cx, |this, cx| this.agy_changed(&host_id, done, result, cx));
        })
        .detach();
    }

    /// A typed `/mcp list`'s answer: a note naming each server. The manager, if open and not mid-change, shows them.
    fn agy_listed(&mut self, host_id: &str, result: Result<McpSnapshot, ClientError>, cx: &mut Context<Self>) {
        match result {
            Ok(snapshot) => {
                let note = summary_note(&PanelData::from_agy(&snapshot));
                if let Some(view) = self.mcp_view(host_id) {
                    view.update(cx, |view, cx| {
                        if !view.is_busy() {
                            view.apply_agy_snapshot(snapshot, cx);
                        }
                    });
                }
                self.chat_note(host_id, Tone::Plain, note, cx);
            }
            Err(e) => {
                let text = match &e {
                    ClientError::Http { message, .. } if message.trim().is_empty() => "Could not list Antigravity MCP servers.".to_string(),
                    _ => mcp_error(&e),
                };
                self.chat_note(host_id, Tone::Error, text, cx);
            }
        }
    }

    /// A typed `/mcp enable|disable|remove|add`'s answer: the note saying what changed, or why it did not.
    fn agy_changed(&mut self, host_id: &str, done: String, result: Result<McpSnapshot, ClientError>, cx: &mut Context<Self>) {
        match result {
            Ok(snapshot) => {
                if let Some(view) = self.mcp_view(host_id) {
                    view.update(cx, |view, cx| view.apply_agy_change(snapshot, cx));
                }
                self.chat_note(host_id, Tone::Plain, done, cx);
            }
            Err(e) => self.chat_note(host_id, Tone::Error, mcp_error(&e), cx),
        }
    }

    /// Antigravity's MCP servers are read from disk through the daemon; Claude's and Codex's are asked live. The
    /// session's provider decides; the catalog reads "Claude" until the host's first catalog frame has come.
    fn is_agy(&self, host_id: &str, cx: &App) -> bool {
        if let Some(session) = self.state.read(cx).session(host_id) {
            return session.provider.eq_ignore_ascii_case(AGY_PROVIDER);
        }
        matches!(self.pane(host_id), Some(LivePane::Chat(chat)) if chat.read(cx).model().catalog.agent == AGY_AGENT)
    }

    fn mcp_refresh(&mut self, host_id: String, cx: &mut Context<Self>) {
        if self.mcp_view(&host_id).is_none_or(|view| view.read(cx).is_live()) {
            self.send_mcp_live(&host_id, live_status_request(), cx);
        } else {
            let reply = self.bridge.mcp_snapshot(host_id, true);
            self.await_mcp(reply, cx);
        }
    }

    fn await_mcp(&self, reply: impl std::future::Future<Output = Tagged<McpSnapshot>> + 'static, cx: &mut Context<Self>) {
        cx.spawn(async move |this: WeakEntity<Self>, cx| {
            let Tagged { host_id, result } = reply.await;
            let _ = this.update(cx, |this, cx| {
                let Some(view) = this.mcp_view(&host_id) else { return };
                view.update(cx, |view, cx| match result {
                    Ok(snapshot) => view.apply_agy_snapshot(snapshot, cx),
                    Err(e) => view.apply_error(mcp_error(&e), cx),
                });
            });
        })
        .detach();
    }

    /// Sent on the pane's own socket: the host answers only the viewer that asked. An answer that has not come in
    /// `MCP_ANSWER_WAIT` never will (the frame was dropped, the host went away mid-request): the manager stops
    /// waiting on it then, so it is never left loading for good.
    fn send_mcp_live(&mut self, host_id: &str, payload: Value, cx: &mut Context<Self>) {
        self.next_request += 1;
        let request = format!("{PANEL_REQUEST}{}", self.next_request);
        let frame = mcp_command(request.clone(), payload);
        let sent = self.panes.get(host_id).is_some_and(|slot| slot.sender.as_ref().is_some_and(|sender| sender.send_raw_json(frame)));
        let Some(view) = self.mcp_view(host_id) else { return };
        if !sent {
            view.update(cx, |view, cx| view.apply_error("This session is not connected.".into(), cx));
            return;
        }
        self.mcp_pending.insert(request.clone(), host_id.to_string());
        let wait = cx.background_executor().timer(MCP_ANSWER_WAIT);
        cx.spawn(async move |this: WeakEntity<Self>, cx| {
            wait.await;
            let _ = this.update(cx, |this, cx| this.mcp_timed_out(&request, cx));
        })
        .detach();
    }

    fn mcp_timed_out(&mut self, request: &str, cx: &mut Context<Self>) {
        let Some(host_id) = self.mcp_pending.remove(request) else { return };
        if let Some(view) = self.mcp_view(&host_id) {
            view.update(cx, |view, cx| view.apply_timeout(cx));
        }
    }
}

fn mcp_error(e: &ClientError) -> String {
    match e {
        ClientError::Http { message, .. } if !message.is_empty() => message.clone(),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tab(host: &str, port: u16, token: &str) -> TabItem {
        TabItem { host_id: host.into(), port, token: token.into(), ..TabItem::default() }
    }

    #[test]
    fn terminal_frames_read_the_snapshot_title_and_exit() {
        assert_eq!(
            parse_terminal_frame(r#"{"type":"snapshot","start":42,"end":50,"title":"pwsh","cols":120,"rows":30,"kind":"terminal"}"#),
            TerminalFrame::Snapshot { start: 42, cols: 120, rows: 30, title: "pwsh".into(), cut: false }
        );
        assert_eq!(
            parse_terminal_frame(r#"{"type":"snapshot","start":0,"cols":70000,"rows":-1,"cut":true}"#),
            TerminalFrame::Snapshot { start: 0, cols: 0, rows: 0, title: String::new(), cut: true },
            "sizes out of range are no size"
        );
        assert_eq!(parse_terminal_frame(r#"{"type":"title","title":"vim"}"#), TerminalFrame::Title("vim".into()));
        assert_eq!(parse_terminal_frame(r#"{"type":"exit","code":3}"#), TerminalFrame::Exit(3));
        assert_eq!(parse_terminal_frame(r#"{"type":"size","cols":80,"rows":24}"#), TerminalFrame::Other);
        assert_eq!(parse_terminal_frame("not json"), TerminalFrame::Other);
    }

    #[test]
    fn a_snapshot_starts_over_unless_it_continues_the_stream() {
        assert!(snapshot_resets(None, 500, false), "the first attach starts clean");
        assert!(snapshot_resets(Some(0), 0, false), "a ring from the start replays everything");
        assert!(!snapshot_resets(Some(900), 900, false), "a reconnect that resumes after the last byte keeps the screen");
        assert!(snapshot_resets(Some(900), 1400, false), "bytes the ring dropped meanwhile cannot be stitched");
        assert!(snapshot_resets(Some(900), 900, true), "a cut snapshot starts mid-line");
    }

    #[test]
    fn terminal_input_is_utf8_and_stray_bytes_keep_their_value() {
        assert_eq!(input_text("héllo\r".as_bytes()), "héllo\r");
        assert_eq!(input_text(&[0x1b, b'[', b'M', 0xa0, 0x21]).chars().map(u32::from).collect::<Vec<_>>(), vec![0x1b, 0x5b, 0x4d, 0xa0, 0x21]);
    }

    #[test]
    fn the_terminal_look_follows_settings_and_falls_back_on_nonsense() {
        let mut s = Settings { terminal_font: "JetBrains Mono".into(), terminal_font_size: 14.0, terminal_scheme: "One Half Dark".into(), ..Settings::default() };
        let look = terminal_look(&s);
        assert_eq!((look.font_family.as_str(), look.font_size_pt, look.scheme), ("JetBrains Mono", 14.0, TerminalScheme::OneHalfDark));
        s.terminal_font = " ".into();
        s.terminal_font_size = f64::NAN;
        s.terminal_scheme = "Mystery".into();
        s.theme = "Light".into();
        let look = terminal_look(&s);
        assert_eq!(look.font_family, TerminalLook::default().font_family);
        assert_eq!(look.font_size_pt, TerminalLook::default().font_size_pt);
        assert_eq!(look.scheme, TerminalScheme::DeckLight, "an unknown scheme follows the app theme");
    }

    #[test]
    fn panes_are_dropped_when_their_host_leaves_or_moves() {
        let wanted = wanted_hosts([tab("h1", 4100, "a"), tab("h2", 4101, "b")].iter());
        let held = [("h1", 4100, "a"), ("h2", 4999, "b"), ("h3", 4102, "c"), ("h4", 4103, "x")];
        let mut stale = stale_panes(held.iter().copied(), &wanted);
        stale.sort();
        assert_eq!(stale, vec!["h2", "h3", "h4"]);
        assert!(stale_panes([("h1", 4100, "a")].into_iter(), &wanted).is_empty());
    }

    #[test]
    fn mcp_commands_are_wrapped_as_mcp_frames_with_their_request() {
        let frame: Value = serde_json::from_str(&mcp_command("sd-mcp-1".into(), serde_json::json!({ "action": "toggle", "name": "suno", "enabled": true }))).unwrap();
        assert_eq!(frame, serde_json::json!({ "type": "mcp", "request": "sd-mcp-1", "action": "toggle", "name": "suno", "enabled": true }));
        let bare: Value = serde_json::from_str(&mcp_command("r".into(), Value::Null)).unwrap();
        assert_eq!(bare, serde_json::json!({ "type": "mcp", "request": "r" }));
    }

    use std::cell::Cell;
    use std::rc::Rc;
    use std::sync::Mutex;
    use std::time::Duration;

    use gpui_kit::component::input::{Input, InputState};
    use gpui_kit::{FocusHandle, Focusable as _, Modifiers, Pixels, Point, ScrollDelta, ScrollEvent, point, px, size};

    use gpui_test::{TestAppContext, VisualTestContext};
    use sd_protocol::{DesktopSessionEntry, DesktopSnapshot};

    fn frame(cx: &mut VisualTestContext) {
        cx.run_until_parked();
        cx.update(|window, cx| {
            let _ = window.draw(cx);
        });
    }

    struct Front {
        state: Entity<AppState>,
        host: Entity<PaneHost>,
        elsewhere: FocusHandle,
        other_box: Entity<InputState>,
        wheel_reached: Rc<Cell<bool>>,
        _redraw: Subscription,
        _pastes: Subscription,
    }

    impl Render for Front {
        fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let state = self.state.read(cx);
            let tab = state.active_host_id().and_then(|id| state.deck.all_tabs().find(|t| t.host_id == id)).cloned();
            let pane = tab.and_then(|tab| self.host.update(cx, |host, cx| host.pane_for(&tab, window, cx)));
            let reached = self.wheel_reached.clone();
            div()
                .relative()
                .size_full()
                .flex()
                .flex_col()
                .child(div().id("elsewhere").track_focus(&self.elsewhere).h(px(20.)).w_full().on_scroll(move |_, _, _| reached.set(true)))
                .child(Input::new(&self.other_box))
                .child(div().flex_1().children(pane))
        }
    }

    fn chat_entry(host: &str, port: u16) -> DesktopSessionEntry {
        DesktopSessionEntry {
            host_id: host.into(),
            session_id: format!("s-{host}"),
            name: host.into(),
            provider: "Claude".into(),
            kind: "chat".into(),
            port,
            token: "t".into(),
            ..Default::default()
        }
    }

    fn chat_of(host: &Entity<PaneHost>, id: &str, cx: &mut VisualTestContext) -> Entity<ChatView> {
        match host.read_with(cx, |h, _| h.pane(id).cloned()) {
            Some(LivePane::Chat(chat)) => chat,
            _ => panic!("{id} has a chat pane"),
        }
    }

    fn box_focused(chat: &Entity<ChatView>, cx: &mut VisualTestContext) -> bool {
        cx.update(|window, cx| chat.read(cx).composer_focused(window, cx))
    }

    fn open(state: &Entity<AppState>, id: &str, cx: &mut VisualTestContext) {
        state.update(cx, |s, cx| {
            s.handle(AppCommand::OpenSession(id.into()));
            cx.notify();
        });
        frame(cx);
        frame(cx);
    }

    fn term_entry(host: &str, port: u16) -> DesktopSessionEntry {
        DesktopSessionEntry { kind: "terminal".into(), ..chat_entry(host, port) }
    }

    /// The bridge's runtime is never driven, so no pane connects to anything.
    fn front_window(
        app: &mut TestAppContext,
        sessions: Vec<DesktopSessionEntry>,
    ) -> (tokio::runtime::Runtime, Entity<AppState>, Entity<PaneHost>, &mut VisualTestContext) {
        front_window_with(app, sessions, Arc::new(|_| {}))
    }

    fn front_window_with(
        app: &mut TestAppContext,
        sessions: Vec<DesktopSessionEntry>,
        sink: AppActionSink,
    ) -> (tokio::runtime::Runtime, Entity<AppState>, Entity<PaneHost>, &mut VisualTestContext) {
        let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let bridge = LiveBridgeHandle::new(runtime.handle().clone());
        app.update(gpui_kit::init);
        let (front, cx) = app.add_window_view(|window, cx| {
            let state = cx.new(|_| {
                let mut s = AppState::default();
                s.apply_snapshot(DesktopSnapshot { sessions, ..Default::default() });
                s
            });
            let host = cx.new(|cx| PaneHost::new(state.clone(), sink, bridge, window, cx));
            let _redraw = cx.observe(&state, |_, _, cx| cx.notify());
            let _pastes = crate::app::intercept_pastes(host.downgrade(), window.window_handle(), cx);
            let other_box = cx.new(|cx| InputState::new(window, cx));
            let (elsewhere, wheel_reached) = (cx.focus_handle(), Rc::new(Cell::new(false)));
            Front { state, host, elsewhere, other_box, wheel_reached, _redraw, _pastes }
        });
        let (state, host) = front.read_with(cx, |f, _| (f.state.clone(), f.host.clone()));
        frame(cx);
        (runtime, state, host, cx)
    }

    fn snapshot(state: &Entity<AppState>, sessions: Vec<DesktopSessionEntry>, cx: &mut VisualTestContext) {
        state.update(cx, |s, cx| {
            s.apply_snapshot(DesktopSnapshot { sessions, ..Default::default() });
            cx.notify();
        });
        frame(cx);
        frame(cx);
    }

    fn take_msg(host: &Entity<PaneHost>, msg: PaneMsg, cx: &mut VisualTestContext) {
        cx.update(|window, cx| host.update(cx, |h, cx| h.take(msg, window, cx)));
        frame(cx);
        frame(cx);
    }

    /// Opens a page over a chat the way the chat asks for it.
    fn open_overlay(host: &Entity<PaneHost>, id: &str, kind: PaneOverlay, cx: &mut VisualTestContext) {
        let msg = match kind {
            PaneOverlay::Swarm => PaneMsg::OpenSwarm { host_id: id.into(), channel: None },
            PaneOverlay::Mcp => PaneMsg::OpenMcp { host_id: id.into() },
        };
        take_msg(host, msg, cx);
        assert_eq!(host.read_with(cx, |h, _| h.overlay_of(id)), Some(kind), "control: the page is open over {id}");
    }

    /// Closes it the way its own close button does.
    fn close_overlay(host: &Entity<PaneHost>, id: &str, cx: &mut VisualTestContext) {
        take_msg(host, PaneMsg::CloseOverlay { host_id: id.into() }, cx);
        assert_eq!(host.read_with(cx, |h, _| h.overlay_of(id)), None);
    }

    fn board_of(host: &Entity<PaneHost>, id: &str, cx: &mut VisualTestContext) -> Entity<SwarmBoardView> {
        host.read_with(cx, |h, _| h.swarm_view(id)).expect("the chat has a board")
    }

    fn manager_of(host: &Entity<PaneHost>, id: &str, cx: &mut VisualTestContext) -> Entity<McpPanelView> {
        host.read_with(cx, |h, _| h.mcp_view(id)).expect("the chat has an MCP manager")
    }

    fn board_focused(host: &Entity<PaneHost>, id: &str, cx: &mut VisualTestContext) -> bool {
        let board = board_of(host, id, cx);
        cx.update(|window, cx| board.read(cx).focus_handle().is_focused(window))
    }

    fn manager_focused(host: &Entity<PaneHost>, id: &str, cx: &mut VisualTestContext) -> bool {
        let manager = manager_of(host, id, cx);
        cx.update(|window, cx| manager.read(cx).focus_handle().is_focused(window))
    }

    fn command(state: &Entity<AppState>, cmd: AppCommand, cx: &mut VisualTestContext) {
        state.update(cx, |s, cx| {
            let _ = s.handle(cmd);
            cx.notify();
        });
        frame(cx);
    }

    fn front(cx: &mut VisualTestContext) -> Entity<Front> {
        cx.update(|window, _| window.root::<Front>().flatten().expect("the window shows the front"))
    }

    fn ctrl_v_with_nothing_focused(cx: &mut VisualTestContext) {
        cx.update(|window, cx| window.blur(cx));
        frame(cx);
        assert!(cx.update(|window, cx| window.focused(cx).is_none()), "control: nothing has the keyboard");
        cx.simulate_keystrokes("ctrl-v");
        frame(cx);
    }

    fn ctrl_v_with_a_button_focused(cx: &mut VisualTestContext) {
        let elsewhere = front(cx).read_with(cx, |f, _| f.elsewhere.clone());
        cx.update(|window, cx| window.focus(&elsewhere, cx));
        frame(cx);
        assert!(cx.update(|window, cx| elsewhere.is_focused(window) && window.focused(cx).is_some()), "control: the button has the keyboard");
        cx.simulate_keystrokes("ctrl-v");
        frame(cx);
    }

    type Typed = Arc<Mutex<Vec<Vec<u8>>>>;

    fn recording_terminal(host: &Entity<PaneHost>, id: &str, cx: &mut VisualTestContext) -> (Entity<TerminalView>, Typed) {
        let Some(LivePane::Terminal(term)) = host.read_with(cx, |h, _| h.pane(id).cloned()) else { panic!("{id} is a terminal") };
        let typed = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
        let callbacks = TerminalCallbacks {
            on_input: Arc::new({
                let typed = typed.clone();
                move |bytes| typed.lock().unwrap().push(bytes)
            }),
            on_paste_request: Arc::new(|| PasteContent::Text("spoken".into())),
            ..TerminalCallbacks::default()
        };
        term.update(cx, |t, _| t.set_callbacks(callbacks));
        (term, typed)
    }

    fn term_focused(term: &Entity<TerminalView>, cx: &mut VisualTestContext) -> bool {
        cx.update(|window, cx| term.read(cx).focus_handle().is_focused(window))
    }

    fn box_text(chat: &Entity<ChatView>, cx: &mut VisualTestContext) -> String {
        chat.read_with(cx, |chat, cx| chat.composer_text(cx))
    }

    type Sent = Arc<std::sync::Mutex<Vec<AppCommand>>>;

    fn recording() -> (AppActionSink, Sent) {
        let sent: Sent = Arc::default();
        let into = sent.clone();
        (Arc::new(move |cmd| into.lock().unwrap().push(cmd)), sent)
    }

    #[test]
    fn a_chat_tells_the_deck_its_new_name_and_that_its_host_ended() {
        let mut app = TestAppContext::single();
        let (sink, sent) = recording();
        let (_runtime, state, host, cx) = front_window_with(&mut app, vec![chat_entry("h1", 4101)], sink);
        open(&state, "h1", cx);
        let chat = chat_of(&host, "h1", cx);
        sent.lock().unwrap().clear();
        chat.update(cx, |chat, cx| {
            chat.apply_text_frame(r#"{"type":"title","title":"renamed by the host"}"#, cx);
            chat.apply_text_frame(r#"{"type":"title","title":"renamed by the host"}"#, cx);
            chat.apply_text_frame(r#"{"type":"renamed","request":"r1","ok":true,"name":"named here"}"#, cx);
            chat.apply_text_frame(r#"{"type":"exit","code":3}"#, cx);
        });
        let sent = sent.lock().unwrap().clone();
        assert_eq!(
            sent,
            vec![
                AppCommand::SetTabTitle { host_id: "h1".into(), title: "renamed by the host".into() },
                AppCommand::SetTabTitle { host_id: "h1".into(), title: "named here".into() },
                AppCommand::SetTabExited("h1".into()),
            ],
            "a title said twice is told once"
        );
        assert!(chat.read_with(cx, |chat, _| chat.model().state() == sd_chat_core::model::ChatState::Ended), "the pane itself shows the end");
    }

    #[test]
    fn a_chat_open_when_its_host_ends_keeps_its_pane_and_conversation() {
        let mut app = TestAppContext::single();
        let (_runtime, state, host, cx) = front_window(&mut app, vec![chat_entry("h1", 4101)]);
        open(&state, "h1", cx);
        let live = chat_of(&host, "h1", cx);
        snapshot(&state, vec![DesktopSessionEntry { host_exited: true, ..chat_entry("h1", 4101) }], cx);
        open(&state, "h1", cx);
        assert_eq!(chat_of(&host, "h1", cx).entity_id(), live.entity_id(), "the pane that showed the conversation stays");
        assert!(!host.read_with(cx, |h, _| h.panes["h1"].is_unattached()));
    }

    #[test]
    fn a_chat_whose_host_had_already_ended_opens_as_an_ended_chat_without_attaching() {
        let mut app = TestAppContext::single();
        let ended = DesktopSessionEntry { host_exited: true, ..chat_entry("h1", 4101) };
        let (_runtime, state, host, cx) = front_window(&mut app, vec![ended, term_entry("h2", 4102)]);
        open(&state, "h1", cx);
        let chat = chat_of(&host, "h1", cx);
        assert!(chat.read_with(cx, |chat, _| chat.model().state() == sd_chat_core::model::ChatState::Ended), "the pane says the session ended");
        assert!(host.read_with(cx, |h, _| h.panes["h1"].is_unattached()), "and nothing was attached to a host that is gone");

        let ended_term = DesktopSessionEntry { host_exited: true, ..term_entry("h3", 4103) };
        snapshot(&state, vec![chat_entry("h1", 4101), term_entry("h2", 4102), ended_term], cx);
        open(&state, "h1", cx);
        assert!(!host.read_with(cx, |h, _| h.panes["h1"].is_unattached()), "a host back at the same port is attached afresh");
        open(&state, "h3", cx);
        assert!(host.read_with(cx, |h, _| h.pane("h3").is_none()), "an ended terminal keeps the card: it has no page to show");
    }

    #[test]
    fn the_chat_brought_to_the_front_takes_the_keyboard_unless_a_page_is_over_the_deck() {
        let mut app = TestAppContext::single();
        let (_runtime, state, host, cx) = front_window(&mut app, vec![chat_entry("h1", 4101), chat_entry("h2", 4102)]);

        open(&state, "h1", cx);
        let first = chat_of(&host, "h1", cx);
        assert!(box_focused(&first, cx), "a chat opened for the first time takes the keyboard once its pane exists");

        open(&state, "h2", cx);
        let second = chat_of(&host, "h2", cx);
        assert!(box_focused(&second, cx), "switching sessions moves the keyboard to the new front chat");

        open(&state, "h1", cx);
        assert!(box_focused(&first, cx), "a pane that already exists takes it straight away");

        cx.update(|window, cx| window.blur(cx));
        open(&state, "h1", cx);
        assert!(box_focused(&first, cx), "clicking the session already in front gives it the keyboard back");

        state.update(cx, |s, cx| {
            s.handle(AppCommand::OpenSettings);
            cx.notify();
        });
        cx.update(|window, cx| window.blur(cx));
        open(&state, "h2", cx);
        assert!(!box_focused(&second, cx), "an open settings page keeps the keyboard");
    }

    #[test]
    fn a_snapshot_never_moves_the_keyboard_and_a_page_over_a_chat_holds_it_only_over_its_own_tab() {
        let mut app = TestAppContext::single();
        let sessions = vec![chat_entry("h1", 4101), chat_entry("h2", 4102)];
        let (_runtime, state, host, cx) = front_window(&mut app, sessions.clone());
        open(&state, "h1", cx);
        let first = chat_of(&host, "h1", cx);
        assert!(box_focused(&first, cx), "positive control: an open moves the keyboard");

        cx.update(|window, cx| window.blur(cx));
        snapshot(&state, sessions.clone(), cx);
        assert!(!box_focused(&first, cx), "the daemon's next snapshot leaves the keyboard where the person put it");
        snapshot(&state, vec![chat_entry("h2", 4102)], cx);
        let second = chat_of(&host, "h2", cx);
        assert!(!box_focused(&second, cx), "nor when the front tab goes away under it");

        snapshot(&state, sessions.clone(), cx);
        open(&state, "h1", cx);
        let first = chat_of(&host, "h1", cx);
        open_overlay(&host, "h1", PaneOverlay::Swarm, cx);
        assert!(board_focused(&host, "h1", cx), "the board opened over the chat takes the keyboard, so Esc reaches it");
        assert!(!box_focused(&first, cx));

        open(&state, "h2", cx);
        assert!(box_focused(&second, cx), "a board over another tab does not keep the keyboard from the chat in front");
        assert_eq!(host.read_with(cx, |h, _| h.overlay_of("h1")), Some(PaneOverlay::Swarm), "it stays open behind its tab");
        assert_eq!(host.read_with(cx, |h, _| h.overlay_of("h2")), None, "and the chat in front has nothing over it");
        cx.update(|window, cx| window.blur(cx));
        snapshot(&state, sessions.clone(), cx);
        assert!(!box_focused(&second, cx), "a snapshot with a board open elsewhere moves nothing either");

        open(&state, "h1", cx);
        assert!(board_focused(&host, "h1", cx), "back on its tab, the board is there again and has the keyboard");
        assert!(!box_focused(&first, cx), "not the box hidden under it");
        snapshot(&state, sessions, cx);
        assert!(board_focused(&host, "h1", cx), "a snapshot leaves it there");
        assert_eq!(chat_of(&host, "h1", cx).entity_id(), first.entity_id(), "control: the snapshot kept the pane");

        open(&state, "h1", cx);
        close_overlay(&host, "h1", cx);
        assert!(box_focused(&first, cx), "closing the board gives the chat's box the keyboard back");

        open_overlay(&host, "h1", PaneOverlay::Swarm, cx);
        open(&state, "h2", cx);
        close_overlay(&host, "h1", cx);
        assert!(box_focused(&second, cx), "a board closed behind another tab leaves the keyboard with the chat in front");
    }

    #[test]
    fn a_page_over_one_chat_covers_that_pane_alone() {
        let mut app = TestAppContext::single();
        let (_runtime, state, host, cx) = front_window(&mut app, vec![chat_entry("ov-h1", 4101), chat_entry("ov-h2", 4102)]);
        open(&state, "ov-h1", cx);
        open(&state, "ov-h2", cx);
        open_overlay(&host, "ov-h1", PaneOverlay::Mcp, cx);
        let tabs: Vec<TabItem> = state.read_with(cx, |s, _| s.deck.all_tabs().cloned().collect());
        let tab = |id: &str| tabs.iter().find(|t| t.host_id == id).cloned().expect("the tab is in the deck");
        let (left, right) = (tab("ov-h1"), tab("ov-h2"));
        let draw_both = |cx: &mut VisualTestContext| {
            let host = host.clone();
            let (left, right) = (left.clone(), right.clone());
            cx.draw(point(px(0.), px(0.)), size(px(1200.), px(600.)), move |window, cx| {
                let (a, b) = host.update(cx, |h, cx| (h.pane_for(&left, window, cx), h.pane_for(&right, window, cx)));
                div()
                    .size_full()
                    .flex()
                    .child(div().w(px(600.)).h_full().children(a))
                    .child(div().w(px(600.)).h_full().children(b))
                    .into_any_element()
            });
        };
        draw_both(cx);
        let page = cx.debug_bounds("sd-pane-overlay-ov-h1").expect("the manager is drawn over its chat");
        assert!(page.right() <= px(600.) && page.size.width > px(500.), "it fills its own column and stops at its edge: {page:?}");
        assert!(cx.debug_bounds("sd-pane-overlay-ov-h2").is_none(), "the column beside it has nothing over it");

        close_overlay(&host, "ov-h1", cx);
        draw_both(cx);
        assert!(cx.debug_bounds("sd-pane-overlay-ov-h1").is_none(), "closed, it is gone");
    }

    #[test]
    fn a_session_launched_from_a_page_over_a_chat_opens_in_front_of_it() {
        let mut app = TestAppContext::single();
        let (_runtime, state, host, cx) = front_window(&mut app, vec![chat_entry("la-h1", 4101)]);
        open(&state, "la-h1", cx);
        open_overlay(&host, "la-h1", PaneOverlay::Mcp, cx);
        assert!(manager_focused(&host, "la-h1", cx), "control: the manager has the keyboard");

        state.update(cx, |s, cx| {
            s.apply_snapshot(DesktopSnapshot { sessions: vec![chat_entry("la-h1", 4101), term_entry("la-t9", 4209)], ..Default::default() });
            let _ = s.apply_inbound(crate::state::DaemonInbound::Launched(sd_protocol::HostLaunchResult {
                host_id: "la-t9".into(),
                port: 4209,
                token: "t".into(),
                kind: "terminal".into(),
                provider: "Agy".into(),
            }));
            cx.notify();
        });
        frame(cx);
        frame(cx);
        assert_eq!(state.read_with(cx, |s, _| s.active_host_id().map(str::to_string)).as_deref(), Some("la-t9"), "the sign-in terminal is the tab in front");
        let Some(LivePane::Terminal(term)) = host.read_with(cx, |h, _| h.pane("la-t9").cloned()) else { panic!("la-t9 has a live terminal") };
        assert!(term_focused(&term, cx), "and it has the keyboard to sign in with");
        assert!(cx.debug_bounds("sd-pane-overlay-la-t9").is_none(), "nothing is drawn over it");
        assert!(!manager_focused(&host, "la-h1", cx));
        assert_eq!(host.read_with(cx, |h, _| h.overlay_of("la-h1")), Some(PaneOverlay::Mcp), "the manager waits on its own tab");
    }

    fn pending_requests(host: &Entity<PaneHost>, cx: &mut VisualTestContext) -> Vec<String> {
        let mut pending: Vec<String> = host.read_with(cx, |h, _| h.mcp_pending.keys().cloned().collect());
        pending.sort();
        pending
    }

    struct PollCount(Arc<std::sync::atomic::AtomicUsize>);

    impl PollCount {
        fn get(&self) -> usize {
            self.0.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    fn wait(cx: &mut VisualTestContext, by: Duration) {
        cx.executor().advance_clock(by);
        frame(cx);
    }

    #[test]
    fn a_live_mcp_request_nobody_answers_stops_the_manager_waiting_after_fifteen_seconds() {
        let mut app = TestAppContext::single();
        let (_runtime, state, host, cx) = front_window(&mut app, vec![chat_entry("mt-h1", 4101)]);
        open(&state, "mt-h1", cx);
        open_overlay(&host, "mt-h1", PaneOverlay::Mcp, cx);
        let manager = manager_of(&host, "mt-h1", cx);
        assert_eq!(pending_requests(&host, cx).len(), 1, "a Claude chat's manager asks its host");
        assert!(manager.read_with(cx, |m, _| m.is_loading()));

        wait(cx, MCP_ANSWER_WAIT - Duration::from_secs(1));
        assert!(manager.read_with(cx, |m, _| m.is_loading() && m.error().is_empty()), "control: a second before the limit it still waits");
        wait(cx, Duration::from_secs(2));
        assert!(manager.read_with(cx, |m, _| !m.is_loading()), "past the limit it stops waiting");
        assert_eq!(manager.read_with(cx, |m, _| m.error().to_string()), "Claude did not answer the MCP request.");
        assert!(pending_requests(&host, cx).is_empty());

        let refresh = |cx: &mut VisualTestContext| {
            manager.update(cx, |m, cx| m.refresh_quietly(cx));
            frame(cx);
            frame(cx);
        };
        let request = {
            refresh(cx);
            assert!(manager.read_with(cx, |m, _| m.is_loading() && m.error().is_empty()), "asking again clears the timeout");
            let pending = pending_requests(&host, cx);
            assert_eq!(pending.len(), 1);
            pending[0].clone()
        };
        let answer = serde_json::json!({ "type": "mcp", "request": request, "ok": true, "agent": "Claude", "live": true, "servers": [] });
        take_msg(&host, PaneMsg::McpFrame { host_id: "mt-h1".into(), frame: answer.clone() }, cx);
        assert!(manager.read_with(cx, |m, _| !m.is_loading() && m.error().is_empty() && m.data().is_some()), "an answer in time is shown");
        wait(cx, MCP_ANSWER_WAIT + Duration::from_secs(1));
        assert!(manager.read_with(cx, |m, _| m.error().is_empty()), "and no timeout follows it");

        refresh(cx);
        let late = pending_requests(&host, cx)[0].clone();
        wait(cx, MCP_ANSWER_WAIT + Duration::from_secs(1));
        let late_answer = serde_json::json!({ "type": "mcp", "request": late, "ok": false, "error": "too late" });
        take_msg(&host, PaneMsg::McpFrame { host_id: "mt-h1".into(), frame: late_answer }, cx);
        assert_eq!(
            manager.read_with(cx, |m, _| m.error().to_string()),
            "Claude did not answer the MCP request.",
            "an answer after the timeout is not taken late"
        );
    }

    #[test]
    fn the_manager_asks_a_claude_chat_live_from_the_start_and_reads_an_antigravity_one_from_disk() {
        let mut app = TestAppContext::single();
        let agy = DesktopSessionEntry { provider: "Agy".into(), ..chat_entry("ml-a1", 4102) };
        let (_runtime, state, host, cx) = front_window(&mut app, vec![chat_entry("ml-c1", 4101), agy]);
        open(&state, "ml-c1", cx);
        open_overlay(&host, "ml-c1", PaneOverlay::Mcp, cx);
        let claude = manager_of(&host, "ml-c1", cx);
        assert!(claude.read_with(cx, |m, _| m.is_live() && m.data().is_none()), "live before any answer has come");
        assert_eq!(claude.read_with(cx, |m, _| m.agent()), "Claude");
        assert_eq!(pending_requests(&host, cx).len(), 1, "and asked its host");

        open(&state, "ml-a1", cx);
        open_overlay(&host, "ml-a1", PaneOverlay::Mcp, cx);
        let agy = manager_of(&host, "ml-a1", cx);
        assert!(agy.read_with(cx, |m, _| !m.is_live()), "an Antigravity chat's servers are read from disk");
        assert_eq!(agy.read_with(cx, |m, _| m.agent()), "Antigravity");
        assert_eq!(pending_requests(&host, cx).len(), 1, "so nothing more is asked of a host");
        assert_ne!(claude.entity_id(), agy.entity_id(), "each chat has its own manager");

        let typed = serde_json::json!({ "type": "mcp", "request": "m-typed", "ok": true, "agent": "Claude", "live": true,
            "servers": [{ "name": "gh", "status": "connected", "transport": "http" }] });
        take_msg(&host, PaneMsg::McpFrame { host_id: "ml-c1".into(), frame: typed }, cx);
        assert_eq!(
            claude.read_with(cx, |m, _| m.data().map(|d| d.servers.len())),
            Some(1),
            "a typed /mcp's answer shows its servers in that chat's manager"
        );
        assert!(agy.read_with(cx, |m, _| m.data().is_none()), "and nowhere else");
    }

    fn notes(chat: &Entity<ChatView>, cx: &mut VisualTestContext) -> Vec<(Tone, String)> {
        chat.read_with(cx, |chat, _| {
            chat.model()
                .items()
                .iter()
                .filter_map(|i| match &i.body {
                    sd_chat_core::model::ItemBody::Note(n) => Some((n.tone, n.text.clone())),
                    _ => None,
                })
                .collect()
        })
    }

    fn agy_snapshot(names: &[&str]) -> McpSnapshot {
        McpSnapshot {
            servers: names
                .iter()
                .map(|n| sd_protocol::McpServer { name: n.to_string(), scope: "global".into(), transport: "http".into(), ..Default::default() })
                .collect(),
            ..McpSnapshot::default()
        }
    }

    fn refused(message: &str) -> ClientError {
        ClientError::Http { status: 400, message: message.into() }
    }

    #[test]
    fn an_antigravity_mcp_subcommand_says_in_the_chat_what_came_of_it() {
        let mut app = TestAppContext::single();
        let agy = DesktopSessionEntry { provider: "Agy".into(), ..chat_entry("am-a1", 4101) };
        let (_runtime, state, host, cx) = front_window(&mut app, vec![agy]);
        open(&state, "am-a1", cx);
        let chat = chat_of(&host, "am-a1", cx);
        let said = |host: &Entity<PaneHost>, f: &dyn Fn(&mut PaneHost, &mut Context<PaneHost>), cx: &mut VisualTestContext| {
            host.update(cx, |h, cx| f(h, cx));
            frame(cx);
        };

        said(&host, &|h, cx| h.agy_listed("am-a1", Ok(agy_snapshot(&["github", "linear"])), cx), cx);
        assert_eq!(
            notes(&chat, cx).last().cloned(),
            Some((Tone::Plain, "MCP servers (2, 2 enabled): github (http, configured) · linear (http, configured). Run /mcp to manage.".into())),
            "a list with no manager open is said in the chat"
        );

        open_overlay(&host, "am-a1", PaneOverlay::Mcp, cx);
        let manager = manager_of(&host, "am-a1", cx);
        said(&host, &|h, cx| h.agy_listed("am-a1", Ok(agy_snapshot(&["github"])), cx), cx);
        assert_eq!(manager.read_with(cx, |m, _| m.data().map(|d| d.servers.len())), Some(1), "an open manager shows the list too");

        manager.update(cx, |m, cx| m.mutate(sd_protocol::McpMutateRequest::Remove { name: "github".into(), scope: None }, cx));
        assert!(manager.read_with(cx, |m, _| m.is_busy()), "control: the manager is mid-change");
        said(&host, &|h, cx| h.agy_listed("am-a1", Ok(agy_snapshot(&["a", "b", "c"])), cx), cx);
        assert_eq!(
            manager.read_with(cx, |m, _| m.data().map(|d| d.servers.len())),
            Some(1),
            "a list answered mid-change is not taken for the change's answer"
        );
        assert!(notes(&chat, cx).last().is_some_and(|(_, t)| t.starts_with("MCP servers (3,")), "the chat is told all the same");

        said(&host, &|h, cx| h.agy_changed("am-a1", "Removed MCP server \"github\".".into(), Ok(agy_snapshot(&[])), cx), cx);
        assert_eq!(notes(&chat, cx).last().cloned(), Some((Tone::Plain, "Removed MCP server \"github\".".into())));
        assert_eq!(manager.read_with(cx, |m, _| m.data().map(|d| d.servers.len())), Some(0), "the manager shows the change");

        said(&host, &|h, cx| h.agy_changed("am-a1", "never said".into(), Err(refused("No MCP server named \"x\".")), cx), cx);
        assert_eq!(notes(&chat, cx).last().cloned(), Some((Tone::Error, "No MCP server named \"x\".".into())), "a refusal says why");
        said(&host, &|h, cx| h.agy_listed("am-a1", Err(refused("")), cx), cx);
        assert_eq!(notes(&chat, cx).last().cloned(), Some((Tone::Error, "Could not list Antigravity MCP servers.".into())), "a bare refusal says what failed");
        said(&host, &|h, cx| h.agy_listed("am-a1", Err(ClientError::DaemonUnavailable("not running".into())), cx), cx);
        assert_eq!(notes(&chat, cx).last().cloned(), Some((Tone::Error, "daemon unavailable: not running".into())));
    }

    #[test]
    fn an_open_manager_asks_again_when_the_deck_comes_forward_or_its_tab_comes_back() {
        let mut app = TestAppContext::single();
        let (_runtime, state, host, cx) = front_window(&mut app, vec![chat_entry("mr-h1", 4101), chat_entry("mr-h2", 4102)]);
        command(&state, AppCommand::SetWindowVisible(true), cx);
        open(&state, "mr-h1", cx);
        open_overlay(&host, "mr-h1", PaneOverlay::Mcp, cx);
        let answer = |host: &Entity<PaneHost>, cx: &mut VisualTestContext| {
            let pending = pending_requests(host, cx);
            assert_eq!(pending.len(), 1, "control: one request is out");
            let frame_json = serde_json::json!({ "type": "mcp", "request": pending[0], "ok": true, "agent": "Claude", "live": true, "servers": [] });
            take_msg(host, PaneMsg::McpFrame { host_id: "mr-h1".into(), frame: frame_json }, cx);
            assert!(pending_requests(host, cx).is_empty());
        };
        answer(&host, cx);

        bring_forward(cx);
        assert_eq!(pending_requests(&host, cx).len(), 1, "the deck brought forward asks again");
        bring_forward(cx);
        assert_eq!(pending_requests(&host, cx).len(), 1, "not while the last request is still out");
        answer(&host, cx);

        open(&state, "mr-h2", cx);
        assert!(!state.read_with(cx, |s, _| s.shown_hosts().contains(&"mr-h1")), "control: its tab is behind another");
        assert!(pending_requests(&host, cx).is_empty(), "a manager behind another tab asks nothing");
        open(&state, "mr-h1", cx);
        assert_eq!(pending_requests(&host, cx).len(), 1, "back in front, it asks again");
    }

    #[test]
    fn the_manager_knows_when_a_turn_is_running() {
        let mut app = TestAppContext::single();
        let (_runtime, state, host, cx) = front_window(&mut app, vec![chat_entry("mb-h1", 4101)]);
        open(&state, "mb-h1", cx);
        let chat = chat_of(&host, "mb-h1", cx);
        chat.update(cx, |chat, cx| chat.apply_text_frame(r#"{"type":"live","line":{"type":"system","subtype":"init"}}"#, cx));
        frame(cx);
        assert!(chat.read_with(cx, |c, _| c.model().state() == ChatState::Busy), "control: the chat is in a turn");

        open_overlay(&host, "mb-h1", PaneOverlay::Mcp, cx);
        let manager = manager_of(&host, "mb-h1", cx);
        assert!(manager.read_with(cx, |m, _| m.turn_active()), "a manager opened mid-turn knows at once");

        chat.update(cx, |chat, cx| chat.apply_binary(b"{\"type\":\"result\",\"subtype\":\"success\"}\n", cx));
        frame(cx);
        assert!(chat.read_with(cx, |c, _| c.model().state() != ChatState::Busy), "control: the turn ended");
        assert!(manager.read_with(cx, |m, _| !m.turn_active()), "and hears that it ended");
        chat.update(cx, |chat, cx| chat.apply_text_frame(r#"{"type":"live","line":{"type":"system","subtype":"init"}}"#, cx));
        frame(cx);
        assert!(manager.read_with(cx, |m, _| m.turn_active()), "and that the next began");
    }

    #[test]
    fn a_board_polls_while_its_tab_is_shown_in_a_visible_window_and_at_once_when_it_comes_back() {
        let mut app = TestAppContext::single();
        let (_runtime, state, host, cx) = front_window(&mut app, vec![chat_entry("bp-h1", 4101), chat_entry("bp-h2", 4102)]);
        command(&state, AppCommand::SetWindowVisible(true), cx);
        open(&state, "bp-h1", cx);
        open_overlay(&host, "bp-h1", PaneOverlay::Swarm, cx);
        let board = board_of(&host, "bp-h1", cx);
        let counter = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = counter.clone();
        board.update(cx, |b, _| {
            b.set_callbacks(
                Arc::new(|| {}),
                Arc::new(move |_| {
                    counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }),
                Arc::new(|_, _| {}),
            );
        });
        let polls = PollCount(counter);
        let poll_settles = |board: &Entity<SwarmBoardView>, cx: &mut VisualTestContext| {
            board.update(cx, |b, cx| b.apply_poll_error(cx));
        };
        let in_view = |cx: &mut VisualTestContext| board.read_with(cx, |b, cx| b.in_view(cx));

        assert!(in_view(cx), "control: open, in front, in a visible window");
        poll_settles(&board, cx);
        wait(cx, crate::views::swarm_board::POLL + Duration::from_millis(50));
        assert!(polls.get() >= 1, "it polls on its own");

        send_behind(cx);
        poll_settles(&board, cx);
        let before = polls.get();
        wait(cx, crate::views::swarm_board::POLL + Duration::from_millis(50));
        assert!(in_view(cx) && polls.get() > before, "another window in front does not stop it");

        command(&state, AppCommand::SetWindowVisible(false), cx);
        poll_settles(&board, cx);
        let hidden = polls.get();
        assert!(!in_view(cx));
        wait(cx, crate::views::swarm_board::POLL * 3);
        assert_eq!(polls.get(), hidden, "a hidden window polls nothing");
        command(&state, AppCommand::SetWindowVisible(true), cx);
        assert!(polls.get() > hidden, "shown again, it polls at once");

        open(&state, "bp-h2", cx);
        poll_settles(&board, cx);
        assert!(!state.read_with(cx, |s, _| s.shown_hosts().contains(&"bp-h1")), "control: its tab is behind another");
        let behind = polls.get();
        assert!(!in_view(cx));
        wait(cx, crate::views::swarm_board::POLL * 3);
        assert_eq!(polls.get(), behind, "a board behind another tab polls nothing");
        open(&state, "bp-h1", cx);
        assert!(polls.get() > behind, "back in front, it polls at once");
    }

    #[test]
    fn a_ctrl_v_goes_to_the_chat_in_front_when_the_page_is_over_another_tab() {
        let mut app = TestAppContext::single();
        let (_runtime, state, host, cx) = front_window(&mut app, vec![chat_entry("po-h1", 4101), chat_entry("po-h2", 4102)]);
        open(&state, "po-h1", cx);
        open_overlay(&host, "po-h1", PaneOverlay::Swarm, cx);
        open(&state, "po-h2", cx);
        let (first, second) = (chat_of(&host, "po-h1", cx), chat_of(&host, "po-h2", cx));
        cx.update(|_, cx| cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string("spoken".into())));

        ctrl_v_with_nothing_focused(cx);
        assert_eq!(box_text(&second, cx), "spoken", "the chat in front takes it");
        assert_eq!(box_text(&first, cx), "", "not the chat with the board over it");
    }

    #[test]
    fn a_terminal_brought_to_the_front_takes_the_keyboard() {
        let mut app = TestAppContext::single();
        let (_runtime, state, host, cx) = front_window(&mut app, vec![term_entry("t1", 4201), chat_entry("h1", 4101)]);
        open(&state, "h1", cx);
        open(&state, "t1", cx);
        let Some(LivePane::Terminal(term)) = host.read_with(cx, |h, _| h.pane("t1").cloned()) else { panic!("t1 is a terminal") };
        assert!(cx.update(|window, cx| term.read(cx).focus_handle().is_focused(window)));
    }

    #[test]
    fn a_ctrl_v_with_nothing_focused_goes_to_the_front_chat_unless_something_is_over_it() {
        let mut app = TestAppContext::single();
        let (_runtime, state, host, cx) = front_window(&mut app, vec![chat_entry("pa-h1", 4101), term_entry("pa-t1", 4201)]);
        open(&state, "pa-h1", cx);
        let chat = chat_of(&host, "pa-h1", cx);
        cx.update(|_, cx| cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string("spoken".into())));

        state.update(cx, |s, cx| {
            s.overlay = ActiveOverlay::Settings;
            cx.notify();
        });
        ctrl_v_with_nothing_focused(cx);
        assert_eq!(box_text(&chat, cx), "", "not into a chat hidden behind the settings page");
        ctrl_v_with_a_button_focused(cx);
        assert_eq!(box_text(&chat, cx), "", "nor with a button on that page focused");
        state.update(cx, |s, cx| {
            s.overlay = ActiveOverlay::None;
            cx.notify();
        });
        open_overlay(&host, "pa-h1", PaneOverlay::Mcp, cx);
        ctrl_v_with_nothing_focused(cx);
        assert_eq!(box_text(&chat, cx), "", "not behind the MCP panel");
        close_overlay(&host, "pa-h1", cx);
        open_overlay(&host, "pa-h1", PaneOverlay::Swarm, cx);
        ctrl_v_with_a_button_focused(cx);
        assert_eq!(box_text(&chat, cx), "", "not behind the swarm board");
        close_overlay(&host, "pa-h1", cx);
        cx.update(|window, cx| chat.update(cx, |chat, cx| chat.open_find(window, cx)));
        ctrl_v_with_nothing_focused(cx);
        assert_eq!(box_text(&chat, cx), "", "not while the chat's find bar is open");
        cx.update(|window, cx| chat.update(cx, |chat, cx| chat.close_find(window, cx)));

        ctrl_v_with_nothing_focused(cx);
        assert_eq!(box_text(&chat, cx), "spoken");
        assert!(box_focused(&chat, cx), "the box takes the keyboard with the paste");
    }

    #[test]
    fn a_ctrl_v_with_a_button_focused_goes_to_the_front_chat() {
        let mut app = TestAppContext::single();
        let (_runtime, state, host, cx) = front_window(&mut app, vec![chat_entry("pb-h1", 4101)]);
        open(&state, "pb-h1", cx);
        let chat = chat_of(&host, "pb-h1", cx);
        cx.update(|_, cx| cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string("spoken".into())));

        ctrl_v_with_a_button_focused(cx);
        assert_eq!(box_text(&chat, cx), "spoken", "a focused button takes no paste, so the front chat does");
        assert!(box_focused(&chat, cx), "and its box takes the keyboard");
    }

    #[test]
    fn a_ctrl_v_in_another_text_box_stays_in_that_box() {
        let mut app = TestAppContext::single();
        let (_runtime, state, host, cx) = front_window(&mut app, vec![chat_entry("pc-h1", 4101)]);
        open(&state, "pc-h1", cx);
        let chat = chat_of(&host, "pc-h1", cx);
        cx.update(|_, cx| cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string("spoken".into())));
        let other_box = front(cx).read_with(cx, |f, _| f.other_box.clone());
        cx.update(|window, cx| other_box.update(cx, |b, cx| b.focus(window, cx)));
        frame(cx);

        cx.simulate_keystrokes("ctrl-v");
        frame(cx);
        assert_eq!(other_box.read_with(cx, |b, _| b.value().to_string()), "spoken");
        assert_eq!(box_text(&chat, cx), "", "the chat's box is left alone");
        assert!(!box_focused(&chat, cx));
        assert!(cx.update(|window, cx| other_box.read(cx).focus_handle(cx).is_focused(window)), "and the keyboard stays put");
    }

    #[test]
    fn a_ctrl_v_with_a_terminal_in_front_is_pasted_into_it_once() {
        let mut app = TestAppContext::single();
        let (_runtime, state, host, cx) = front_window(&mut app, vec![term_entry("pd-t1", 4201), chat_entry("pd-h1", 4101)]);
        open(&state, "pd-h1", cx);
        let chat = chat_of(&host, "pd-h1", cx);
        open(&state, "pd-t1", cx);
        let (term, typed) = recording_terminal(&host, "pd-t1", cx);
        cx.update(|_, cx| cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string("chat words".into())));

        ctrl_v_with_nothing_focused(cx);
        assert_eq!(*typed.lock().unwrap(), vec![b"spoken".to_vec()], "with nothing focused");
        assert!(term_focused(&term, cx), "the terminal takes the keyboard with the paste");

        ctrl_v_with_a_button_focused(cx);
        assert_eq!(typed.lock().unwrap().len(), 2, "with a button focused");
        assert!(term_focused(&term, cx));

        cx.simulate_keystrokes("ctrl-v");
        frame(cx);
        assert_eq!(typed.lock().unwrap().len(), 3, "a focused terminal pastes once, by itself");
        assert_eq!(box_text(&chat, cx), "", "the chat behind takes nothing");

        state.update(cx, |s, cx| {
            s.overlay = ActiveOverlay::Settings;
            cx.notify();
        });
        ctrl_v_with_nothing_focused(cx);
        assert_eq!(typed.lock().unwrap().len(), 3, "not into a terminal hidden behind the settings page");
        state.update(cx, |s, cx| {
            s.overlay = ActiveOverlay::None;
            cx.notify();
        });

        term.update(cx, |t, cx| t.set_exited(0, cx));
        ctrl_v_with_nothing_focused(cx);
        assert_eq!(typed.lock().unwrap().len(), 3, "an exited terminal takes no paste");
    }

    #[test]
    fn ctrl_wheel_over_a_terminal_steps_its_font_and_neither_scrolls_nor_types() {
        let mut app = TestAppContext::single();
        app.update(gpui_kit::init);
        let cx = app.add_empty_window();
        let zooms = Arc::new(Mutex::new(Vec::<i32>::new()));
        let typed = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
        let callbacks = TerminalCallbacks {
            on_zoom: Some(Arc::new({
                let zooms = zooms.clone();
                move |step| zooms.lock().unwrap().push(step)
            })),
            on_input: Arc::new({
                let typed = typed.clone();
                move |bytes| typed.lock().unwrap().push(bytes)
            }),
            ..TerminalCallbacks::default()
        };
        let term = cx.update(|_, cx| cx.new(|cx| TerminalView::new(callbacks, TerminalLook::default(), cx)));
        let draw = |cx: &mut VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(640.), px(320.)), |_, _| term.clone().into_any_element());
        };
        draw(cx);
        let history: String = (0..200).map(|i| format!("line {i}\r\n")).collect();
        term.update(cx, |t, cx| t.feed_bytes(history.as_bytes(), cx));
        draw(cx);
        let wheel = |cx: &mut VisualTestContext, lines: f32, control: bool| {
            cx.simulate_event(ScrollEvent {
                position: point(px(200.), px(150.)),
                delta: ScrollDelta::Lines(point(0., lines)),
                modifiers: Modifiers { control, ..Default::default() },
                ..Default::default()
            });
        };
        let offset = |cx: &mut VisualTestContext| term.read_with(cx, |t, _| t.emulator().display_offset());

        wheel(cx, 3.0, true);
        wheel(cx, -3.0, true);
        assert_eq!(*zooms.lock().unwrap(), vec![1, -1], "wheel up is a point bigger, down a point smaller");
        assert_eq!(offset(cx), 0, "history did not scroll");
        assert!(typed.lock().unwrap().is_empty(), "the program was sent nothing");

        wheel(cx, 3.0, false);
        assert!(offset(cx) > 0, "a plain wheel still scrolls back through history");
        assert_eq!(zooms.lock().unwrap().len(), 2);
    }

    fn is_active(cx: &mut VisualTestContext) -> bool {
        cx.update(|window, _| window.is_window_active())
    }

    fn send_behind(cx: &mut VisualTestContext) {
        cx.deactivate_window();
        frame(cx);
        assert!(!is_active(cx), "control: another window is in front of the deck");
    }

    fn bring_forward(cx: &mut VisualTestContext) {
        send_behind(cx);
        cx.update(|window, _| window.activate_window());
        frame(cx);
        assert!(is_active(cx), "control: the deck is in front again");
    }

    fn ensure_focused(host: &Entity<PaneHost>, cx: &mut VisualTestContext) -> bool {
        cx.update(|window, cx| host.update(cx, |h, cx| h.ensure_active_pane_focused(window, cx)))
    }

    #[test]
    fn the_deck_brought_forward_gives_the_front_chat_the_caret_unless_something_else_takes_typing() {
        let mut app = TestAppContext::single();
        let (_runtime, state, host, cx) = front_window(&mut app, vec![chat_entry("af-h1", 4101)]);
        open(&state, "af-h1", cx);
        let chat = chat_of(&host, "af-h1", cx);

        cx.update(|window, cx| window.blur(cx));
        bring_forward(cx);
        assert!(box_focused(&chat, cx), "with nothing focused the message box takes the caret");

        let elsewhere = front(cx).read_with(cx, |f, _| f.elsewhere.clone());
        cx.update(|window, cx| window.focus(&elsewhere, cx));
        bring_forward(cx);
        assert!(box_focused(&chat, cx), "a focused button takes no typing, so the box takes the caret");
        assert!(!ensure_focused(&host, cx), "a box that has the caret is left alone");

        cx.update(|window, cx| chat.update(cx, |chat, cx| chat.open_find(window, cx)));
        frame(cx);
        bring_forward(cx);
        assert!(!box_focused(&chat, cx), "the find box keeps the caret");
        assert!(cx.update(|window, cx| chat.read(cx).has_text_input_focused(window, cx)));
        cx.update(|window, cx| window.blur(cx));
        bring_forward(cx);
        assert!(!box_focused(&chat, cx), "an open find bar is where the caret goes");
        assert!(cx.update(|window, cx| chat.read(cx).has_text_input_focused(window, cx)), "it went to the find box");
        cx.update(|window, cx| chat.update(cx, |chat, cx| chat.close_find(window, cx)));

        chat.update(cx, |chat, cx| chat.ask_question("af-r1", "af-t1", cx));
        frame(cx);
        let card_box = chat.read_with(cx, |chat, _| chat.question_box("af-t1")).expect("the question card has a box to type in");
        cx.update(|window, cx| card_box.update(cx, |b, cx| b.focus(window, cx)));
        frame(cx);
        bring_forward(cx);
        assert!(cx.update(|window, cx| card_box.read(cx).focus_handle(cx).is_focused(window)), "a question card's box keeps the caret");
        assert!(!box_focused(&chat, cx));

        let other_box = front(cx).read_with(cx, |f, _| f.other_box.clone());
        cx.update(|window, cx| other_box.update(cx, |b, cx| b.focus(window, cx)));
        frame(cx);
        bring_forward(cx);
        assert!(cx.update(|window, cx| other_box.read(cx).focus_handle(cx).is_focused(window)), "any other text box keeps the caret");
        assert!(!box_focused(&chat, cx));

        state.update(cx, |s, cx| {
            s.overlay = ActiveOverlay::Settings;
            cx.notify();
        });
        cx.update(|window, cx| window.blur(cx));
        bring_forward(cx);
        assert!(!box_focused(&chat, cx), "the settings page over the deck keeps the keyboard");
        state.update(cx, |s, cx| {
            s.overlay = ActiveOverlay::None;
            cx.notify();
        });
        open_overlay(&host, "af-h1", PaneOverlay::Swarm, cx);
        cx.update(|window, cx| window.blur(cx));
        bring_forward(cx);
        assert!(!box_focused(&chat, cx), "a swarm board over the chat keeps the box from taking it");
        assert!(board_focused(&host, "af-h1", cx), "the board takes it, so Esc and Alt+S reach the board");
        assert!(!ensure_focused(&host, cx), "a board that has it is left alone");
        close_overlay(&host, "af-h1", cx);
        cx.update(|window, cx| window.blur(cx));
        bring_forward(cx);
        assert!(box_focused(&chat, cx), "positive control: with nothing over it the box takes the caret");
    }

    #[test]
    fn the_deck_brought_forward_with_a_terminal_in_front_gives_it_the_keyboard_once() {
        let mut app = TestAppContext::single();
        let (_runtime, state, host, cx) = front_window(&mut app, vec![term_entry("at-t1", 4201), chat_entry("at-h1", 4101)]);
        open(&state, "at-h1", cx);
        open(&state, "at-t1", cx);
        let Some(LivePane::Terminal(term)) = host.read_with(cx, |h, _| h.pane("at-t1").cloned()) else { panic!("at-t1 is a terminal") };

        cx.update(|window, cx| window.blur(cx));
        bring_forward(cx);
        assert!(term_focused(&term, cx), "the terminal in front takes the keyboard");
        assert!(!ensure_focused(&host, cx), "and a focused terminal is left as it is");
        assert!(term_focused(&term, cx));
    }

    fn wheel_at(cx: &mut VisualTestContext, at: Point<Pixels>, modifiers: Modifiers) {
        cx.simulate_event(ScrollEvent { position: at, delta: ScrollDelta::Lines(point(0., 1.)), modifiers, ..Default::default() });
    }

    #[test]
    fn the_pointer_and_the_wheel_over_a_deck_behind_never_bring_it_forward() {
        let mut app = TestAppContext::single();
        let (_runtime, state, host, cx) = front_window(&mut app, vec![chat_entry("ah-h1", 4101)]);
        open(&state, "ah-h1", cx);
        let chat = chat_of(&host, "ah-h1", cx);
        let reached = front(cx).read_with(cx, |f, _| f.wheel_reached.clone());
        let none = Modifiers::default();

        cx.update(|window, cx| window.blur(cx));
        send_behind(cx);
        for x in [100., 140., 200., 300.] {
            cx.simulate_mouse_move(point(px(x), px(100.)), None, none);
            cx.executor().advance_clock(Duration::from_millis(400));
            frame(cx);
        }
        assert!(!is_active(cx), "a pointer resting on the deck leaves the window in front where it is");
        wheel_at(cx, point(px(40.), px(10.)), none);
        frame(cx);
        assert!(reached.get(), "control: the wheel reached what is under the pointer while the deck was behind");
        wheel_at(cx, point(px(300.), px(200.)), Modifiers { control: true, ..Default::default() });
        cx.executor().advance_clock(Duration::from_secs(1));
        frame(cx);
        assert!(!is_active(cx), "neither a wheel nor a Ctrl+wheel brings the deck forward");
        assert!(!box_focused(&chat, cx), "and nothing behind took the keyboard");

        bring_forward(cx);
        assert!(box_focused(&chat, cx), "positive control: the deck brought forward the usual way gives the box the caret");
    }

    #[test]
    fn a_click_on_a_board_over_the_chat_leaves_the_message_box_alone() {
        let mut app = TestAppContext::single();
        let (_runtime, state, host, cx) = front_window(&mut app, vec![chat_entry("ab-h1", 4101)]);
        open(&state, "ab-h1", cx);
        let chat = chat_of(&host, "ab-h1", cx);
        open_overlay(&host, "ab-h1", PaneOverlay::Swarm, cx);
        cx.update(|window, cx| window.blur(cx));
        bring_forward(cx);
        assert!(board_focused(&host, "ab-h1", cx), "control: the board has the keyboard");

        let page = cx.debug_bounds("sd-pane-overlay-ab-h1").expect("the board is drawn over the chat");
        cx.simulate_click(page.center(), Modifiers::default());
        frame(cx);
        let board = board_of(&host, "ab-h1", cx);
        assert!(cx.update(|window, cx| board.read(cx).focus_handle().contains_focused(window, cx)), "the board keeps the keyboard");
        assert!(!box_focused(&chat, cx), "a click on the board is not a click on the conversation under it");

        close_overlay(&host, "ab-h1", cx);
        let rows = cx.debug_bounds("chat-rows").expect("the conversation is drawn");
        cx.simulate_click(rows.center(), Modifiers::default());
        frame(cx);
        assert!(box_focused(&chat, cx), "positive control: a click on the conversation itself gives the box the caret");
    }

    #[test]
    fn a_control_pressed_in_a_chat_without_the_keyboard_takes_it_from_the_box_elsewhere() {
        let mut app = TestAppContext::single();
        let (_runtime, state, host, cx) = front_window(&mut app, vec![chat_entry("ac-h1", 4101)]);
        open(&state, "ac-h1", cx);
        let chat = chat_of(&host, "ac-h1", cx);
        chat.update(cx, |chat, cx| chat.ask_question("ac-r1", "ac-t1", cx));
        frame(cx);
        let other_box = front(cx).read_with(cx, |f, _| f.other_box.clone());
        cx.update(|window, cx| other_box.update(cx, |b, cx| b.focus(window, cx)));
        frame(cx);
        let other_focused = |cx: &mut VisualTestContext| cx.update(|window, cx| other_box.read(cx).focus_handle(cx).is_focused(window));
        assert!(other_focused(cx), "control: the box outside the chat has the keyboard");

        let option = cx.debug_bounds("chat-ask-option-ac-t1-0-0").expect("the card shows its options");
        cx.simulate_click(option.center(), Modifiers::default());
        frame(cx);
        assert!(!other_focused(cx), "typing no longer goes to the box elsewhere");
        let pane = chat.read_with(cx, |chat, cx| chat.focus_handle(cx));
        assert!(cx.update(|window, cx| pane.contains_focused(window, cx)), "the chat pressed in has the keyboard");
        assert!(!box_focused(&chat, cx), "and no caret: a press on a control is not \"type here\"");
    }
}
