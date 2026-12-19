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
use crate::state::{AppActionSink, AppCommand, AppState, TabItem};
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
    sender: HostSender,
    _pump: Task<()>,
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
    if let Some(text) = crate::clipboard::read_clipboard_text().filter(|t| !t.is_empty()) {
        return PasteContent::Text(text);
    }
    if crate::clipboard::clipboard_has_image_without_text() {
        return PasteContent::NonTextImage;
    }
    PasteContent::Empty
}

pub struct PaneHost {
    state: Entity<AppState>,
    sink: AppActionSink,
    bridge: LiveBridgeHandle,
    panes: HashMap<String, PaneSlot>,
    look: TerminalLook,
    overlay: Option<PaneOverlay>,
    swarm: Entity<SwarmBoardView>,
    mcp: Entity<McpPanelView>,
    msgs: async_channel::Sender<PaneMsg>,
    next_request: u64,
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
        let subscriptions = vec![cx.observe(&state, |this, _, cx| this.reconcile(cx))];
        Self {
            state,
            sink,
            bridge,
            panes: HashMap::new(),
            look,
            overlay: None,
            swarm,
            mcp,
            msgs,
            next_request: 0,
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
        {
            return Some(slot.pane.element());
        }
        if tab.exited || tab.port == 0 || tab.token.is_empty() {
            return None;
        }
        self.drop_pane(&tab.host_id);
        let slot = if tab.is_chat() { self.chat_pane(tab, window, cx) } else { self.terminal_pane(tab, window, cx) };
        let element = slot.pane.element();
        self.panes.insert(tab.host_id.clone(), slot);
        Some(element)
    }

    fn chat_pane(&mut self, tab: &TabItem, window: &mut Window, cx: &mut Context<Self>) -> PaneSlot {
        let host_id = tab.host_id.clone();
        let (events, rx) = async_channel::unbounded::<HostEvent>();
        let sender = self.bridge.attach(&host_id, tab.port, &tab.token, events);
        let callbacks = {
            let (out, swarm, mcp, frames) = (sender.clone(), self.msgs.clone(), self.msgs.clone(), self.msgs.clone());
            let (swarm_host, mcp_host, frame_host) = (host_id.clone(), host_id.clone(), host_id.clone());
            ChatCallbacks {
                send_host_json: Arc::new(move |json| {
                    out.send_raw_json(json);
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
            }
        };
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
        PaneSlot { port: tab.port, token: tab.token.clone(), pane: LivePane::Chat(chat), sender, _pump: pump }
    }

    fn terminal_pane(&mut self, tab: &TabItem, window: &mut Window, cx: &mut Context<Self>) -> PaneSlot {
        let host_id = tab.host_id.clone();
        let (events, rx) = async_channel::unbounded::<HostEvent>();
        let sender = self.bridge.attach(&host_id, tab.port, &tab.token, events);
        let callbacks = {
            let (input, resize) = (sender.clone(), sender.clone());
            let (copy, link, keys, titles) = (self.sink.clone(), self.sink.clone(), self.sink.clone(), self.sink.clone());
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
        PaneSlot { port: tab.port, token: tab.token.clone(), pane: LivePane::Terminal(term), sender, _pump: pump }
    }

    fn drop_pane(&mut self, host_id: &str) {
        if self.panes.remove(host_id).is_some() {
            self.bridge.detach(host_id);
        }
    }

    /// Follows the deck: panes for hosts that left it (or moved) are dropped and detached, overlays on them close,
    /// and terminals take the settings' look.
    fn reconcile(&mut self, cx: &mut Context<Self>) {
        let state = self.state.read(cx);
        let wanted = wanted_hosts(state.deck.all_tabs());
        let look = terminal_look(&state.settings);
        let stale = stale_panes(self.panes.iter().map(|(id, s)| (id.as_str(), s.port, s.token.as_str())), &wanted);
        for id in stale {
            self.drop_pane(&id);
        }
        if self.overlay.as_ref().is_some_and(|o| !wanted.contains_key(o.host_id())) {
            self.overlay = None;
            cx.notify();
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
        let sent = self.panes.get(host_id).is_some_and(|slot| slot.sender.send_raw_json(frame));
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
}
