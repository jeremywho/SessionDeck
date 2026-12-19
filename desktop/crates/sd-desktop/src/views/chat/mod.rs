mod blocks;
mod composer;
mod interactive;
mod transcript;

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use gpui_kit::prelude::*;
use gpui_kit::{
    App, ClipboardItem, Entity, ExternalPaths, FocusHandle, Focusable, FollowMode, Image, ImageFormat, KeyDownEvent, ListAlignment,
    ListScrollEvent, ListState, Subscription, Task, Window, div, px,
};
use sd_chat_core::model::{ChatModel, FrameOutcome, ItemKey, Tone};
use sd_chat_core::wire::{ClientMessage, HostFrame};
use serde_json::Value;

use crate::state::{AppActionSink, AppState};
use crate::theme::DeckPalette;

pub use blocks::RewindArm;
pub use composer::{AttachKind, RouteCaps, SubmitRoute, route_submit, validate_attachment};
pub use transcript::{DEFAULT_COLUMN_WIDTH, MIN_COLUMN_WIDTH, clamp_column_width, column_width, find_matches};

use composer::Composer;
use interactive::AskState;
use transcript::FindState;

/// What a chat pane asks of whoever hosts it.
#[derive(Clone)]
pub struct ChatCallbacks {
    /// One client→host WebSocket text frame.
    pub send_host_json: Arc<dyn Fn(String) + Send + Sync>,
    /// Opens the swarm board overlay, filtered to a channel when one is given.
    pub open_swarm_board: Arc<dyn Fn(Option<String>) + Send + Sync>,
    pub open_mcp_panel: Arc<dyn Fn() + Send + Sync>,
    /// Every `mcp` frame the host sends this pane, for an open MCP panel to read.
    pub mcp_frame: Arc<dyn Fn(Value) + Send + Sync>,
}

impl Default for ChatCallbacks {
    fn default() -> Self {
        Self {
            send_host_json: Arc::new(|_| {}),
            open_swarm_board: Arc::new(|_| {}),
            open_mcp_panel: Arc::new(|| {}),
            mcp_frame: Arc::new(|_| {}),
        }
    }
}

const COPIED_FOR: Duration = Duration::from_millis(1200);
const CLOCK_EVERY: Duration = Duration::from_secs(60);

static COPIED: LazyLock<Mutex<Option<(String, Instant)>>> = LazyLock::new(|| Mutex::new(None));
static DRAFTS: LazyLock<Mutex<HashMap<String, String>>> = LazyLock::new(|| Mutex::new(HashMap::new()));
static CHOSEN_WIDTH: LazyLock<Mutex<Option<f32>>> = LazyLock::new(|| Mutex::new(None));

pub(crate) fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn local_offset_ms(at: i64) -> i64 {
    use chrono::TimeZone;
    chrono::Local.timestamp_millis_opt(at).single().map_or(0, |d| i64::from(d.offset().local_minus_utc()) * 1000)
}

/// Copies text and marks `key` as just copied, so its button says so for a moment.
pub(crate) fn copy_text(key: String, text: String, cx: &mut App) {
    cx.write_to_clipboard(ClipboardItem::new_string(text));
    if let Ok(mut copied) = COPIED.lock() {
        *copied = Some((key, Instant::now()));
    }
    cx.refresh_windows();
    let timer = cx.background_executor().timer(COPIED_FOR + Duration::from_millis(50));
    cx.spawn(async move |cx| {
        timer.await;
        cx.update(|cx| cx.refresh_windows());
    })
    .detach();
}

pub(crate) fn was_copied(key: &str) -> bool {
    COPIED.lock().ok().and_then(|c| c.as_ref().map(|(k, at)| k == key && at.elapsed() < COPIED_FOR)).unwrap_or(false)
}

fn chosen_width() -> Option<f32> {
    CHOSEN_WIDTH.lock().ok().and_then(|w| *w)
}

fn set_chosen_width(width: Option<f32>) {
    if let Ok(mut w) = CHOSEN_WIDTH.lock() {
        *w = width.map(clamp_column_width);
    }
}

fn draft_of(key: &str) -> Option<String> {
    DRAFTS.lock().ok().and_then(|d| d.get(key).cloned())
}

fn keep_draft(key: &str, text: &str) {
    if let Ok(mut d) = DRAFTS.lock() {
        if text.is_empty() {
            d.remove(key);
        } else {
            d.insert(key.to_string(), text.to_string());
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct GripDrag {
    start_x: f32,
    start_width: f32,
    /// `-1.0` for the left grip, `1.0` for the right: the column is centred, so either edge moves both.
    side: f32,
}

pub struct ChatView {
    host_id: String,
    state: Entity<AppState>,
    sink: AppActionSink,
    callbacks: ChatCallbacks,
    model: ChatModel,
    connected: bool,
    title: String,
    focus: FocusHandle,

    list: ListState,
    row_keys: Vec<ItemKey>,
    follow_bottom: bool,
    has_unread_below: bool,
    far_from_bottom: bool,

    expanded: HashSet<String>,
    collapsed: HashSet<String>,
    rewind: Option<RewindArm>,
    previews: HashMap<String, Arc<Image>>,
    next_preview: u64,

    find: FindState,
    grip: Option<GripDrag>,
    asks: AskState,
    composer: Composer,

    _subscriptions: Vec<Subscription>,
    _clock: Task<()>,
    rewind_timer: Option<Task<()>>,
}

impl ChatView {
    pub fn new(state: Entity<AppState>, sink: AppActionSink, window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self::for_host(String::new(), state, sink, ChatCallbacks::default(), window, cx)
    }

    pub fn for_host(
        host_id: String,
        state: Entity<AppState>,
        sink: AppActionSink,
        callbacks: ChatCallbacks,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let model = ChatModel::new().with_clock(Arc::new(now_ms)).with_local_offset(Arc::new(local_offset_ms));
        let list = ListState::new(0, ListAlignment::Bottom, px(600.));
        list.set_follow_mode(FollowMode::Tail);
        let weak = cx.entity().downgrade();
        // gpui calls this while holding the list's state mutably borrowed, so reading the list here panics.
        list.set_scroll_handler(move |_: &ListScrollEvent, _window, cx| {
            let weak = weak.clone();
            cx.defer(move |cx| {
                let _ = weak.update(cx, |this, cx| this.scrolled(cx));
            });
        });

        let (composer, composer_subs) = Composer::new(&host_id, window, cx);
        let (find, find_subs) = FindState::new(window, cx);
        let mut subscriptions = vec![cx.observe(&state, |_, _, cx| cx.notify())];
        subscriptions.extend(composer_subs);
        subscriptions.extend(find_subs);

        let clock = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(CLOCK_EVERY).await;
                if this.update(cx, |_, cx| cx.notify()).is_err() {
                    break;
                }
            }
        });

        Self {
            host_id,
            state,
            sink,
            callbacks,
            model,
            connected: false,
            title: String::new(),
            focus: cx.focus_handle(),
            list,
            row_keys: Vec::new(),
            follow_bottom: true,
            has_unread_below: false,
            far_from_bottom: false,
            expanded: HashSet::new(),
            collapsed: HashSet::new(),
            rewind: None,
            previews: HashMap::new(),
            next_preview: 1,
            find,
            grip: None,
            asks: AskState::default(),
            composer,
            _subscriptions: subscriptions,
            _clock: clock,
            rewind_timer: None,
        }
    }

    pub fn state(&self) -> &Entity<AppState> {
        &self.state
    }

    pub fn sink(&self) -> &AppActionSink {
        &self.sink
    }

    pub fn host_id(&self) -> &str {
        &self.host_id
    }

    pub fn title(&self) -> &str {
        &self.title
    }

    pub fn model(&self) -> &ChatModel {
        &self.model
    }

    pub fn is_connected(&self) -> bool {
        self.connected
    }

    pub fn set_callbacks(&mut self, callbacks: ChatCallbacks) {
        self.callbacks = callbacks;
    }

    pub fn set_connected(&mut self, connected: bool, cx: &mut Context<Self>) {
        if self.connected == connected {
            return;
        }
        self.connected = connected;
        if !connected {
            self.model.disconnected();
            self.composer.resume = None;
        }
        cx.notify();
    }

    /// One text frame from the host's attach socket.
    pub fn apply_text_frame(&mut self, raw: &str, cx: &mut Context<Self>) {
        let Ok(frame) = HostFrame::decode(raw) else { return };
        match self.model.apply_frame(frame) {
            FrameOutcome::Consumed => {}
            FrameOutcome::Snapshot(outcome) => {
                if !outcome.title.is_empty() {
                    self.title = outcome.title;
                }
                if outcome.started_over {
                    self.started_over();
                }
                self.restore_draft(cx);
            }
            FrameOutcome::Passthrough(frame) => self.passthrough(frame, cx),
        }
        self.after_model_change(cx);
    }

    /// One binary frame: scrollback bytes.
    pub fn apply_binary(&mut self, bytes: &[u8], cx: &mut Context<Self>) {
        self.model.ingest_bytes(bytes);
        self.after_model_change(cx);
    }

    pub fn focus_composer(&self, window: &mut Window, cx: &mut App) {
        self.composer.input.update(cx, |input, cx| input.focus(window, cx));
    }

    pub fn open_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.find.open = true;
        self.find.input.update(cx, |input, cx| input.focus(window, cx));
        self.refind(cx);
        cx.notify();
    }

    pub fn close_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.find.open = false;
        self.find.matches.clear();
        self.focus_composer(window, cx);
        cx.notify();
    }

    /// Sends one frame to the host; `false` while the socket is down, so the caller keeps what it would have sent.
    fn send(&self, message: &ClientMessage) -> bool {
        if !self.connected {
            return false;
        }
        (self.callbacks.send_host_json)(message.encode());
        true
    }

    fn send_line(&self, line: String) -> bool {
        self.send(&ClientMessage::input(line))
    }

    fn note(&mut self, tone: Tone, text: impl Into<String>, cx: &mut Context<Self>) {
        self.model.add_note(tone, text);
        self.after_model_change(cx);
    }

    fn started_over(&mut self) {
        self.expanded.clear();
        self.collapsed.clear();
        self.rewind = None;
        self.rewind_timer = None;
        self.asks = AskState::default();
        self.composer.recall = sd_chat_core::recall::Recall::new();
        self.composer.recall_seeded = false;
        self.composer.resume = None;
        self.has_unread_below = false;
        self.follow_bottom = true;
        self.list.set_follow_mode(FollowMode::Tail);
    }

    fn passthrough(&mut self, frame: HostFrame, cx: &mut Context<Self>) {
        match frame {
            HostFrame::Sessions { request, current, sessions } => self.got_sessions(request, current, sessions, cx),
            HostFrame::Resumed { request, ok, error } => self.got_resumed(&request, ok, error, cx),
            HostFrame::Renamed { ok, name, error, .. } => {
                if ok {
                    if !name.is_empty() {
                        self.title = name.clone();
                    }
                    self.model.add_note(Tone::Plain, format!("Renamed to {name}"));
                } else {
                    self.model.add_note(Tone::Error, if error.is_empty() { "Could not rename this session.".to_string() } else { error });
                }
            }
            HostFrame::Commands { request, ok, count, added, removed, changed, error } => {
                if self.composer.skills_request.as_deref() == Some(request.as_str()) {
                    self.composer.skills_request = None;
                }
                if ok {
                    self.model.add_note(Tone::Plain, sd_chat_core::slash::reload_note(count, &added, &removed, &changed));
                } else {
                    self.model.add_note(Tone::Error, if error.is_empty() { "Could not reload skills.".to_string() } else { error });
                }
            }
            HostFrame::Mcp { request, ok, error, payload } => {
                if self.composer.mcp_requests.remove(&request) {
                    if ok {
                        self.model.add_note(Tone::Plain, mcp_reply_note(&payload));
                    } else {
                        self.model.add_note(Tone::Error, if error.is_empty() { "MCP request failed.".to_string() } else { error.clone() });
                    }
                }
                let mut frame = payload;
                if let Some(obj) = frame.as_object_mut() {
                    obj.insert("type".into(), "mcp".into());
                    obj.insert("request".into(), request.into());
                    obj.insert("ok".into(), ok.into());
                    if !error.is_empty() {
                        obj.insert("error".into(), error.into());
                    }
                }
                (self.callbacks.mcp_frame)(frame);
            }
            HostFrame::Title(title) if !title.is_empty() => {
                self.title = title;
            }
            _ => {}
        }
        cx.notify();
    }

    /// Brings the list in line with the model and starts or stops the timers what is shown depends on.
    fn after_model_change(&mut self, cx: &mut Context<Self>) {
        self.sync_rows();
        self.sync_rewind(cx);
        if self.find.open {
            self.refind(cx);
        }
        cx.notify();
    }

    fn sync_rows(&mut self) {
        let keys: Vec<ItemKey> = self.model.items().iter().map(|i| i.key).collect();
        let grew_at_end = keys.len() > self.row_keys.len() && keys.last() != self.row_keys.last();
        if let Some(splice) = transcript::key_splice(&self.row_keys, &keys) {
            self.list.splice(splice.old.clone(), splice.count);
            let after = splice.old.start + splice.count;
            if after < keys.len() {
                self.list.remeasure_items(after..after + 1);
            }
        }
        let dirty = self.model.take_dirty();
        let mut index: HashMap<ItemKey, usize> = HashMap::with_capacity(dirty.changed.len());
        if !dirty.changed.is_empty() {
            for (ix, key) in keys.iter().enumerate() {
                index.insert(*key, ix);
            }
        }
        for key in dirty.changed {
            if let Some(&ix) = index.get(&key) {
                self.list.remeasure_items(ix..ix + 1);
            }
        }
        if grew_at_end && !self.follow_bottom {
            self.has_unread_below = true;
        }
        self.row_keys = keys;
    }

    fn sync_rewind(&mut self, cx: &mut Context<Self>) {
        let armed = self.model.armed_rewind().map(|a| (a.item, a.label.clone()));
        match (armed, &self.rewind) {
            (None, Some(_)) => {
                self.rewind = None;
                self.rewind_timer = None;
            }
            (Some((item, label)), current) if current.as_ref().is_none_or(|r| r.item != item || r.summary != label) => {
                let arm = RewindArm::arm(item, label, now_ms());
                let wait = Duration::from_millis(arm.remaining(now_ms()).max(0) as u64 + 20);
                self.rewind = Some(arm);
                self.rewind_timer = Some(cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(wait).await;
                    let _ = this.update(cx, |this, cx| this.expire_rewind(cx));
                }));
            }
            _ => {}
        }
    }

    fn expire_rewind(&mut self, cx: &mut Context<Self>) {
        if self.rewind.as_ref().is_some_and(|r| r.expired(now_ms())) {
            self.rewind = None;
            self.rewind_timer = None;
            self.model.clear_armed_rewind();
            self.after_model_change(cx);
        }
    }

    fn scrolled(&mut self, cx: &mut Context<Self>) {
        let following = self.list.is_following_tail();
        let far = transcript::distance_from_bottom(&self.list) > transcript::JUMP_AFTER;
        let mut changed = far != self.far_from_bottom;
        self.far_from_bottom = far;
        if following != self.follow_bottom {
            self.follow_bottom = following;
            changed = true;
        }
        if following && self.has_unread_below {
            self.has_unread_below = false;
            changed = true;
        }
        if changed {
            cx.notify();
        }
    }

    fn jump_to_latest(&mut self, cx: &mut Context<Self>) {
        self.list.set_follow_mode(FollowMode::Tail);
        self.list.scroll_to_end();
        self.follow_bottom = true;
        self.has_unread_below = false;
        self.far_from_bottom = false;
        cx.notify();
    }

    fn draft_key(&self) -> String {
        if self.model.stream.session.is_empty() { format!("host:{}", self.host_id) } else { format!("session:{}", self.model.stream.session) }
    }

    fn restore_draft(&mut self, cx: &mut Context<Self>) {
        let key = self.draft_key();
        if self.composer.draft_key == key {
            return;
        }
        let current = self.composer.input.read(cx).value().to_string();
        if !current.is_empty() {
            keep_draft(&key, &current);
        }
        self.composer.draft_key = key.clone();
        if current.is_empty()
            && let Some(text) = draft_of(&key)
        {
            self.composer.pending_text = Some(text);
        }
    }

    fn is_open(&self, key: &str, auto: bool) -> bool {
        self.expanded.contains(key) || (auto && !self.collapsed.contains(key))
    }

    fn toggle_open(&mut self, key: String, auto: bool, row: usize, cx: &mut Context<Self>) {
        if self.is_open(&key, auto) {
            self.expanded.remove(&key);
            self.collapsed.insert(key);
        } else {
            self.collapsed.remove(&key);
            self.expanded.insert(key);
        }
        self.remeasure_row(row);
        cx.notify();
    }

    fn remeasure_row(&self, row: usize) {
        if row < self.row_keys.len() {
            self.list.remeasure_items(row..row + 1);
        }
    }

    fn add_preview(&mut self, png: Vec<u8>) -> String {
        let id = format!("sd-preview:{}", self.next_preview);
        self.next_preview += 1;
        self.previews.insert(id.clone(), Arc::new(Image::from_bytes(ImageFormat::Png, png)));
        id
    }

    fn can_swarm_board(&self) -> bool {
        self.model.catalog.agent == "Antigravity" || self.model.swarm().is_some()
    }

    fn can_mcp(&self) -> bool {
        self.model.catalog.agent == "Antigravity" || self.model.catalog.mcp
    }

    fn on_root_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let k = &event.keystroke;
        let m = &k.modifiers;
        if k.key == "s" && m.alt && !m.control && !m.shift && !m.platform {
            if self.can_swarm_board() {
                (self.callbacks.open_swarm_board)(None);
                cx.stop_propagation();
            }
        } else if k.key == "f" && m.control && !m.alt && !m.shift {
            self.open_find(window, cx);
            cx.stop_propagation();
        } else if k.key == "escape" && self.find.open {
            self.close_find(window, cx);
            cx.stop_propagation();
        }
    }
}

fn mcp_reply_note(payload: &Value) -> String {
    if let Some(servers) = payload.get("servers").and_then(Value::as_array) {
        let names: Vec<String> = servers
            .iter()
            .filter_map(|s| {
                let name = s.get("name").and_then(Value::as_str)?;
                let status = s.get("status").and_then(Value::as_str).unwrap_or("");
                Some(if status.is_empty() { name.to_string() } else { format!("{name} ({status})") })
            })
            .collect();
        return if names.is_empty() { "No MCP servers.".into() } else { format!("MCP servers: {}", names.join(", ")) };
    }
    payload.get("message").and_then(Value::as_str).map_or_else(|| "MCP request done.".to_string(), String::from)
}

impl Focusable for ChatView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for ChatView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = DeckPalette::get(cx);
        self.composer.prepare(window, cx);
        div()
            .id("chat-pane")
            .track_focus(&self.focus)
            .key_context("ChatView")
            .capture_key_down(cx.listener(Self::on_root_key))
            .on_drop(cx.listener(|this, paths: &ExternalPaths, _window, cx| this.attach_paths(paths.paths().to_vec(), cx)))
            .size_full()
            .relative()
            .flex()
            .flex_col()
            .bg(p.chat_bg)
            .text_color(p.chat_fg)
            .child(self.render_transcript(&p, window, cx))
            .child(self.render_composer(&p, window, cx))
            .child(self.render_drop_overlay(&p, cx))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::{ScrollDelta, ScrollEvent, list, point, size};
    use gpui_test::TestAppContext;

    struct ListOnly(Entity<ChatView>);

    impl Render for ListOnly {
        fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let rows = self.0.read(cx).list.clone();
            list(rows, |_, _, _| div().h(px(40.)).w_full().into_any_element()).size_full()
        }
    }

    fn new_chat(cx: &mut gpui_test::VisualTestContext) -> Entity<ChatView> {
        cx.update(|window, cx| {
            let state = cx.new(|_| AppState::default());
            let sink: AppActionSink = Arc::new(|_| {});
            cx.new(|cx| ChatView::new(state, sink, window, cx))
        })
    }

    fn permission(request_id: &str, tool_use_id: &str) -> Value {
        serde_json::json!({ "type": "control_request", "request_id": request_id, "request": { "subtype": "can_use_tool", "tool_name": "Bash", "input": { "command": "ls" }, "tool_use_id": tool_use_id } })
    }

    #[test]
    fn a_click_on_a_card_drawn_before_the_chat_started_over_answers_nothing() {
        let mut app = TestAppContext::single();
        app.update(gpui_kit::init);
        let cx = app.add_empty_window();
        let chat = new_chat(cx);
        let sent = Arc::new(Mutex::new(Vec::<String>::new()));
        chat.update(cx, |chat, _| {
            let sink = sent.clone();
            chat.callbacks.send_host_json = Arc::new(move |line| sink.lock().unwrap().push(line));
            chat.connected = true;
            chat.model.ingest_durable_line(&permission("r1", "t1"));
            chat.model.reset();
        });

        let allow = |r: &sd_chat_core::model::Request| sd_chat_core::wire::Wire::allow(r, None, &[], None);
        chat.update(cx, |chat, cx| chat.answer_request("r1", allow, cx));
        assert!(sent.lock().unwrap().is_empty(), "the request is gone");

        chat.update(cx, |chat, _| chat.model.ingest_durable_line(&permission("r2", "t2")));
        chat.update(cx, |chat, cx| chat.answer_request("r1", allow, cx));
        assert!(sent.lock().unwrap().is_empty(), "the request now in its place is not the one that was drawn");

        chat.update(cx, |chat, cx| chat.answer_request("r2", allow, cx));
        let sent = sent.lock().unwrap();
        assert_eq!(sent.len(), 1);
        assert!(sent[0].contains("r2"), "{}", sent[0]);
    }

    #[test]
    fn a_wheel_scroll_up_leaves_the_tail_without_reading_the_list_mid_scroll() {
        let mut app = TestAppContext::single();
        app.update(gpui_kit::init);
        let cx = app.add_empty_window();
        let chat = new_chat(cx);
        chat.update(cx, |chat, _| chat.list.splice(0..0, 50));
        cx.draw(point(px(0.), px(0.)), size(px(400.), px(300.)), |_, cx| cx.new(|_| ListOnly(chat.clone())).into_any_element());

        cx.simulate_event(ScrollEvent {
            position: point(px(200.), px(150.)),
            delta: ScrollDelta::Pixels(point(px(0.), px(400.))),
            ..Default::default()
        });

        chat.read_with(cx, |chat, _| {
            assert!(!chat.follow_bottom, "scrolling up stops following the latest message");
            assert!(chat.far_from_bottom, "400px above the latest message shows the jump button");
        });
    }
}
