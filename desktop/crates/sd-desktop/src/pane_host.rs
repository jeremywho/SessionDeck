//! The deck's live panes: one chat or terminal view per host, each fed by its own attach socket, and the swarm
//! board and MCP manager overlays drawn over them.

use std::collections::HashMap;
use std::sync::Arc;

use gpui_kit::prelude::*;
use gpui_kit::{AnyElement, App, Context, Entity, Subscription, Task, WeakEntity, Window, div};
use sd_chat_core::wire::ClientMessage;
use sd_client::{ClientError, HostEvent, HostSender, HostStreamEvent};
use sd_protocol::{McpMutateRequest, Settings};
use sd_terminal::{PasteContent, TerminalCallbacks, TerminalLook, TerminalScheme, TerminalView};
use serde_json::{Map, Value};

use crate::daemon_bridge::{LiveBridgeHandle, Tagged};
use crate::platform::ListNavKey;
use crate::state::{ActiveOverlay, AppActionSink, AppCommand, AppState, TabItem};
use crate::views::chat::{ChatCallbacks, ChatView};
use crate::views::deck::PaneRenderer;
use crate::views::mcp_panel::{McpPanelView, live_status_request};
use crate::views::swarm_board::SwarmBoardView;

/// The agent name a chat host's catalog gives an Antigravity session, whose MCP manager is read from disk.
const AGY_AGENT: &str = "Antigravity";
const AGY_PROVIDER: &str = "Agy";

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

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PaneOverlay {
    Swarm { host_id: String },
    Mcp { host_id: String },
}

impl PaneOverlay {
    pub fn host_id(&self) -> &str {
        match self {
            PaneOverlay::Swarm { host_id } | PaneOverlay::Mcp { host_id } => host_id,
        }
    }
}

/// What panes and overlays ask of the host from callbacks that have no context of their own.
#[derive(Debug)]
enum PaneMsg {
    OpenSwarm { host_id: String, channel: Option<String> },
    OpenMcp { host_id: String },
    CloseOverlay,
    McpFrame { host_id: String, frame: Value },
    PollBoard { etag: Option<String> },
    PollMember { conversation: String, etag: Option<String> },
    McpRefresh,
    McpMutate(McpMutateRequest),
    McpLive(Value),
}

struct PaneSlot {
    port: u16,
    token: String,
    pane: LivePane,
    /// `None` for a chat mounted after its host had ended: nothing was attached.
    sender: Option<HostSender>,
    _pump: Task<()>,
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
    overlay: Option<PaneOverlay>,
    swarm: Entity<SwarmBoardView>,
    mcp: Entity<McpPanelView>,
    msgs: async_channel::Sender<PaneMsg>,
    next_request: u64,
    /// The front tab and focus request last acted on, so a pane is focused once per request, not on every change.
    focus_seen: u64,
    pending_focus: Option<String>,
    _pump: Task<()>,
    _subscriptions: Vec<Subscription>,
}

impl PaneHost {
    pub fn new(state: Entity<AppState>, sink: AppActionSink, bridge: LiveBridgeHandle, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let (msgs, inbox) = async_channel::unbounded::<PaneMsg>();
        let swarm = cx.new(|cx| SwarmBoardView::new(state.clone(), sink.clone(), window, cx));
        let mcp = cx.new(|cx| McpPanelView::new(state.clone(), sink.clone(), window, cx));
        swarm.update(cx, |view, _| {
            let (close, board, member) = (msgs.clone(), msgs.clone(), msgs.clone());
            view.set_callbacks(
                Arc::new(move || {
                    let _ = close.try_send(PaneMsg::CloseOverlay);
                }),
                Arc::new(move |etag| {
                    let _ = board.try_send(PaneMsg::PollBoard { etag });
                }),
                Arc::new(move |conversation, etag| {
                    let _ = member.try_send(PaneMsg::PollMember { conversation, etag });
                }),
            );
        });
        mcp.update(cx, |view, _| {
            let (close, refresh, mutate, live) = (msgs.clone(), msgs.clone(), msgs.clone(), msgs.clone());
            view.set_callbacks(
                Arc::new(move || {
                    let _ = close.try_send(PaneMsg::CloseOverlay);
                }),
                Arc::new(move || {
                    let _ = refresh.try_send(PaneMsg::McpRefresh);
                }),
                Arc::new(move |request| {
                    let _ = mutate.try_send(PaneMsg::McpMutate(request));
                }),
                Arc::new(move |payload| {
                    let _ = live.try_send(PaneMsg::McpLive(payload));
                }),
            );
        });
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
        let subscriptions = vec![cx.observe_in(&state, window, |this, _, window, cx| {
            this.reconcile(cx);
            this.follow_focus(window, cx);
        })];
        Self {
            state,
            sink,
            bridge,
            panes: HashMap::new(),
            look,
            chat_font_seen: Some(chat_font),
            overlay: None,
            swarm,
            mcp,
            msgs,
            next_request: 0,
            focus_seen: 0,
            pending_focus: None,
            _pump: pump,
            _subscriptions: subscriptions,
        }
    }

    /// A [`PaneRenderer`] for the deck that draws each tab's live pane, or `fallback` while there is none.
    pub fn renderer(this: &Entity<Self>, fallback: PaneRenderer) -> PaneRenderer {
        let host = this.downgrade();
        Arc::new(move |tab: &TabItem, window: &mut Window, cx: &mut App| {
            host.update(cx, |host, cx| host.pane_for(tab, window, cx)).ok().flatten().unwrap_or_else(|| fallback(tab, window, cx))
        })
    }

    pub fn overlay(&self) -> Option<&PaneOverlay> {
        self.overlay.as_ref()
    }

    pub fn pane(&self, host_id: &str) -> Option<&LivePane> {
        self.panes.get(host_id).map(|s| &s.pane)
    }

    /// The live pane for a tab, attaching to its host the first time. `None` for a host that cannot be reached.
    fn pane_for(&mut self, tab: &TabItem, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        if let Some(slot) = self.panes.get(&tab.host_id)
            && slot.port == tab.port
            && slot.token == tab.token
            && (tab.exited || !slot.is_unattached())
        {
            return Some(slot.pane.element());
        }
        let ended_chat = tab.exited && tab.is_chat();
        if !ended_chat && (tab.exited || tab.port == 0 || tab.token.is_empty()) {
            return None;
        }
        self.drop_pane(&tab.host_id);
        let slot = if ended_chat {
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
        if state.overlay != ActiveOverlay::None || self.overlay.is_some() {
            return;
        }
        if let Some(host_id) = state.active_host_id().map(str::to_string) {
            self.pending_focus = Some(host_id);
            cx.defer_in(window, |this, window, cx| this.focus_pending(window, cx));
        }
    }

    fn focus_pending(&mut self, window: &mut Window, cx: &mut Context<Self>) {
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
    /// caret. `true` when it moved the keyboard. A page over the deck, a terminal or any text box keeps it.
    pub fn ensure_active_pane_focused(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let state = self.state.read(cx);
        if state.overlay != ActiveOverlay::None || self.overlay.is_some() {
            return false;
        }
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
        let state = self.state.read(cx);
        if state.overlay != ActiveOverlay::None || self.overlay.is_some() {
            return false;
        }
        match state.active_host_id().and_then(|id| self.pane(id)).cloned() {
            Some(LivePane::Chat(chat)) => chat.update(cx, |chat, cx| chat.paste_from_outside(window, cx)),
            Some(LivePane::Terminal(term)) => term.update(cx, |term, cx| term.paste_from_outside(window, cx)),
            None => false,
        }
    }

    fn chat_callbacks(&self, host_id: &str, sender: Option<HostSender>) -> ChatCallbacks {
        let (swarm, mcp, frames) = (self.msgs.clone(), self.msgs.clone(), self.msgs.clone());
        let (titles, exits) = (self.sink.clone(), self.sink.clone());
        let (swarm_host, mcp_host, frame_host, title_host, exit_host) =
            (host_id.to_string(), host_id.to_string(), host_id.to_string(), host_id.to_string(), host_id.to_string());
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
        PaneSlot { port: tab.port, token: tab.token.clone(), pane: LivePane::Chat(chat), sender: None, _pump: Task::ready(()) }
    }

    fn chat_pane(&mut self, tab: &TabItem, window: &mut Window, cx: &mut Context<Self>) -> PaneSlot {
        let host_id = tab.host_id.clone();
        let (events, rx) = async_channel::unbounded::<HostEvent>();
        let sender = self.bridge.attach(&host_id, tab.port, &tab.token, events);
        let callbacks = self.chat_callbacks(&host_id, Some(sender.clone()));
        let (state, sink) = (self.state.clone(), self.sink.clone());
        let chat = cx.new(|cx| ChatView::for_host(host_id, state, sink, callbacks, window, cx));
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
        PaneSlot { port: tab.port, token: tab.token.clone(), pane: LivePane::Chat(chat), sender: Some(sender), _pump: pump }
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
        PaneSlot { port: tab.port, token: tab.token.clone(), pane: LivePane::Terminal(term), sender: Some(sender), _pump: pump }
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
        if self.overlay.as_ref().is_some_and(|o| !wanted.contains_key(o.host_id())) {
            self.overlay = None;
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
            PaneMsg::OpenSwarm { host_id, channel } => {
                self.overlay = Some(PaneOverlay::Swarm { host_id: host_id.clone() });
                self.swarm.update(cx, |view, cx| view.set_host(host_id, channel, cx));
                cx.notify();
            }
            PaneMsg::OpenMcp { host_id } => {
                self.overlay = Some(PaneOverlay::Mcp { host_id: host_id.clone() });
                self.mcp.update(cx, |view, cx| view.set_host(host_id.clone(), cx));
                self.mcp_refresh(host_id, cx);
                cx.notify();
            }
            PaneMsg::CloseOverlay => {
                if let Some(overlay) = self.overlay.take() {
                    if let Some(LivePane::Chat(chat)) = self.pane(overlay.host_id()).cloned() {
                        chat.update(cx, |chat, cx| chat.focus_composer(window, cx));
                    }
                    cx.notify();
                }
            }
            PaneMsg::McpFrame { host_id, frame } => {
                if self.mcp_host().is_some_and(|h| h == host_id) {
                    self.mcp.update(cx, |view, cx| view.apply_live_mcp_json(frame, cx));
                }
            }
            PaneMsg::PollBoard { etag } => {
                let Some(host_id) = self.swarm_host() else { return };
                let reply = self.bridge.swarm_board(host_id, etag);
                cx.spawn(async move |this: WeakEntity<Self>, cx| {
                    let Tagged { host_id, result } = reply.await;
                    let _ = this.update(cx, |this, cx| {
                        if this.swarm_host().as_deref() != Some(host_id.as_str()) {
                            return;
                        }
                        this.swarm.update(cx, |view, cx| match result {
                            Ok(snapshot) => view.apply_board(snapshot, cx),
                            Err(_) => view.apply_poll_error(cx),
                        });
                    });
                })
                .detach();
            }
            PaneMsg::PollMember { conversation, etag } => {
                let Some(host_id) = self.swarm_host() else { return };
                let reply = self.bridge.swarm_member(host_id, conversation.clone(), etag);
                cx.spawn(async move |this: WeakEntity<Self>, cx| {
                    let Tagged { host_id, result } = reply.await;
                    let _ = this.update(cx, |this, cx| {
                        if this.swarm_host().as_deref() != Some(host_id.as_str()) {
                            return;
                        }
                        this.swarm.update(cx, |view, cx| match result {
                            Ok(transcript) => view.apply_member(conversation, transcript, cx),
                            Err(e) if e.status() == Some(404) => view.apply_member_missing(conversation, cx),
                            Err(_) => view.apply_poll_error(cx),
                        });
                    });
                })
                .detach();
            }
            PaneMsg::McpRefresh => {
                if let Some(host_id) = self.mcp_host() {
                    self.mcp_refresh(host_id, cx);
                }
            }
            PaneMsg::McpMutate(request) => {
                let Some(host_id) = self.mcp_host() else { return };
                let reply = self.bridge.mcp_mutate(host_id, request, true);
                self.await_mcp(reply, cx);
            }
            PaneMsg::McpLive(payload) => {
                if let Some(host_id) = self.mcp_host() {
                    self.send_mcp_live(&host_id, payload, cx);
                }
            }
        }
    }

    fn swarm_host(&self) -> Option<String> {
        match &self.overlay {
            Some(PaneOverlay::Swarm { host_id }) => Some(host_id.clone()),
            _ => None,
        }
    }

    fn mcp_host(&self) -> Option<String> {
        match &self.overlay {
            Some(PaneOverlay::Mcp { host_id }) => Some(host_id.clone()),
            _ => None,
        }
    }

    /// Antigravity's MCP servers are read from disk through the daemon; Claude's and Codex's are asked live.
    fn is_agy(&self, host_id: &str, cx: &App) -> bool {
        if let Some(LivePane::Chat(chat)) = self.pane(host_id) {
            let agent = &chat.read(cx).model().catalog.agent;
            if !agent.is_empty() {
                return agent == AGY_AGENT;
            }
        }
        self.state.read(cx).session(host_id).is_some_and(|s| s.provider.eq_ignore_ascii_case(AGY_PROVIDER))
    }

    fn mcp_refresh(&mut self, host_id: String, cx: &mut Context<Self>) {
        if self.is_agy(&host_id, cx) {
            let reply = self.bridge.mcp_snapshot(host_id, true);
            self.await_mcp(reply, cx);
        } else {
            self.send_mcp_live(&host_id, live_status_request(), cx);
        }
    }

    fn await_mcp(&self, reply: impl std::future::Future<Output = Tagged<sd_protocol::McpSnapshot>> + 'static, cx: &mut Context<Self>) {
        cx.spawn(async move |this: WeakEntity<Self>, cx| {
            let Tagged { host_id, result } = reply.await;
            let _ = this.update(cx, |this, cx| {
                if this.mcp_host().as_deref() != Some(host_id.as_str()) {
                    return;
                }
                this.mcp.update(cx, |view, cx| match result {
                    Ok(snapshot) => view.apply_agy_snapshot(snapshot, cx),
                    Err(e) => view.apply_error(mcp_error(&e), cx),
                });
            });
        })
        .detach();
    }

    /// Sent on the pane's own socket: the host answers only the viewer that asked.
    fn send_mcp_live(&mut self, host_id: &str, payload: Value, cx: &mut Context<Self>) {
        self.next_request += 1;
        let frame = mcp_command(format!("sd-mcp-{}", self.next_request), payload);
        let sent = self.panes.get(host_id).is_some_and(|slot| slot.sender.as_ref().is_some_and(|sender| sender.send_raw_json(frame)));
        if !sent {
            self.mcp.update(cx, |view, cx| view.apply_error("This session is not connected.".into(), cx));
        }
    }
}

fn mcp_error(e: &ClientError) -> String {
    match e {
        ClientError::Http { message, .. } if !message.is_empty() => message.clone(),
        other => other.to_string(),
    }
}

impl Render for PaneHost {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let overlay = match &self.overlay {
            Some(PaneOverlay::Swarm { .. }) => Some(self.swarm.clone().into_any_element()),
            Some(PaneOverlay::Mcp { .. }) => Some(self.mcp.clone().into_any_element()),
            None => None,
        };
        div().size_full().children(overlay)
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

    #[test]
    fn overlay_knows_its_host() {
        assert_eq!(PaneOverlay::Swarm { host_id: "h1".into() }.host_id(), "h1");
        assert_eq!(PaneOverlay::Mcp { host_id: "h2".into() }.host_id(), "h2");
    }

    use std::cell::Cell;
    use std::rc::Rc;
    use std::sync::Mutex;
    use std::time::Duration;

    use gpui_kit::component::input::{Input, InputState};
    use gpui_kit::{FocusHandle, Focusable as _, Modifiers, MouseButton, Pixels, Point, ScrollDelta, ScrollEvent, point, px, size};

    use crate::app::{HOVER_ACTIVATE_DELAY, PointerFocus};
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
        pointer: Entity<PointerFocus>,
        activations: Rc<Cell<usize>>,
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
                .child(PointerFocus::layer(&self.pointer))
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
            // Stands in for the platform: the test window comes forward the way Windows brings the deck forward.
            let activations = Rc::new(Cell::new(0));
            let counted = activations.clone();
            let activate: crate::app::PointerActivator = Rc::new(move |window, _| {
                counted.set(counted.get() + 1);
                window.activate_window();
                true
            });
            let panes = host.downgrade();
            let pointer = cx.new(|cx| PointerFocus::new(panes, activate, window, cx));
            let (elsewhere, wheel_reached) = (cx.focus_handle(), Rc::new(Cell::new(false)));
            Front { state, host, elsewhere, other_box, pointer, activations, wheel_reached, _redraw, _pastes }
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

    fn set_pane_overlay(host: &Entity<PaneHost>, overlay: Option<PaneOverlay>, cx: &mut VisualTestContext) {
        host.update(cx, |h, cx| {
            h.overlay = overlay;
            cx.notify();
        });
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
    fn a_snapshot_or_a_request_made_under_a_pane_overlay_never_moves_the_keyboard_later() {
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
        set_pane_overlay(&host, Some(PaneOverlay::Swarm { host_id: "h1".into() }), cx);
        cx.update(|window, cx| window.blur(cx));
        open(&state, "h2", cx);
        assert!(!box_focused(&second, cx), "a swarm board over the deck keeps the keyboard");
        set_pane_overlay(&host, None, cx);
        snapshot(&state, sessions, cx);
        assert!(!box_focused(&second, cx), "and the request it swallowed does not come back with the next snapshot");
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
        set_pane_overlay(&host, Some(PaneOverlay::Mcp { host_id: "pa-h1".into() }), cx);
        ctrl_v_with_nothing_focused(cx);
        assert_eq!(box_text(&chat, cx), "", "not behind the MCP panel");
        set_pane_overlay(&host, Some(PaneOverlay::Swarm { host_id: "pa-h1".into() }), cx);
        ctrl_v_with_a_button_focused(cx);
        assert_eq!(box_text(&chat, cx), "", "not behind the swarm board");
        set_pane_overlay(&host, None, cx);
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

    fn focused_is(handle: &FocusHandle, cx: &mut VisualTestContext) -> bool {
        cx.update(|window, _| handle.is_focused(window))
    }

    fn activations(cx: &mut VisualTestContext) -> usize {
        front(cx).read_with(cx, |f, _| f.activations.get())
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
        set_pane_overlay(&host, Some(PaneOverlay::Swarm { host_id: "af-h1".into() }), cx);
        bring_forward(cx);
        assert!(!box_focused(&chat, cx), "so does a swarm board");
        set_pane_overlay(&host, None, cx);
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
    fn a_wheel_over_the_deck_in_front_with_nothing_focused_gives_the_chat_the_caret_and_still_scrolls() {
        let mut app = TestAppContext::single();
        let (_runtime, state, host, cx) = front_window(&mut app, vec![chat_entry("aw-h1", 4101)]);
        open(&state, "aw-h1", cx);
        let chat = chat_of(&host, "aw-h1", cx);
        let reached = front(cx).read_with(cx, |f, _| f.wheel_reached.clone());
        let over_elsewhere = point(px(40.), px(10.));
        bring_forward(cx);
        let brought = activations(cx);

        let elsewhere = front(cx).read_with(cx, |f, _| f.elsewhere.clone());
        cx.update(|window, cx| window.focus(&elsewhere, cx));
        frame(cx);
        wheel_at(cx, over_elsewhere, Modifiers::default());
        assert!(reached.get(), "control: the wheel reaches what is under the pointer");
        assert!(focused_is(&elsewhere, cx), "a wheel leaves the keyboard where something has it");

        reached.set(false);
        cx.update(|window, cx| window.blur(cx));
        frame(cx);
        wheel_at(cx, over_elsewhere, Modifiers::default());
        frame(cx);
        assert!(box_focused(&chat, cx), "a wheel with nothing focused gives the box the caret");
        assert!(reached.get(), "and the wheel still reaches what is under the pointer");

        cx.update(|window, cx| window.blur(cx));
        frame(cx);
        wheel_at(cx, point(px(300.), px(200.)), Modifiers { control: true, ..Default::default() });
        frame(cx);
        assert!(box_focused(&chat, cx), "a Ctrl+wheel the chat zooms on is seen first");
        assert_eq!(activations(cx), brought, "nothing was brought forward: the deck was in front");
    }

    #[test]
    fn a_pointer_resting_on_the_deck_behind_brings_it_forward_after_the_dwell_and_a_wheel_at_once() {
        let mut app = TestAppContext::single();
        let (_runtime, state, host, cx) = front_window(&mut app, vec![chat_entry("ah-h1", 4101)]);
        open(&state, "ah-h1", cx);
        let chat = chat_of(&host, "ah-h1", cx);
        let none = Modifiers::default();
        let settle = |cx: &mut VisualTestContext, ms: u64| {
            cx.executor().advance_clock(Duration::from_millis(ms));
            frame(cx);
        };

        cx.update(|window, cx| window.blur(cx));
        send_behind(cx);
        cx.simulate_mouse_move(point(px(100.), px(100.)), None, none);
        settle(cx, 100);
        assert_eq!(activations(cx), 0, "a pointer passing over is not a pointer resting on the deck");
        cx.simulate_mouse_move(point(px(140.), px(100.)), None, none);
        settle(cx, HOVER_ACTIVATE_DELAY.as_millis() as u64 - 100);
        assert_eq!(activations(cx), 1, "the dwell runs from the first move, not the last");
        assert!(is_active(cx) && box_focused(&chat, cx), "the deck is in front with the caret in the box");

        send_behind(cx);
        cx.simulate_mouse_move(point(px(140.), px(100.)), None, none);
        settle(cx, 400);
        assert_eq!(activations(cx), 1, "a move repeated where the pointer sat as the deck went behind is no move");
        cx.simulate_mouse_move(point(px(150.), px(100.)), Some(MouseButton::Left), none);
        settle(cx, 400);
        cx.simulate_mouse_move(point(px(160.), px(100.)), None, Modifiers { alt: true, ..Default::default() });
        settle(cx, 400);
        cx.simulate_mouse_move(point(px(170.), px(100.)), None, Modifiers { platform: true, ..Default::default() });
        settle(cx, 400);
        assert_eq!(activations(cx), 1, "not while a button is held, nor with Alt or the Windows key down");

        cx.simulate_mouse_move(point(px(180.), px(100.)), None, none);
        cx.simulate_mouse_move(point(px(190.), px(100.)), Some(MouseButton::Left), none);
        settle(cx, 400);
        assert_eq!(activations(cx), 1, "a press during the dwell calls it off");

        cx.simulate_mouse_move(point(px(200.), px(100.)), None, none);
        settle(cx, 400);
        assert_eq!(activations(cx), 2, "positive control: a plain move that rests brings it forward");

        send_behind(cx);
        wheel_at(cx, point(px(200.), px(100.)), Modifiers { alt: true, ..Default::default() });
        frame(cx);
        assert_eq!(activations(cx), 2, "not an Alt+wheel");
        wheel_at(cx, point(px(200.), px(100.)), none);
        frame(cx);
        assert_eq!(activations(cx), 3, "a wheel brings the deck forward with no dwell");
        assert!(is_active(cx) && box_focused(&chat, cx));
    }
}
