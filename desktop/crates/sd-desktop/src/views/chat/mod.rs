mod blocks;
mod composer;
mod drafts;
mod interactive;
mod transcript;
mod zoom;

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use gpui_kit::prelude::*;
use gpui_kit::{
    App, ClickEvent, ClipboardItem, Entity, ExternalPaths, FocusHandle, Focusable, FollowMode, Image, ImageFormat, KeyDownEvent, ListAlignment,
    ListScrollEvent, ListState, MouseButton, MouseDownEvent, MouseMoveEvent, Subscription, Task, Window, div, px,
};
use sd_chat_core::model::{ChatModel, ChatState, FrameOutcome, ItemKey, Tone};
use sd_chat_core::slash::McpAsk;
use sd_chat_core::wire::{ClientMessage, HostFrame};
use serde_json::Value;

use crate::clipboard::ClipboardPaste;
use crate::state::{AppActionSink, AppCommand, AppState};
use crate::theme::DeckPalette;
use crate::views::mcp_panel::{PanelData, mutation_note, summary_note};

pub use blocks::RewindArm;
pub use composer::{AttachKind, RouteCaps, SubmitRoute, route_submit, validate_attachment};
pub use transcript::{DEFAULT_COLUMN_WIDTH, MIN_COLUMN_WIDTH, clamp_column_width, column_width, find_matches};
pub use zoom::chat_wheel_zoom;

/// A press on a control is the control's, as `chat.js` leaves `a, button, summary, …` alone: the pane neither takes the
/// keyboard for it nor turns its click into "type here", so the caret stays where it was.
pub(super) trait OwnsPress: InteractiveElement + Sized {
    fn owns_press(self) -> Self {
        self.on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
    }
}

impl<E: InteractiveElement> OwnsPress for E {}

/// Writes any chat draft still waiting on its quiet timer; called as the deck closes or hides.
pub fn flush_drafts() {
    drafts::flush();
}

use blocks::MarkdownEntry;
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
    /// An Antigravity `/mcp list|enable|disable|remove|add`: its config is on disk, read and changed through the
    /// daemon, so the host answers with a note in the chat (`post_note`).
    pub run_agy_mcp: Arc<dyn Fn(McpAsk) + Send + Sync>,
    /// Every `mcp` frame the host sends this pane, for an open MCP panel to read.
    pub mcp_frame: Arc<dyn Fn(Value) + Send + Sync>,
    /// Each name the host gives the conversation (snapshot, `title`, a rename), for the tab and the row.
    pub on_title: Arc<dyn Fn(String) + Send + Sync>,
    /// The host's CLI has ended, with its exit code when the host knows it.
    pub on_exit: Arc<dyn Fn(Option<i64>) + Send + Sync>,
}

impl Default for ChatCallbacks {
    fn default() -> Self {
        Self {
            send_host_json: Arc::new(|_| {}),
            open_swarm_board: Arc::new(|_| {}),
            open_mcp_panel: Arc::new(|| {}),
            run_agy_mcp: Arc::new(|_| {}),
            mcp_frame: Arc::new(|_| {}),
            on_title: Arc::new(|_| {}),
            on_exit: Arc::new(|_| {}),
        }
    }
}

const COPIED_FOR: Duration = Duration::from_millis(1200);
const CLOCK_EVERY: Duration = Duration::from_secs(60);

static COPIED: LazyLock<Mutex<Option<(String, Instant)>>> = LazyLock::new(|| Mutex::new(None));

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

/// The paste as the composer takes it. In tests the clipboard is gpui's, so no test touches the machine's own.
fn read_paste(cx: &App) -> ClipboardPaste {
    #[cfg(all(windows, not(test)))]
    {
        let _ = cx;
        crate::clipboard::read_clipboard_paste()
    }
    #[cfg(any(not(windows), test))]
    {
        crate::clipboard::paste_from_item(cx.read_from_clipboard().as_ref())
    }
}

fn draft_of(key: &str) -> Option<String> {
    drafts::get(key)
}

fn keep_draft(key: &str, text: &str) {
    drafts::keep(key, text);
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
    hibernated: bool,
    title: String,
    focus: FocusHandle,
    zoom: f32,
    chosen_width: Option<f32>,
    pane_width: Rc<Cell<f32>>,

    list: ListState,
    row_keys: Vec<ItemKey>,
    /// The last item and its revision as last synced: new words in it count as news below, like a new item.
    tail_mark: Option<(ItemKey, u64)>,
    head_sig: String,
    head_shown: bool,
    tail_sig: String,
    tail_shown: bool,
    follow_bottom: bool,
    has_unread_below: bool,
    far_from_bottom: bool,

    expanded: HashSet<String>,
    collapsed: HashSet<String>,
    markdown: HashMap<ItemKey, Vec<MarkdownEntry>>,
    rewind: Option<RewindArm>,
    previews: HashMap<String, Arc<Image>>,
    next_preview: u64,

    find: FindState,
    grip: Option<GripDrag>,
    link_slop: crate::views::ClickSlop,
    asks: AskState,
    composer: Composer,
    /// Pending optimistic message sent while waking a hibernated session: rolled back if the wake fails.
    pending_wake: Option<(ItemKey, String, u64)>,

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
        let list = ListState::new(transcript::HEAD_ROWS + 1, ListAlignment::Bottom, px(600.));
        list.set_follow_mode(FollowMode::Tail);
        let weak = cx.entity().downgrade();
        // gpui calls this while holding the list's state mutably borrowed, so reading the list here panics.
        list.set_scroll_handler(move |_: &ListScrollEvent, _window, cx| {
            let weak = weak.clone();
            cx.defer(move |cx| {
                let _ = weak.update(cx, |this, cx| this.scrolled(cx));
            });
        });
        let ready_weak = cx.entity().downgrade();
        list.set_item_measurement_readiness(move |list_ix, cx| {
            ready_weak.read_with(cx, |this, cx| this.is_list_row_ready(list_ix, cx)).unwrap_or(true)
        });

        let (composer, composer_subs) = Composer::new(&host_id, window, cx);
        let (find, find_subs) = FindState::new(window, cx);
        let (zoom, chosen_width) = {
            let s = state.read(cx);
            (s.chat_zoom, s.chat_column_width)
        };
        let mut subscriptions = vec![cx.observe_in(&state, window, |this, state, window, cx| {
            this.check_wake_failure(state, window, cx);
            cx.notify();
        })];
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
            hibernated: false,
            title: String::new(),
            focus: cx.focus_handle(),
            zoom,
            chosen_width,
            pane_width: Rc::new(Cell::new(0.0)),
            list,
            row_keys: Vec::new(),
            tail_mark: None,
            head_sig: String::new(),
            head_shown: false,
            tail_sig: String::new(),
            tail_shown: false,
            follow_bottom: true,
            has_unread_below: false,
            far_from_bottom: false,
            expanded: HashSet::new(),
            collapsed: HashSet::new(),
            markdown: HashMap::new(),
            rewind: None,
            previews: HashMap::new(),
            next_preview: 1,
            find,
            grip: None,
            link_slop: crate::views::ClickSlop::default(),
            asks: AskState::default(),
            composer,
            pending_wake: None,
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

    #[cfg(test)]
    pub(crate) fn composer_text(&self, cx: &App) -> String {
        self.composer.input.read(cx).value().to_string()
    }

    #[cfg(test)]
    pub(crate) fn ask_question(&mut self, request_id: &str, tool_use_id: &str, cx: &mut Context<Self>) {
        self.model.ingest_durable_line(&serde_json::json!({
            "type": "control_request",
            "request_id": request_id,
            "request": {
                "subtype": "can_use_tool",
                "tool_name": "AskUserQuestion",
                "tool_use_id": tool_use_id,
                "input": { "questions": [{ "question": "Which one?", "options": [{ "label": "This one" }] }] }
            }
        }));
        self.after_model_change(cx);
    }

    #[cfg(test)]
    pub(crate) fn question_box(&self, tool_use_id: &str) -> Option<Entity<gpui_kit::component::input::InputState>> {
        self.asks.others.get(&(tool_use_id.to_string(), 0)).cloned()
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
            self.composer.goal_busy = None;
        }
        cx.notify();
    }

    /// One text frame from the host's attach socket.
    pub fn apply_text_frame(&mut self, raw: &str, cx: &mut Context<Self>) {
        let Ok(frame) = HostFrame::decode(raw) else { return };
        if Self::goal_answered_by(&frame) {
            self.composer.goal_busy = None;
        }
        // The model takes the exit frame in, so it is read on the way past.
        let exit = if let HostFrame::Exit(code) = &frame { Some(*code) } else { None };
        match self.model.apply_frame(frame) {
            FrameOutcome::Consumed => {}
            FrameOutcome::Snapshot(outcome) => {
                if !outcome.title.is_empty() {
                    self.set_title(outcome.title);
                }
                if outcome.started_over {
                    self.started_over();
                }
                self.restore_draft(cx);
            }
            FrameOutcome::Passthrough(frame) => self.passthrough(frame, cx),
        }
        if let Some(code) = exit {
            (self.callbacks.on_exit)(code);
        }
        self.after_model_change(cx);
    }

    /// A chat whose host had ended before this pane was made: there is nothing to attach to, so the pane says the
    /// session ended and gives back what was typed in its box.
    pub fn show_ended(&mut self, session_id: &str, title: &str, cx: &mut Context<Self>) {
        if self.model.stream.session.is_empty() {
            self.model.stream.session = session_id.to_string();
        }
        if self.title.is_empty() {
            self.title = title.to_string();
        }
        self.hibernated = false;
        self.model.exited(None);
        self.restore_draft(cx);
        self.after_model_change(cx);
    }

    /// A hibernated chat: never opens a host socket; keeps the composer enabled so sending a message
    /// (or clicking Wake) wakes the session on demand.
    pub fn show_hibernated(&mut self, session_id: &str, title: &str, cx: &mut Context<Self>) {
        if self.model.stream.session.is_empty() {
            self.model.stream.session = session_id.to_string();
        }
        if self.title.is_empty() {
            self.title = title.to_string();
        }
        self.hibernated = true;
        self.connected = false;
        self.restore_draft(cx);
        self.after_model_change(cx);
    }

    /// Feeds cached/disk JSONL chat lines into a hibernated pane so the conversation stays readable at 0 MB.
    pub fn apply_hibernated_transcript(&mut self, lines: &[String], cx: &mut Context<Self>) {
        if !self.hibernated || lines.is_empty() {
            return;
        }
        let mut bytes = Vec::new();
        for line in lines {
            bytes.extend_from_slice(line.as_bytes());
            bytes.push(b'\n');
        }
        self.model.ingest_bytes(&bytes);
        self.model.settle_hibernated();
        self.after_model_change(cx);
    }

    pub fn is_hibernated(&self) -> bool {
        self.hibernated
    }

    fn check_wake_failure(&mut self, state: Entity<AppState>, window: &mut Window, cx: &mut Context<Self>) {
        if !self.hibernated {
            self.pending_wake = None;
            return;
        }
        let Some((key, text, seen)) = self.pending_wake.clone() else {
            return;
        };
        if state.read(cx).wake_failure_seq(&self.host_id) > seen {
            self.pending_wake = None;
            self.model.cancel_pending_user(key);
            self.set_box(&text, window, cx);
            self.after_model_change(cx);
        }
    }

    fn set_title(&mut self, title: String) {
        if title != self.title {
            (self.callbacks.on_title)(title.clone());
        }
        self.title = title;
    }

    /// One binary frame: scrollback bytes.
    pub fn apply_binary(&mut self, bytes: &[u8], cx: &mut Context<Self>) {
        self.model.ingest_bytes(bytes);
        self.after_model_change(cx);
    }

    pub fn focus_composer(&self, window: &mut Window, cx: &mut App) {
        self.composer.input.update(cx, |input, cx| input.focus(window, cx));
    }

    pub fn take_focus(&self, window: &mut Window, cx: &mut App) {
        if self.find.open {
            self.find.input.update(cx, |input, cx| input.focus(window, cx));
        } else if self.can_type() {
            self.focus_composer(window, cx);
        } else {
            window.focus(&self.focus, cx);
        }
    }

    /// A press anywhere in a pane that does not hold the keyboard takes it, as a press on one of the page's buttons
    /// does, before a control that owns the press can stop it; a press in the pane that has it leaves it where it is.
    fn pressed_pane(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.focus.contains_focused(window, cx) {
            window.focus(&self.focus, cx);
        }
    }

    pub fn can_type(&self) -> bool {
        self.model.state() != ChatState::Ended
    }

    pub fn composer_focused(&self, window: &Window, cx: &App) -> bool {
        self.composer.input.read(cx).focus_handle(cx).is_focused(window)
    }

    /// The caret is already in one of this pane's text boxes: the message box, the find box, or an open question card.
    pub fn has_text_input_focused(&self, window: &Window, cx: &App) -> bool {
        self.composer_focused(window, cx)
            || (self.find.open && self.find.input.read(cx).focus_handle(cx).is_focused(window))
            || self.question_box_focused(window, cx)
    }

    pub fn paste_from_outside(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        crate::panic_log::trace_paste(&format!("chat paste_from_outside can_type={} find_open={}", self.can_type(), self.find.open));
        if self.find.open || !self.can_type() {
            return false;
        }
        self.focus_composer(window, cx);
        self.paste_into_composer(window, cx);
        true
    }

    fn paste_into_composer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match read_paste(cx) {
            ClipboardPaste::Text(text) => self.composer.input.update(cx, |input, cx| input.replace(text, window, cx)),
            ClipboardPaste::Files(paths) => self.attach_paths(paths, cx),
            ClipboardPaste::ImagePng(png) => self.prepare_image_bytes(String::new(), png, cx),
            ClipboardPaste::Empty => {}
        }
    }

    /// The column as drawn at this pane's zoom; the width a grip saves stays unzoomed.
    fn column(&self) -> f32 {
        column_width(self.chosen_width, f32::INFINITY) * self.zoom
    }

    fn ctrl_wheel(&self) -> zoom::OnCtrlWheel {
        let (state, sink) = (self.state.clone(), self.sink.clone());
        Rc::new(move |delta_y, _, cx| {
            if let Some(next) = chat_wheel_zoom(state.read(cx).chat_zoom, delta_y) {
                sink(AppCommand::SetChatZoom(next));
            }
        })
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

    /// A note from whoever hosts the pane, such as the answer to an Antigravity `/mcp` subcommand.
    pub fn post_note(&mut self, tone: Tone, text: impl Into<String>, cx: &mut Context<Self>) {
        self.note(tone, text, cx);
    }

    fn started_over(&mut self) {
        self.expanded.clear();
        self.collapsed.clear();
        self.markdown.clear();
        self.rewind = None;
        self.rewind_timer = None;
        self.asks = AskState::default();
        self.composer.recall = sd_chat_core::recall::Recall::new();
        self.composer.recall_seeded = false;
        self.composer.resume = None;
        self.composer.goal_busy = None;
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
                        self.set_title(name.clone());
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
                if let Some(ask) = self.composer.mcp_requests.remove(&request) {
                    if ok {
                        self.model.add_note(Tone::Plain, mcp_reply_note(&ask, &payload, &self.model.catalog.agent));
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
            HostFrame::Title(title) if !title.is_empty() => self.set_title(title),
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
        let tail = self.model.items().last().map(|i| (i.key, i.rev));
        let grew_at_end = keys.len() > self.row_keys.len() && keys.last() != self.row_keys.last();
        if let Some(splice) = transcript::key_splice(&self.row_keys, &keys) {
            let at = transcript::item_list_ix(splice.old.start)..transcript::item_list_ix(splice.old.end);
            self.list.splice(at, splice.count);
            if splice.old.start < splice.old.end && !self.markdown.is_empty() {
                let live: HashSet<ItemKey> = keys.iter().copied().collect();
                self.markdown.retain(|key, _| live.contains(key));
            }
            let after = splice.old.start + splice.count;
            if after < keys.len() {
                self.remeasure_row(after);
            }
        }
        let dirty = self.model.take_dirty();
        let last_same = tail.is_some() && keys.last() == self.row_keys.last();
        let last_moved = last_same && (tail.map(|t| t.1) != self.tail_mark.map(|t| t.1) || keys.last().is_some_and(|k| dirty.changed.contains(k)));
        let mut index: HashMap<ItemKey, usize> = HashMap::with_capacity(dirty.changed.len());
        if !dirty.changed.is_empty() {
            for (ix, key) in keys.iter().enumerate() {
                index.insert(*key, ix);
            }
        }
        for key in dirty.changed {
            if let Some(&ix) = index.get(&key) {
                self.list.remeasure_items(transcript::item_list_ix(ix)..transcript::item_list_ix(ix) + 1);
            }
        }
        if (grew_at_end || last_moved) && !self.follow_bottom {
            self.has_unread_below = true;
        }
        self.row_keys = keys;
        self.tail_mark = tail;
    }

    /// The head and tail rows change with the clock and the connection, not the model: the list measures them again
    /// when what they say changes, and the rows beside them whose room depends on them.
    fn sync_edges(&mut self) {
        let head = self.head_signature();
        let head_shown = self.head_shows();
        if head != self.head_sig {
            self.head_sig = head;
            self.list.remeasure_items(0..transcript::HEAD_ROWS);
            if head_shown != self.head_shown {
                self.head_shown = head_shown;
                self.remeasure_row(0);
            }
        }
        let tail = self.tail_signature();
        let tail_shown = !tail.is_empty();
        if tail != self.tail_sig {
            self.tail_sig = tail;
            let end = transcript::item_list_ix(self.row_keys.len());
            self.list.remeasure_items(end..end + 1);
            if tail_shown != self.tail_shown {
                self.tail_shown = tail_shown;
                if let Some(last) = self.row_keys.len().checked_sub(1) {
                    self.remeasure_row(last);
                }
            }
        }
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

    fn jump_to_latest(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.list.set_follow_mode(FollowMode::Tail);
        self.list.scroll_to_end();
        self.follow_bottom = true;
        self.has_unread_below = false;
        self.far_from_bottom = false;
        if self.can_type() {
            self.focus_composer(window, cx);
        }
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
        let typed = self.composer.input.read(cx).value().to_string();
        let current = if typed.is_empty() { self.composer.pending_text.clone().unwrap_or_default() } else { typed };
        if let Some(text) = draft_of(&key).filter(|_| current.is_empty()) {
            self.composer.pending_text = Some(text);
        } else if !current.is_empty() {
            keep_draft(&key, &current);
        }
        // A host's key stands in only until its conversation is known; left behind, it would bring back a sent message.
        let left = std::mem::replace(&mut self.composer.draft_key, key);
        if left.starts_with("host:") {
            keep_draft(&left, "");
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

    /// `row` is an item's index; the list holds the head row before it.
    fn remeasure_row(&self, row: usize) {
        if row < self.row_keys.len() {
            let ix = transcript::item_list_ix(row);
            self.list.remeasure_items(ix..ix + 1);
        }
    }

    pub(super) fn remeasure_item_key(&self, key: ItemKey) {
        if let Some(ix) = self.row_keys.iter().position(|&k| k == key) {
            self.remeasure_row(ix);
        }
    }

    fn is_list_row_ready(&self, list_ix: usize, cx: &App) -> bool {
        let transcript::ListRow::Item(ix) = transcript::list_row(list_ix, self.row_keys.len()) else {
            return true;
        };
        let Some(&key) = self.row_keys.get(ix) else {
            return true;
        };
        self.markdown.get(&key).is_none_or(|entries| entries.iter().all(|entry| entry.is_ready(cx)))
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
        } else if crate::app::is_plain_paste(k) && self.focus.is_focused(window) && self.paste_from_outside(window, cx) {
            cx.stop_propagation();
        }
    }
}

/// What a live `/mcp` subcommand's answer says in the chat: the list as `mcpSummaryNote` puts it, or the change made.
fn mcp_reply_note(ask: &McpAsk, payload: &Value, agent: &str) -> String {
    if *ask == McpAsk::List {
        let mut answer = payload.clone();
        if let Some(obj) = answer.as_object_mut() {
            obj.insert("ok".into(), true.into());
            if obj.get("agent").and_then(Value::as_str).is_none_or(str::is_empty) {
                obj.insert("agent".into(), agent.into());
            }
        }
        if let Ok(data) = PanelData::from_live(&answer) {
            return summary_note(&data);
        }
    }
    mutation_note(ask)
        .or_else(|| payload.get("message").and_then(Value::as_str).map(String::from))
        .unwrap_or_else(|| "MCP request done.".to_string())
}

impl Focusable for ChatView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for ChatView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = DeckPalette::get(cx);
        let (zoom, chosen_width) = {
            let s = self.state.read(cx);
            (s.chat_zoom, s.chat_column_width)
        };
        if zoom != self.zoom || chosen_width != self.chosen_width {
            self.zoom = zoom;
            self.chosen_width = chosen_width;
            self.list.remeasure();
        }
        self.sync_edges();
        self.settle_marks();
        self.composer.prepare(self.zoom, window, cx);
        let pane = div()
            .id("chat-pane")
            .group("chat-pane")
            .track_focus(&self.focus)
            .capture_any_mouse_down(cx.listener(|this, _: &MouseDownEvent, window, cx| this.pressed_pane(window, cx)))
            .key_context("ChatView")
            .capture_key_down(cx.listener(Self::on_root_key))
            .on_drop(cx.listener(|this, paths: &ExternalPaths, _window, cx| this.attach_paths(paths.paths().to_vec(), cx)))
            .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, window, cx| this.drag_grip(event, window, cx)))
            .on_mouse_up(MouseButton::Left, cx.listener(|this, _, _, cx| this.end_grip(cx)))
            .on_mouse_up_out(MouseButton::Left, cx.listener(|this, _, _, cx| this.end_grip(cx)))
            .on_click(cx.listener(|this, event: &ClickEvent, window, cx| this.clicked_pane(event, window, cx)))
            .size_full()
            .relative()
            .flex()
            .flex_col()
            .bg(p.chat_bg)
            .text_color(p.chat_fg)
            .child(self.render_transcript(&p, window, cx))
            .child(self.render_composer(&p, window, cx))
            .child(self.render_drop_overlay(&p, cx));
        zoom::Zoomed::new(zoom, pane, self.ctrl_wheel())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::{MouseButton, Pixels, Point, ScrollDelta, ScrollEvent, list, point, size};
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

    type Sent = Arc<Mutex<Vec<AppCommand>>>;

    fn recording_sink() -> (AppActionSink, Sent) {
        let sent: Sent = Arc::default();
        let into = sent.clone();
        (Arc::new(move |cmd| into.lock().unwrap().push(cmd)), sent)
    }

    fn with_notes(chat: &mut ChatView, count: usize, cx: &mut Context<ChatView>) {
        for i in 0..count {
            chat.model.add_note(Tone::Plain, format!("note number {i}"));
        }
        chat.after_model_change(cx);
    }

    fn wheel(cx: &mut gpui_test::VisualTestContext, delta: ScrollDelta, control: bool) {
        cx.simulate_event(ScrollEvent {
            position: point(px(250.), px(120.)),
            delta,
            modifiers: gpui_kit::Modifiers { control, ..Default::default() },
            ..Default::default()
        });
    }

    #[test]
    fn ctrl_wheel_over_the_chat_zooms_it_and_leaves_the_conversation_where_it_was() {
        let mut app = TestAppContext::single();
        app.update(gpui_kit::init);
        let cx = app.add_empty_window();
        let (sink, sent) = recording_sink();
        let chat = cx.update(|window, cx| {
            let state = cx.new(|_| AppState::default());
            cx.new(|cx| ChatView::new(state, sink, window, cx))
        });
        chat.update(cx, |chat, cx| with_notes(chat, 60, cx));
        let draw = |cx: &mut gpui_test::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(600.), px(500.)), |_, _| chat.clone().into_any_element());
        };
        draw(cx);

        wheel(cx, ScrollDelta::Lines(point(0., 3.)), true);
        wheel(cx, ScrollDelta::Pixels(point(px(0.), px(-120.))), true);
        let zooms: Vec<AppCommand> = sent.lock().unwrap().clone();
        assert_eq!(zooms, vec![AppCommand::SetChatZoom(1.1), AppCommand::SetChatZoom(0.9)], "wheel up zooms in, down zooms out");
        chat.read_with(cx, |chat, _| assert!(chat.follow_bottom && !chat.far_from_bottom, "the conversation did not scroll"));

        draw(cx);
        wheel(cx, ScrollDelta::Pixels(point(px(0.), px(400.))), false);
        assert_eq!(sent.lock().unwrap().len(), 2, "a plain wheel is not a zoom");
        chat.read_with(cx, |chat, _| assert!(!chat.follow_bottom, "a plain wheel still scrolls the conversation"));
    }

    #[test]
    fn every_chat_draws_its_prose_at_the_shared_zoom() {
        let mut app = TestAppContext::single();
        app.update(gpui_kit::init);
        let cx = app.add_empty_window();
        let (state, chat) = cx.update(|window, cx| {
            let state = cx.new(|_| AppState::default());
            let sink: AppActionSink = Arc::new(|_| {});
            let chat = cx.new(|cx| ChatView::new(state.clone(), sink, window, cx));
            (state, chat)
        });
        chat.update(cx, |chat, cx| with_notes(chat, 1, cx));
        let row_height = |cx: &mut gpui_test::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(900.), px(500.)), |_, _| chat.clone().into_any_element());
            f32::from(cx.debug_bounds("chat-row-0").expect("the note is drawn").size.height)
        };
        let normal = row_height(cx);
        state.update(cx, |s, cx| {
            s.handle(AppCommand::SetChatZoom(1.5));
            cx.notify();
        });
        let zoomed = row_height(cx);
        let ratio = zoomed / normal;
        assert!((1.4..=1.6).contains(&ratio), "a note {normal}px tall at 100% is {zoomed}px at 150%");
        chat.read_with(cx, |chat, _| assert_eq!(chat.zoom, 1.5));
    }

    struct Wide(Entity<ChatView>, f32);

    impl Render for Wide {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            div().w(px(self.1)).h(px(600.)).child(self.0.clone())
        }
    }

    /// A window whose own root is the chat: a press makes the window draw its root again, which `cx.draw` is not.
    fn wide_chat(
        app: &mut TestAppContext,
        saved: sd_protocol::Settings,
    ) -> (Sent, Entity<AppState>, Entity<ChatView>, &mut gpui_test::VisualTestContext) {
        sized_chat(app, saved, 1400.)
    }

    fn sized_chat(
        app: &mut TestAppContext,
        saved: sd_protocol::Settings,
        pane: f32,
    ) -> (Sent, Entity<AppState>, Entity<ChatView>, &mut gpui_test::VisualTestContext) {
        app.update(gpui_kit::init);
        let (sink, sent) = recording_sink();
        let (wide, cx) = app.add_window_view(|window, cx| {
            let state = cx.new(|_| AppState::new(saved));
            let chat = cx.new(|cx| ChatView::new(state, sink, window, cx));
            chat.update(cx, |chat, cx| with_notes(chat, 1, cx));
            Wide(chat, pane)
        });
        let chat = wide.read_with(cx, |w, _| w.0.clone());
        let state = chat.read_with(cx, |c, _| c.state.clone());
        frame(cx);
        (sent, state, chat, cx)
    }

    fn row_width(cx: &mut gpui_test::VisualTestContext) -> f32 {
        frame(cx);
        f32::from(cx.debug_bounds("chat-row-0").expect("the note is drawn").size.width)
    }

    #[test]
    fn a_dragged_column_shows_at_once_is_saved_when_let_go_and_opens_every_pane_at_that_width() {
        let mut app = TestAppContext::single();
        let saved = sd_protocol::Settings { chat_column_width: Some(900.0), ..Default::default() };
        let (sent, state, _chat, cx) = wide_chat(&mut app, saved);
        let mods = gpui_kit::Modifiers::default();
        assert_eq!(row_width(cx), 900.0, "the pane opens at the saved width");

        let grip = cx.debug_bounds("chat-grip-left").expect("the grip is drawn").center();
        let to = point(grip.x - px(50.), grip.y);
        cx.simulate_mouse_down(grip, MouseButton::Left, mods);
        cx.simulate_mouse_move(to, Some(MouseButton::Left), mods);
        assert_eq!(row_width(cx), 1000.0, "the centred column grows by both edges as the grip moves");
        assert_eq!(state.read_with(cx, |s, _| s.chat_column_width), Some(1000.0));
        assert!(sent.lock().unwrap().is_empty(), "nothing is saved mid-drag");
        cx.simulate_mouse_up(to, MouseButton::Left, mods);
        assert_eq!(*sent.lock().unwrap(), vec![AppCommand::SetChatColumnWidth(Some(1000.0))], "letting go saves it");

        let another = cx.update(|window, cx| {
            let sink: AppActionSink = Arc::new(|_| {});
            cx.new(|cx| ChatView::new(state.clone(), sink, window, cx))
        });
        another.read_with(cx, |c, _| assert_eq!(c.column(), 1000.0, "a pane opened later takes the width"));

        sent.lock().unwrap().clear();
        frame(cx);
        let grip = cx.debug_bounds("chat-grip-left").unwrap().center();
        cx.simulate_event(MouseDownEvent { button: MouseButton::Left, position: grip, modifiers: mods, click_count: 2, first_mouse: false });
        cx.simulate_mouse_up(grip, MouseButton::Left, mods);
        assert_eq!(*sent.lock().unwrap(), vec![AppCommand::SetChatColumnWidth(None)], "a double click resets it");
        assert_eq!(row_width(cx), DEFAULT_COLUMN_WIDTH);
    }

    #[test]
    fn a_grip_let_go_outside_the_transcript_still_saves_on_the_next_move() {
        let mut app = TestAppContext::single();
        let (sent, state, _chat, cx) = wide_chat(&mut app, sd_protocol::Settings::default());
        let mods = gpui_kit::Modifiers::default();
        let grip = cx.debug_bounds("chat-grip-left").expect("the grip is drawn").center();
        let to = point(grip.x - px(30.), grip.y);
        cx.simulate_mouse_down(grip, MouseButton::Left, mods);
        cx.simulate_mouse_move(to, Some(MouseButton::Left), mods);
        frame(cx);
        assert!(sent.lock().unwrap().is_empty());
        cx.simulate_mouse_move(point(to.x, grip.y + px(10.)), None, mods);
        let width = DEFAULT_COLUMN_WIDTH + 60.0;
        assert_eq!(*sent.lock().unwrap(), vec![AppCommand::SetChatColumnWidth(Some(width))], "a move with no button held ends the drag");
        assert_eq!(state.read_with(cx, |s, _| s.chat_column_width), Some(width));
    }

    #[test]
    fn grips_sit_on_the_column_edges_and_the_composer_lines_up_with_the_text() {
        let mut app = TestAppContext::single();
        let saved = sd_protocol::Settings { chat_column_width: Some(900.0), ..Default::default() };
        let (_sent, _state, _chat, cx) = wide_chat(&mut app, saved);
        frame(cx);
        let row = cx.debug_bounds("chat-row-0").expect("the note is drawn");
        let left = cx.debug_bounds("chat-grip-left").expect("the left grip is drawn");
        let right = cx.debug_bounds("chat-grip-right").expect("the right grip is drawn");
        let composer = cx.debug_bounds("chat-composer-box").expect("the box is drawn");
        assert_eq!(f32::from(row.size.width), 900.0, "the padding is inside the chosen width");
        assert_eq!(left.center().x, row.left(), "the left grip is on the column's outer edge");
        assert_eq!(right.center().x, row.right());
        let side = transcript::CHAT_SIDE_PADDING;
        assert_eq!(f32::from(composer.left() - row.left()), side, "the composer starts where the text does");
        assert_eq!(f32::from(row.right() - composer.right()), side);
    }

    #[test]
    fn grips_stay_inside_a_pane_narrower_than_the_saved_width_and_answer_the_first_move() {
        let mut app = TestAppContext::single();
        let saved = sd_protocol::Settings { chat_column_width: Some(1322.0), ..Default::default() };
        let (sent, state, _chat, cx) = sized_chat(&mut app, saved, 600.);
        let mods = gpui_kit::Modifiers::default();
        assert_eq!(row_width(cx), 600.0, "the column fills a pane narrower than it");

        let left = cx.debug_bounds("chat-grip-left").expect("the left grip is drawn");
        let right = cx.debug_bounds("chat-grip-right").expect("the right grip is drawn");
        for (name, grip) in [("left", left), ("right", right)] {
            assert!(f32::from(grip.left()) >= 0.0 && f32::from(grip.right()) <= 600.0, "the {name} grip {grip:?} is inside the pane");
        }
        assert_eq!(f32::from(left.center().x), transcript::GRIP_INSET, "the left grip sits GRIP_INSET in from the pane's edge");
        assert_eq!(f32::from(right.center().x), 600.0 - transcript::GRIP_INSET);

        let at = left.center();
        let to = point(at.x + px(20.), at.y);
        cx.simulate_mouse_down(at, MouseButton::Left, mods);
        cx.simulate_mouse_move(to, Some(MouseButton::Left), mods);
        assert_eq!(row_width(cx), 560.0, "the drag starts from the width drawn, not the 1322 saved");
        cx.simulate_mouse_up(to, MouseButton::Left, mods);
        assert_eq!(*sent.lock().unwrap(), vec![AppCommand::SetChatColumnWidth(Some(560.0))]);

        frame(cx);
        let at = cx.debug_bounds("chat-grip-left").unwrap().center();
        cx.simulate_event(MouseDownEvent { button: MouseButton::Left, position: at, modifiers: mods, click_count: 2, first_mouse: false });
        cx.simulate_mouse_up(at, MouseButton::Left, mods);
        assert_eq!(row_width(cx), 600.0, "the 880 default fills this pane too");
        let at = cx.debug_bounds("chat-grip-left").unwrap().center();
        let to = point(px(1.), at.y);
        cx.simulate_mouse_down(at, MouseButton::Left, mods);
        cx.simulate_mouse_move(to, Some(MouseButton::Left), mods);
        cx.simulate_mouse_up(to, MouseButton::Left, mods);
        assert_eq!(state.read_with(cx, |s, _| s.chat_column_width), Some(600.0), "a drag outward stops at the pane");
    }

    #[test]
    fn the_last_row_alone_keeps_the_column_bottom_padding() {
        let mut app = TestAppContext::single();
        const ROWS: [&str; 2] = ["chat-row-0", "chat-row-1"];
        const SLOTS: [&str; 2] = ["chat-slot-0", "chat-slot-1"];
        let below_box = |cx: &mut gpui_test::VisualTestContext, ix: usize| {
            frame(cx);
            let slot = cx.debug_bounds(SLOTS[ix]).expect("the slot is drawn");
            let row = cx.debug_bounds(ROWS[ix]).unwrap();
            f32::from(slot.bottom() - row.bottom())
        };
        let (_sent, _state, chat, cx) = wide_chat(&mut app, sd_protocol::Settings::default());
        let height = |cx: &mut gpui_test::VisualTestContext, ix: usize| {
            frame(cx);
            f32::from(cx.debug_bounds(ROWS[ix]).expect("the row is drawn").size.height)
        };
        let outer = |cx: &mut gpui_test::VisualTestContext, ix: usize, next: usize| {
            frame(cx);
            let this = cx.debug_bounds(ROWS[ix]).unwrap();
            let below = cx.debug_bounds(ROWS[next]).unwrap();
            f32::from(below.top() - this.bottom())
        };
        let alone = height(cx, 0);
        assert_eq!(below_box(cx, 0), transcript::TRANSCRIPT_BOTTOM_PAD, "the last row carries the column's bottom padding");
        chat.update(cx, |chat, cx| with_notes(chat, 1, cx));
        assert_eq!(height(cx, 0), alone, "the note's own box is unchanged");
        assert_eq!(below_box(cx, 0), 0.0);
        assert_eq!(below_box(cx, 1), transcript::TRANSCRIPT_BOTTOM_PAD);
        assert_eq!(
            outer(cx, 0, 1),
            transcript::BLOCK_GAP,
            "once a row follows it, the former last row gives up its bottom padding"
        );
    }

    fn selector(text: String) -> &'static str {
        Box::leak(text.into_boxed_str())
    }

    #[test]
    fn a_user_messages_hover_actions_take_no_room_of_their_own() {
        let mut app = TestAppContext::single();
        let (_sent, _state, chat, cx) = wide_chat(&mut app, sd_protocol::Settings::default());
        let key = chat.update(cx, |chat, cx| {
            chat.model.ingest_durable_line(&serde_json::json!({ "type": "user", "isReplay": true, "message": { "role": "user", "content": "hello there" } }));
            chat.after_model_change(cx);
            chat.model.items().last().expect("the message is kept").key
        });
        frame(cx);
        let row = cx.debug_bounds("chat-row-1").expect("the message is drawn");
        let bubble = cx.debug_bounds(selector(format!("chat-user-bubble-{key}"))).expect("the bubble is drawn");
        let actions = cx.debug_bounds(selector(format!("chat-user-actions-{key}"))).expect("the actions are laid out while hidden");
        assert_eq!(row.size.height, bubble.size.height, "the row is as tall as its bubble: the actions add nothing below it");
        assert!(actions.right() <= bubble.left() + px(0.5), "the actions sit beside the bubble, not over it: {actions:?} {bubble:?}");
        assert!(actions.bottom() <= bubble.bottom() + px(0.5) && actions.top() >= row.top() - px(0.5), "{actions:?} {row:?}");
        assert!(actions.left() >= row.left(), "the actions stay inside the row: {actions:?} {row:?}");
    }

    #[test]
    fn a_question_sent_and_not_yet_answered_keeps_its_options_and_a_click_on_one_does_nothing() {
        let mut app = TestAppContext::single();
        let (chat, cx) = chat_window(&mut app);
        let sent = Arc::new(Mutex::new(Vec::<String>::new()));
        chat.update(cx, |chat, cx| {
            let sink = sent.clone();
            chat.callbacks.send_host_json = Arc::new(move |line| sink.lock().unwrap().push(line));
            chat.connected = true;
            chat.ask_question("q-r9", "q-t9", cx);
            chat.asks.sent.insert("q-r9".into());
            cx.notify();
        });
        frame(cx);
        let option = cx.debug_bounds("chat-ask-option-q-t9-0-0").expect("a sent card still shows what could be picked");
        cx.simulate_click(option.center(), gpui_kit::Modifiers::default());
        frame(cx);
        assert!(sent.lock().unwrap().is_empty(), "a spent card answers nothing");
        assert!(chat.read_with(cx, |chat, _| chat.asks.picks.get("q-t9").is_none_or(|p| p.iter().all(|p| p.options.is_empty()))));

        chat.update(cx, |chat, cx| {
            chat.asks.sent.clear();
            cx.notify();
        });
        frame(cx);
        let option = cx.debug_bounds("chat-ask-option-q-t9-0-0").expect("the live card shows its options");
        cx.simulate_click(option.center(), gpui_kit::Modifiers::default());
        frame(cx);
        assert_eq!(sent.lock().unwrap().len(), 1, "control: a live card's single question is answered by a click");
    }

    fn host_lines(chat: &Entity<ChatView>, cx: &mut gpui_test::VisualTestContext) -> Arc<Mutex<Vec<String>>> {
        let sent = Arc::new(Mutex::new(Vec::<String>::new()));
        chat.update(cx, |chat, _| {
            let sink = sent.clone();
            chat.callbacks.send_host_json = Arc::new(move |line| sink.lock().unwrap().push(line));
            chat.connected = true;
        });
        sent
    }

    #[test]
    fn an_empty_chat_says_to_type_and_the_first_message_takes_its_place() {
        let mut app = TestAppContext::single();
        let (chat, cx) = chat_window(&mut app);
        assert!(cx.debug_bounds("chat-empty").is_some(), "nothing said yet");
        chat.update(cx, |chat, cx| with_notes(chat, 1, cx));
        frame(cx);
        assert!(cx.debug_bounds("chat-empty").is_none());
        assert!(cx.debug_bounds("chat-row-0").is_some());
    }

    #[test]
    fn load_earlier_is_the_first_row_of_the_list_and_asks_once_while_connected() {
        let mut app = TestAppContext::single();
        let (chat, cx) = chat_window(&mut app);
        let sent = host_lines(&chat, cx);
        let said = serde_json::json!({ "type": "assistant", "uuid": "a-1", "message": { "role": "assistant", "content": [{ "type": "text", "text": "hi" }] }, "parent_tool_use_id": null });
        chat.update(cx, |chat, cx| {
            chat.model.stream.host_revision = 2;
            chat.model.set_earlier(true);
            chat.model.ingest_durable_line(&said);
            chat.after_model_change(cx);
        });
        frame(cx);
        assert!(cx.debug_bounds("chat-earlier").is_none(), "a host that cannot page is not asked");

        chat.update(cx, |chat, cx| {
            chat.model.stream.host_revision = 7;
            cx.notify();
        });
        frame(cx);
        let button = cx.debug_bounds("chat-earlier").expect("the host pages and there is more");
        let first = cx.debug_bounds("chat-row-0").unwrap();
        assert!(button.bottom() <= first.top(), "it sits in the list above the first message: {button:?} {first:?}");

        chat.update(cx, |chat, _| chat.connected = false);
        cx.simulate_click(button.center(), gpui_kit::Modifiers::default());
        frame(cx);
        assert!(sent.lock().unwrap().is_empty(), "nothing is asked on a closed socket");

        chat.update(cx, |chat, cx| {
            chat.connected = true;
            cx.notify();
        });
        frame(cx);
        let button = cx.debug_bounds("chat-earlier").unwrap();
        cx.simulate_click(button.center(), gpui_kit::Modifiers::default());
        frame(cx);
        assert_eq!(sent.lock().unwrap().len(), 1, "one page is asked for");
        assert!(sent.lock().unwrap()[0].contains("history"), "{:?}", sent.lock().unwrap());
        assert!(chat.read_with(cx, |chat, _| chat.model.loading_earlier()));
        let button = cx.debug_bounds("chat-earlier").expect("it stays while the page comes");
        cx.simulate_click(button.center(), gpui_kit::Modifiers::default());
        frame(cx);
        assert_eq!(sent.lock().unwrap().len(), 1, "and is not asked for twice");
    }

    #[test]
    fn the_tail_row_comes_after_the_last_message_and_takes_the_bottom_padding_from_it() {
        let mut app = TestAppContext::single();
        let (_sent, _state, chat, cx) = wide_chat(&mut app, sd_protocol::Settings::default());
        let pad = |cx: &mut gpui_test::VisualTestContext| {
            frame(cx);
            let slot = cx.debug_bounds("chat-slot-0").expect("the note is drawn");
            let row = cx.debug_bounds("chat-row-0").unwrap();
            f32::from(slot.bottom() - row.bottom())
        };
        assert_eq!(pad(cx), transcript::TRANSCRIPT_BOTTOM_PAD);
        assert!(cx.debug_bounds("chat-tail-column").is_none(), "control: nothing to say under it");

        chat.update(cx, |chat, cx| {
            chat.model.stream.host_revision = 5;
            cx.notify();
        });
        assert_eq!(pad(cx), 0.0, "the note gives up the padding");
        let row = cx.debug_bounds("chat-row-0").unwrap();
        let tail = cx.debug_bounds("chat-tail-column").expect("a host from before replays says so under the conversation");
        assert_eq!(f32::from(tail.top() - row.bottom()), transcript::BLOCK_GAP);

        chat.update(cx, |chat, cx| {
            chat.model.stream.host_revision = 7;
            cx.notify();
        });
        assert_eq!(pad(cx), transcript::TRANSCRIPT_BOTTOM_PAD, "and takes it back when the tail is empty again");
        assert!(cx.debug_bounds("chat-tail-column").is_none());
    }

    #[test]
    fn new_words_in_the_last_message_count_as_news_below_for_a_reader_further_up() {
        let mut app = TestAppContext::single();
        let (chat, cx) = chat_window(&mut app);
        let call = serde_json::json!({ "type": "assistant", "message": { "role": "assistant", "content": [{ "type": "tool_use", "id": "b1", "name": "Bash", "input": { "command": "ls" } }] }, "parent_tool_use_id": null });
        let result = serde_json::json!({ "type": "user", "message": { "role": "user", "content": [{ "type": "tool_result", "tool_use_id": "b1", "content": "a.txt", "is_error": false }] }, "parent_tool_use_id": null });
        chat.update(cx, |chat, cx| {
            chat.model.ingest_durable_line(&call);
            chat.after_model_change(cx);
            chat.follow_bottom = false;
            chat.has_unread_below = false;
            chat.after_model_change(cx);
        });
        assert!(!chat.read_with(cx, |chat, _| chat.has_unread_below), "control: nothing changed");
        chat.update(cx, |chat, cx| {
            chat.model.ingest_durable_line(&result);
            chat.after_model_change(cx);
        });
        assert!(chat.read_with(cx, |chat, _| chat.has_unread_below), "the last call's result arrived below");
    }

    fn settings_known(chat: &Entity<ChatView>, cx: &mut gpui_test::VisualTestContext) {
        chat.update(cx, |chat, cx| {
            chat.model.apply_frame(sd_chat_core::wire::HostFrame::Settings(Default::default()));
            cx.notify();
        });
        frame(cx);
    }

    fn click(cx: &mut gpui_test::VisualTestContext, what: &'static str) {
        let at = cx.debug_bounds(what).unwrap_or_else(|| panic!("{what} is drawn"));
        cx.simulate_click(at.center(), gpui_kit::Modifiers::default());
        frame(cx);
    }

    fn type_into_box(chat: &Entity<ChatView>, cx: &mut gpui_test::VisualTestContext, text: &str) {
        cx.update(|window, cx| chat.update(cx, |chat, cx| chat.composer.input.update(cx, |input, cx| input.set_value(text.to_string(), window, cx))));
        frame(cx);
    }

    #[test]
    fn the_send_button_is_a_34_px_square_that_answers_only_when_it_can_send() {
        let mut app = TestAppContext::single();
        let (chat, cx) = chat_window(&mut app);
        let sent = host_lines(&chat, cx);
        frame(cx);
        let button = cx.debug_bounds("chat-send").expect("the send button is drawn");
        assert_eq!((f32::from(button.size.width), f32::from(button.size.height)), (34.0, 34.0));

        click(cx, "chat-send");
        assert!(sent.lock().unwrap().is_empty(), "an empty box sends nothing");

        type_into_box(&chat, cx, "hello");
        chat.update(cx, |chat, _| chat.connected = false);
        click(cx, "chat-send");
        assert!(sent.lock().unwrap().is_empty(), "nothing goes to a closed socket");

        chat.update(cx, |chat, cx| {
            chat.connected = true;
            cx.notify();
        });
        frame(cx);
        click(cx, "chat-send");
        assert_eq!(sent.lock().unwrap().len(), 1, "control: typed words are sent");
        assert!(sent.lock().unwrap()[0].contains("hello"));

        chat.update(cx, |chat, cx| {
            chat.model.ingest_live_line(&serde_json::json!({ "type": "system", "subtype": "init" }));
            cx.notify();
        });
        frame(cx);
        click(cx, "chat-send");
        assert_eq!(sent.lock().unwrap().len(), 2, "a running turn with nothing typed is stopped");
        assert!(sent.lock().unwrap()[1].contains("interrupt"), "{:?}", sent.lock().unwrap());
    }

    #[test]
    fn the_composer_says_reconnecting_while_the_socket_is_down() {
        let mut app = TestAppContext::single();
        let (chat, cx) = chat_window(&mut app);
        frame(cx);
        assert!(cx.debug_bounds("chat-composer-status").is_some(), "a pane not yet connected says so");
        assert_eq!(chat.read_with(cx, |chat, cx| chat.composer_status_text(cx)).as_deref(), Some("Reconnecting…"));
        let _sent = host_lines(&chat, cx);
        chat.update(cx, |_, cx| cx.notify());
        frame(cx);
        assert!(cx.debug_bounds("chat-composer-status").is_none(), "an idle connected session has nothing to say");
    }

    #[test]
    fn the_attach_button_and_the_pickers_wait_for_the_settings_and_a_picker_offers_what_is_in_force() {
        let mut app = TestAppContext::single();
        let (chat, cx) = chat_window(&mut app);
        let _sent = host_lines(&chat, cx);
        frame(cx);
        for what in ["chat-attach", "chat-model", "chat-effort", "chat-mode"] {
            assert!(cx.debug_bounds(what).is_none(), "{what} waits for the host to say what is in force");
        }
        chat.update(cx, |chat, cx| {
            let settings = sd_chat_core::wire::Settings { model: "house-model".into(), effort: "high".into(), ..Default::default() };
            chat.model.apply_frame(sd_chat_core::wire::HostFrame::Settings(settings));
            cx.notify();
        });
        frame(cx);
        assert!(cx.debug_bounds("chat-attach").is_some(), "a host that says what is in force takes attachments");
        for what in ["chat-model", "chat-effort", "chat-mode"] {
            assert!(cx.debug_bounds(what).is_none(), "{what} waits for the host's list of models");
        }

        chat.update(cx, |chat, cx| {
            let first = sd_chat_core::wire::ModelEntry { value: "m-1".into(), name: "Model One".into(), description: "the first".into(), ..Default::default() };
            chat.model.catalog.models = vec![first];
            cx.notify();
        });
        frame(cx);
        for what in ["chat-model", "chat-effort"] {
            assert!(cx.debug_bounds(what).is_some(), "{what} shows once the models and its value are known");
        }
        assert!(cx.debug_bounds("chat-mode").is_none(), "the mode was not said, so it is not guessed");
        click(cx, "chat-model");
        assert!(cx.debug_bounds("chat-picker-1").is_some(), "the picker opens with both rows");
        let rows = chat.read_with(cx, |chat, _| chat.picker_rows(composer::PickerKind::Model).0);
        assert_eq!(rows.iter().map(|r| (r.value.as_str(), r.on)).collect::<Vec<_>>(), [("m-1", false), ("house-model", true)], "what is in force comes last");
        assert_eq!(rows[0].description, "the first", "a model's description is its tooltip");
    }

    #[test]
    fn the_resume_picker_closes_from_its_header() {
        let mut app = TestAppContext::single();
        let (chat, cx) = chat_window(&mut app);
        chat.update(cx, |chat, cx| {
            chat.composer.resume =
                Some(composer::ResumePicker { request: "p1".into(), current: String::new(), sessions: Some(Vec::new()), selected: 0, resuming: None });
            cx.notify();
        });
        frame(cx);
        click(cx, "chat-resume-close");
        assert!(chat.read_with(cx, |chat, _| chat.composer.resume.is_none()));
    }

    fn submit_text(chat: &Entity<ChatView>, cx: &mut gpui_test::VisualTestContext, text: &str) {
        type_into_box(chat, cx, text);
        cx.update(|window, cx| {
            chat.update(cx, |chat, cx| {
                chat.composer.slash.items.clear();
                chat.composer.slash.closed_for = Some(text.to_string());
                chat.submit(window, cx);
            })
        });
        frame(cx);
    }

    fn note_texts(chat: &Entity<ChatView>, cx: &mut gpui_test::VisualTestContext) -> Vec<(Tone, String)> {
        chat.read_with(cx, |chat, _| {
            chat.model
                .items()
                .iter()
                .filter_map(|i| match &i.body {
                    sd_chat_core::model::ItemBody::Note(n) => Some((n.tone, n.text.clone())),
                    _ => None,
                })
                .collect()
        })
    }

    fn request_of(line: &str) -> String {
        serde_json::from_str::<Value>(line).unwrap()["request"].as_str().unwrap().to_string()
    }

    #[test]
    fn an_antigravity_mcp_subcommand_is_handed_to_the_deck_and_only_a_bare_mcp_opens_the_manager() {
        let mut app = TestAppContext::single();
        let (chat, cx) = chat_window(&mut app);
        let sent = host_lines(&chat, cx);
        let asked = Arc::new(Mutex::new(Vec::<McpAsk>::new()));
        let opened = Arc::new(Mutex::new(0usize));
        chat.update(cx, |chat, _| {
            chat.model.catalog.agent = "Antigravity".into();
            let (a, o) = (asked.clone(), opened.clone());
            chat.callbacks.run_agy_mcp = Arc::new(move |ask| a.lock().unwrap().push(ask));
            chat.callbacks.open_mcp_panel = Arc::new(move || *o.lock().unwrap() += 1);
        });
        submit_text(&chat, cx, "/mcp disable gh");
        submit_text(&chat, cx, "/mcp list");
        submit_text(&chat, cx, "/mcp add --workspace fs npx -y server");
        assert_eq!(
            *asked.lock().unwrap(),
            vec![
                McpAsk::Toggle { name: "gh".into(), disabled: true },
                McpAsk::List,
                McpAsk::AddStdio { scope: "workspace".into(), name: "fs".into(), command: "npx".into(), args: vec!["-y".into(), "server".into()] },
            ]
        );
        assert_eq!(*opened.lock().unwrap(), 0, "a subcommand is run, not answered by opening the manager");
        submit_text(&chat, cx, "/mcp");
        assert_eq!(*opened.lock().unwrap(), 1, "control: a bare /mcp opens the manager");
        assert!(sent.lock().unwrap().is_empty(), "an Antigravity host is sent none of these: its config is the daemon's to read");
    }

    #[test]
    fn a_live_mcp_subcommand_says_what_it_changed_and_a_list_says_each_server_and_who_needs_signing_in() {
        let mut app = TestAppContext::single();
        let (chat, cx) = chat_window(&mut app);
        let sent = host_lines(&chat, cx);
        let asked = Arc::new(Mutex::new(0usize));
        chat.update(cx, |chat, _| {
            chat.model.catalog.agent = "Claude".into();
            chat.model.catalog.mcp = true;
            let a = asked.clone();
            chat.callbacks.run_agy_mcp = Arc::new(move |_| *a.lock().unwrap() += 1);
        });
        submit_text(&chat, cx, "/mcp disable gh");
        assert_eq!(sent.lock().unwrap().len(), 1, "a live session is asked on its own socket");
        assert_eq!(*asked.lock().unwrap(), 0);
        let request = request_of(&sent.lock().unwrap()[0]);
        let answer = serde_json::json!({ "type": "mcp", "request": request, "ok": true, "agent": "Claude",
            "servers": [{ "name": "gh", "transport": "http", "status": "disabled", "disabled": true }] });
        chat.update(cx, |chat, cx| chat.apply_text_frame(&answer.to_string(), cx));
        assert_eq!(
            note_texts(&chat, cx).last().cloned(),
            Some((Tone::Plain, "Disabled MCP server \"gh\". Run /mcp and click Reconnect (or restart the tab) to apply.".into()))
        );

        submit_text(&chat, cx, "/mcp list");
        let request = request_of(&sent.lock().unwrap()[1]);
        let answer = serde_json::json!({ "type": "mcp", "request": request, "ok": true,
            "servers": [
                { "name": "gh", "transport": "http", "status": "connected", "tools": ["a", "b"] },
                { "name": "linear", "transport": "stdio", "status": "needs-auth", "needsAuth": true },
                { "name": "codex-x", "transport": "http", "status": "oAuth" },
                { "name": "off", "transport": "http", "status": "connected", "disabled": true }
            ] });
        chat.update(cx, |chat, cx| chat.apply_text_frame(&answer.to_string(), cx));
        assert_eq!(
            note_texts(&chat, cx).last().map(|n| n.1.clone()).unwrap_or_default(),
            "MCP servers (4, 3 enabled · 1 needs auth): gh (http, connected, 2 cached tools) · linear (stdio, needs auth) · \
             codex-x (http, configured) · off (http, disabled). Run /mcp to manage. Needs OAuth sign-in: linear."
        );

        submit_text(&chat, cx, "/mcp remove gh");
        let request = request_of(&sent.lock().unwrap()[2]);
        let refused = serde_json::json!({ "type": "mcp", "request": request, "ok": false, "error": "Codex MCP supports status and reload (not remove)." });
        chat.update(cx, |chat, cx| chat.apply_text_frame(&refused.to_string(), cx));
        assert_eq!(note_texts(&chat, cx).last().cloned(), Some((Tone::Error, "Codex MCP supports status and reload (not remove).".into())));
    }

    #[test]
    fn a_skills_reload_that_is_never_answered_is_given_up_after_fifteen_seconds() {
        let mut app = TestAppContext::single();
        let (chat, cx) = chat_window(&mut app);
        let sent = host_lines(&chat, cx);
        chat.update(cx, |chat, _| {
            chat.model.catalog.reload = true;
            chat.model.stream.host_revision = 11;
        });
        type_into_box(&chat, cx, "/skills reload");
        cx.update(|window, cx| {
            chat.update(cx, |chat, cx| {
                chat.composer.slash.items.clear();
                chat.composer.slash.closed_for = Some("/skills reload".into());
                chat.submit(window, cx);
            })
        });
        frame(cx);
        assert_eq!(sent.lock().unwrap().len(), 1, "the reload is asked for: {:?}", sent.lock().unwrap());
        assert_eq!(chat.read_with(cx, |chat, cx| chat.composer_status_text(cx)).as_deref(), Some("Reloading skills…"));
        let notes = |cx: &mut gpui_test::VisualTestContext| chat.read_with(cx, |chat, _| format!("{:?}", chat.model.items()).matches("Timed out reloading skills.").count());

        cx.executor().advance_clock(composer::SKILLS_WAIT - std::time::Duration::from_secs(1));
        frame(cx);
        assert_eq!(notes(cx), 0, "control: still waiting before fifteen seconds");

        cx.executor().advance_clock(std::time::Duration::from_secs(2));
        frame(cx);
        assert_eq!(notes(cx), 1);
        assert_eq!(chat.read_with(cx, |chat, cx| chat.composer_status_text(cx)), None, "the status lets go of it");
    }

    #[test]
    fn a_goal_change_on_its_way_takes_no_second_click_and_never_goes_to_a_closed_socket() {
        let mut app = TestAppContext::single();
        let (chat, cx) = chat_window(&mut app);
        let sent = host_lines(&chat, cx);
        let goal = |status: &str| sd_chat_core::wire::Goal { objective: "ship it".into(), status: status.into(), ..Default::default() };
        chat.update(cx, |chat, cx| {
            chat.model.goal = Some(goal("active"));
            cx.notify();
        });
        frame(cx);
        chat.update(cx, |chat, _| chat.connected = false);
        click(cx, "chat-goal-pause");
        assert!(sent.lock().unwrap().is_empty(), "nothing goes to a closed socket");

        chat.update(cx, |chat, cx| {
            chat.connected = true;
            cx.notify();
        });
        frame(cx);
        click(cx, "chat-goal-pause");
        assert_eq!(sent.lock().unwrap().len(), 1);
        assert!(cx.debug_bounds("chat-goal-pause").is_none(), "Pausing… stands in for the button");
        assert!(!chat.read_with(cx, |chat, _| chat.goal_usable()));

        chat.update(cx, |chat, cx| chat.apply_text_frame(r#"{"type":"goal","goal":{"objective":"ship it","status":"paused"}}"#, cx));
        frame(cx);
        assert!(chat.read_with(cx, |chat, _| chat.composer.goal_busy.is_none()), "the host's answer ends it");
        assert!(chat.read_with(cx, |chat, _| chat.model.goal.as_ref().is_some_and(|g| g.status == "paused")));
    }

    #[test]
    fn a_task_asked_to_stop_is_asked_once_and_forgotten_when_it_goes() {
        let mut app = TestAppContext::single();
        let (chat, cx) = chat_window(&mut app);
        let sent = host_lines(&chat, cx);
        chat.update(cx, |chat, cx| {
            chat.model.bg_tasks = vec![sd_chat_core::wire::BgTask { id: "t1".into(), kind: "local_bash".into(), ..Default::default() }];
            cx.notify();
        });
        frame(cx);
        click(cx, "chat-task-stop-0");
        click(cx, "chat-task-stop-0");
        assert_eq!(sent.lock().unwrap().len(), 1, "the second click finds it stopping: {:?}", sent.lock().unwrap());
        chat.update(cx, |chat, cx| {
            chat.model.bg_tasks.clear();
            cx.notify();
        });
        frame(cx);
        assert!(chat.read_with(cx, |chat, _| chat.composer.stopping.is_empty()));
    }

    #[test]
    fn up_inside_a_wrapped_line_moves_the_caret_rather_than_recalling() {
        let mut app = TestAppContext::single();
        let (chat, cx) = chat_window(&mut app);
        let long = "word ".repeat(400);
        type_into_box(&chat, cx, &long);
        let edge = |cx: &mut gpui_test::VisualTestContext, at: usize, up: bool| {
            cx.update(|_, cx| {
                chat.update(cx, |chat, cx| {
                    chat.composer.input.update(cx, |input, cx| input.set_selected_range(at..at, cx));
                    composer::caret_on_edge_row(chat.composer.input.read(cx), up)
                })
            })
        };
        let end = long.len();
        assert!(!edge(cx, end, true), "the end of a wrapped line is not on its first row");
        assert!(edge(cx, end, false), "it is on the last");
        assert!(edge(cx, 0, true), "control: the start is on the first row");
        assert!(!edge(cx, 0, false));
    }

    #[test]
    fn files_copied_in_explorer_are_attached_by_ctrl_v() {
        let mut app = TestAppContext::single();
        let (chat, cx) = chat_window(&mut app);
        let dir = tempfile::tempdir().unwrap();
        let pdf = dir.path().join("brief.pdf");
        std::fs::write(&pdf, b"%PDF-1.4 tiny").unwrap();
        let other = dir.path().join("notes.txt");
        std::fs::write(&other, b"words").unwrap();
        let files = ClipboardItem {
            entries: vec![gpui_kit::ClipboardEntry::ExternalPaths(gpui_kit::ExternalPaths(vec![pdf.clone(), other].into()))],
        };
        cx.update(|window, cx| chat.update(cx, |chat, cx| chat.focus_composer(window, cx)));
        copy(cx, files.clone());
        cx.simulate_keystrokes("ctrl-v");
        frame(cx);
        assert!(chat.read_with(cx, |chat, _| chat.composer.shelf.is_empty()), "control: nothing before the host takes attachments");

        settings_known(&chat, cx);
        copy(cx, files);
        cx.simulate_keystrokes("ctrl-v");
        frame(cx);
        assert_eq!(composer_text(&chat, cx), "", "file names are not typed into the box");
        let shelf = chat.read_with(cx, |chat, _| chat.composer.shelf.iter().map(|s| (s.name.clone(), s.kind)).collect::<Vec<_>>());
        assert_eq!(shelf, vec![("brief.pdf".to_string(), composer::AttachKind::Pdf)], "the PDF is attached and the text file is not");
    }

    #[test]
    fn a_draft_typed_before_the_conversation_is_known_moves_to_it_and_leaves_no_host_draft_behind() {
        let mut app = TestAppContext::single();
        let (chat, cx) = chat_window(&mut app);
        let sent = host_lines(&chat, cx);
        let host_key = chat.read_with(cx, |chat, _| format!("host:{}", chat.host_id));
        cx.update(|window, cx| chat.update(cx, |chat, cx| chat.focus_composer(window, cx)));
        cx.simulate_input("unsent words");
        frame(cx);
        assert_eq!(draft_of(&host_key).as_deref(), Some("unsent words"), "control: kept under the host until the session is known");

        let session = format!("s-{}", host_key.trim_start_matches("host:"));
        chat.update(cx, |chat, cx| {
            chat.model.stream.session = session.clone();
            chat.restore_draft(cx);
        });
        frame(cx);
        assert_eq!(draft_of(&host_key), None, "the host's key is let go");
        assert_eq!(draft_of(&format!("session:{session}")).as_deref(), Some("unsent words"));

        click(cx, "chat-send");
        assert_eq!(sent.lock().unwrap().len(), 1);
        assert_eq!(draft_of(&format!("session:{session}")), None, "a sent message is no draft");
        assert_eq!(draft_of(&host_key), None, "and nothing brings it back under the host");
    }

    #[test]
    fn a_goal_change_on_its_way_ends_at_the_next_goal_frame_even_with_the_same_status() {
        let mut app = TestAppContext::single();
        let (chat, cx) = chat_window(&mut app);
        let _sent = host_lines(&chat, cx);
        chat.update(cx, |chat, cx| {
            chat.model.goal = Some(sd_chat_core::wire::Goal { objective: "ship it".into(), status: "active".into(), ..Default::default() });
            cx.notify();
        });
        frame(cx);
        click(cx, "chat-goal-pause");
        assert!(cx.debug_bounds("chat-goal-pause").is_none(), "Pausing… while the change is on its way");

        chat.update(cx, |chat, cx| chat.apply_text_frame(r#"{"type":"live","line":{"type":"system","subtype":"status"}}"#, cx));
        frame(cx);
        assert!(cx.debug_bounds("chat-goal-pause").is_none(), "control: an unrelated line does not end it");

        chat.update(cx, |chat, cx| chat.apply_text_frame(r#"{"type":"goal","goal":{"objective":"ship it","status":"active"}}"#, cx));
        frame(cx);
        assert!(cx.debug_bounds("chat-goal-pause").is_some(), "the host said the goal again, unchanged: the buttons come back");

        click(cx, "chat-goal-pause");
        chat.update(cx, |chat, cx| chat.apply_text_frame(r#"{"type":"live","line":{"type":"control_response","response":{"subtype":"error"}}}"#, cx));
        frame(cx);
        assert!(cx.debug_bounds("chat-goal-pause").is_some(), "a control answer ends it too");

        click(cx, "chat-goal-pause");
        chat.update(cx, |chat, cx| chat.set_connected(false, cx));
        assert!(chat.read_with(cx, |chat, _| chat.composer.goal_busy.is_none()), "and a dropped socket");
    }

    fn frame(cx: &mut gpui_test::VisualTestContext) {
        cx.run_until_parked();
        cx.update(|window, cx| {
            let _ = window.draw(cx);
        });
    }

    fn chat_window(app: &mut TestAppContext) -> (Entity<ChatView>, &mut gpui_test::VisualTestContext) {
        static WINDOWS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        // Drafts are kept per host for the whole process, and tests share the process.
        let host = format!("paste-test-{}", WINDOWS.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
        app.update(gpui_kit::init);
        let (chat, cx) = app.add_window_view(|window, cx| {
            let state = cx.new(|_| AppState::default());
            let sink: AppActionSink = Arc::new(|_| {});
            ChatView::for_host(host, state, sink, ChatCallbacks::default(), window, cx)
        });
        frame(cx);
        (chat, cx)
    }

    /// As the deck opens its window: under gpui-kit's `Root`, which draws the layer text is selected on.
    fn rooted_chat_window(app: &mut TestAppContext) -> (Entity<ChatView>, &mut gpui_test::VisualTestContext) {
        app.update(gpui_kit::init);
        let mut chat = None;
        let (_root, cx) = app.add_window_view(|window, cx| {
            let state = cx.new(|_| AppState::default());
            let sink: AppActionSink = Arc::new(|_| {});
            let view = cx.new(|cx| ChatView::for_host("rooted-test".into(), state, sink, ChatCallbacks::default(), window, cx));
            chat = Some(view.clone());
            gpui_kit::base::Root::new(view, window, cx)
        });
        frame(cx);
        (chat.expect("the chat was built"), cx)
    }

    fn copy(cx: &mut gpui_test::VisualTestContext, item: ClipboardItem) {
        cx.update(|_, cx| cx.write_to_clipboard(item));
    }

    fn composer_text(chat: &Entity<ChatView>, cx: &mut gpui_test::VisualTestContext) -> String {
        chat.read_with(cx, |chat, cx| chat.composer.input.read(cx).value().to_string())
    }

    fn composer_focused(chat: &Entity<ChatView>, cx: &mut gpui_test::VisualTestContext) -> bool {
        cx.update(|window, cx| chat.read(cx).composer_focused(window, cx))
    }

    #[test]
    fn ctrl_v_in_the_message_box_pastes_text_over_the_selection_and_attaches_an_image() {
        let mut app = TestAppContext::single();
        let (chat, cx) = chat_window(&mut app);
        cx.update(|window, cx| {
            chat.update(cx, |chat, cx| {
                chat.composer.input.update(cx, |input, cx| {
                    input.set_value("hello world", window, cx);
                    input.set_selected_range(6..11, cx);
                });
                chat.focus_composer(window, cx);
            })
        });
        copy(cx, ClipboardItem::new_string("there".into()));
        cx.simulate_keystrokes("ctrl-v");
        assert_eq!(composer_text(&chat, cx), "hello there");

        let png = {
            let mut out = std::io::Cursor::new(Vec::new());
            image::DynamicImage::new_rgba8(2, 2).write_to(&mut out, image::ImageFormat::Png).unwrap();
            out.into_inner()
        };
        let image = ClipboardItem { entries: vec![gpui_kit::ClipboardEntry::Image(Image::from_bytes(ImageFormat::Png, png))] };
        copy(cx, image.clone());
        cx.simulate_keystrokes("ctrl-v");
        assert_eq!(composer_text(&chat, cx), "hello there", "an image is not text");
        chat.read_with(cx, |chat, _| assert!(chat.composer.shelf.is_empty(), "a host that has not said what is in force takes nothing"));

        settings_known(&chat, cx);
        copy(cx, image);
        cx.simulate_keystrokes("ctrl-v");
        assert_eq!(composer_text(&chat, cx), "hello there");
        chat.read_with(cx, |chat, _| assert_eq!(chat.composer.shelf.len(), 1, "the image is attached"));
    }

    #[test]
    fn ctrl_v_on_the_pane_itself_gives_the_box_the_keyboard_and_the_paste() {
        let mut app = TestAppContext::single();
        let (chat, cx) = chat_window(&mut app);
        cx.update(|window, cx| {
            let pane = chat.read(cx).focus.clone();
            window.focus(&pane, cx);
        });
        assert!(!composer_focused(&chat, cx));
        copy(cx, ClipboardItem::new_string("dictated words".into()));
        cx.simulate_keystrokes("ctrl-v");
        assert!(composer_focused(&chat, cx), "the box takes the keyboard");
        assert_eq!(composer_text(&chat, cx), "dictated words");
    }

    #[test]
    fn a_ctrl_v_on_the_pane_leaves_the_box_alone_while_find_is_open_or_after_the_session_ended() {
        let mut app = TestAppContext::single();
        let (chat, cx) = chat_window(&mut app);
        copy(cx, ClipboardItem::new_string("dictated words".into()));
        let focus_pane = |chat: &Entity<ChatView>, cx: &mut gpui_test::VisualTestContext| {
            cx.update(|window, cx| {
                let pane = chat.read(cx).focus.clone();
                window.focus(&pane, cx);
            })
        };

        cx.update(|window, cx| chat.update(cx, |chat, cx| chat.open_find(window, cx)));
        frame(cx);
        focus_pane(&chat, cx);
        cx.simulate_keystrokes("ctrl-v");
        assert_eq!(composer_text(&chat, cx), "", "an open find bar is where a search would be typed");
        assert!(!composer_focused(&chat, cx));

        cx.update(|window, cx| chat.update(cx, |chat, cx| chat.close_find(window, cx)));
        chat.update(cx, |chat, cx| {
            chat.model.exited(None);
            cx.notify();
        });
        frame(cx);
        focus_pane(&chat, cx);
        cx.simulate_keystrokes("ctrl-v");
        assert_eq!(composer_text(&chat, cx), "", "an ended session takes no message");
    }

    #[test]
    fn ctrl_v_in_the_find_box_stays_in_the_find_box() {
        let mut app = TestAppContext::single();
        let (chat, cx) = chat_window(&mut app);
        cx.update(|window, cx| chat.update(cx, |chat, cx| chat.open_find(window, cx)));
        frame(cx);
        copy(cx, ClipboardItem::new_string("needle".into()));
        cx.simulate_keystrokes("ctrl-v");
        assert_eq!(chat.read_with(cx, |chat, cx| chat.find.input.read(cx).value().to_string()), "needle");
        assert_eq!(composer_text(&chat, cx), "", "the message box is left alone");
        assert!(!composer_focused(&chat, cx));
    }

    #[test]
    fn a_plain_click_on_the_conversation_gives_the_box_the_keyboard_and_a_drag_does_not() {
        let mut app = TestAppContext::single();
        let (chat, cx) = chat_window(&mut app);
        chat.update(cx, |chat, cx| with_notes(chat, 3, cx));
        frame(cx);
        let at = point(px(300.), px(60.));
        cx.simulate_mouse_down(at, gpui_kit::MouseButton::Left, gpui_kit::Modifiers::default());
        cx.simulate_mouse_move(at + point(px(60.), px(0.)), Some(gpui_kit::MouseButton::Left), gpui_kit::Modifiers::default());
        cx.simulate_mouse_up(at + point(px(60.), px(0.)), gpui_kit::MouseButton::Left, gpui_kit::Modifiers::default());
        frame(cx);
        assert!(!composer_focused(&chat, cx), "a drag is a selection");
        cx.simulate_click(at, gpui_kit::Modifiers::default());
        frame(cx);
        assert!(composer_focused(&chat, cx));
    }

    #[test]
    fn a_press_on_the_message_box_padding_gives_the_box_the_keyboard() {
        let mut app = TestAppContext::single();
        let (chat, cx) = chat_window(&mut app);
        cx.update(|window, cx| {
            let pane = chat.read(cx).focus.clone();
            window.focus(&pane, cx);
        });
        frame(cx);
        assert!(!composer_focused(&chat, cx), "control: the pane has the keyboard");
        let edge = cx.debug_bounds("chat-composer-box").expect("the box is drawn");
        let at = point(edge.origin.x + px(4.), edge.center().y);
        let mods = gpui_kit::Modifiers::default();

        cx.simulate_mouse_down(at, MouseButton::Left, mods);
        frame(cx);
        assert!(composer_focused(&chat, cx), "the press itself moves the keyboard, before any click");
        cx.simulate_mouse_up(at, MouseButton::Left, mods);
        frame(cx);
        assert!(composer_focused(&chat, cx));

        cx.simulate_mouse_down(at, MouseButton::Left, mods);
        frame(cx);
        assert!(composer_focused(&chat, cx), "a second press keeps it there");
        cx.simulate_mouse_up(at, MouseButton::Left, mods);
    }

    #[test]
    fn jumping_to_the_latest_message_gives_the_box_the_keyboard() {
        let mut app = TestAppContext::single();
        let (chat, cx) = chat_window(&mut app);
        cx.update(|window, cx| chat.update(cx, |chat, cx| chat.jump_to_latest(window, cx)));
        assert!(composer_focused(&chat, cx));
    }

    fn focus_pane(chat: &Entity<ChatView>, cx: &mut gpui_test::VisualTestContext) {
        cx.update(|window, cx| {
            let pane = chat.read(cx).focus.clone();
            window.focus(&pane, cx);
        });
        frame(cx);
        assert!(!composer_focused(chat, cx), "control: the pane has the keyboard, not the box");
    }

    fn has_selection(cx: &mut gpui_test::VisualTestContext) -> bool {
        cx.update(gpui_kit::base::TextSelection::has_selection)
    }

    /// A little way into the first line of the first row's words, inside the column's side padding.
    fn on_words(cx: &mut gpui_test::VisualTestContext) -> Point<Pixels> {
        let row = cx.debug_bounds("chat-row-0").expect("the message is drawn");
        row.origin + point(px(transcript::CHAT_SIDE_PADDING + 20.), px(10.))
    }

    #[test]
    fn a_plain_click_on_prose_gives_the_box_the_keyboard_and_a_drag_or_shift_click_does_not() {
        let mut app = TestAppContext::single();
        let (chat, cx) = rooted_chat_window(&mut app);
        let said = serde_json::json!({ "type": "assistant", "uuid": "a-prose", "message": { "role": "assistant", "content": [{ "type": "text", "text": "The wombat walked the whole length of the garden and back again before it slept under the shed." }] }, "parent_tool_use_id": null });
        chat.update(cx, |chat, cx| {
            chat.model.ingest_durable_line(&said);
            chat.after_model_change(cx);
        });
        frame(cx);
        frame(cx);
        let at = on_words(cx);
        let mods = gpui_kit::Modifiers::default();

        focus_pane(&chat, cx);
        cx.simulate_click(at, mods);
        frame(cx);
        assert!(composer_focused(&chat, cx), "a click on the words puts the caret in the box");

        cx.simulate_mouse_down(at, MouseButton::Left, mods);
        cx.simulate_mouse_move(at + point(px(80.), px(0.)), Some(MouseButton::Left), mods);
        cx.simulate_mouse_up(at + point(px(80.), px(0.)), MouseButton::Left, mods);
        frame(cx);
        assert!(has_selection(cx), "control: the drag selected words");
        assert!(!composer_focused(&chat, cx), "a drag is a selection, not a click");

        cx.simulate_click(at + point(px(120.), px(0.)), gpui_kit::Modifiers { shift: true, ..Default::default() });
        frame(cx);
        assert!(has_selection(cx), "control: a shift-click extends the selection");
        assert!(!composer_focused(&chat, cx), "the end of selecting text leaves the box alone");

        cx.simulate_click(at, mods);
        frame(cx);
        assert!(!has_selection(cx), "control: a plain click lets the selection go");
        assert!(composer_focused(&chat, cx), "and gives the box the caret");
    }

    #[test]
    fn a_click_on_the_pane_outside_the_conversation_gives_the_box_the_keyboard_until_the_session_ends() {
        let mut app = TestAppContext::single();
        let (chat, cx) = chat_window(&mut app);
        let edge = cx.debug_bounds("chat-composer-box").expect("the box is drawn");
        let rows = cx.debug_bounds("chat-rows").expect("the conversation is drawn");
        let at = point(edge.center().x, edge.bottom() + px(4.));
        assert!(!edge.contains(&at) && !rows.contains(&at), "control: the click lands under the box, outside the conversation");
        let mods = gpui_kit::Modifiers::default();

        focus_pane(&chat, cx);
        cx.simulate_click(at, mods);
        frame(cx);
        assert!(composer_focused(&chat, cx));

        chat.update(cx, |chat, cx| {
            chat.model.exited(None);
            cx.notify();
        });
        frame(cx);
        focus_pane(&chat, cx);
        cx.simulate_click(at, mods);
        frame(cx);
        assert!(!composer_focused(&chat, cx), "an ended session takes no message");
    }

    #[test]
    fn a_click_into_the_find_box_or_a_question_cards_box_keeps_the_caret_there() {
        let mut app = TestAppContext::single();
        let (chat, cx) = chat_window(&mut app);
        let find_focused = |cx: &mut gpui_test::VisualTestContext| cx.update(|window, cx| chat.read(cx).find.input.read(cx).focus_handle(cx).is_focused(window));

        cx.update(|window, cx| chat.update(cx, |chat, cx| chat.open_find(window, cx)));
        frame(cx);
        cx.update(|window, cx| chat.update(cx, |chat, cx| chat.focus_composer(window, cx)));
        frame(cx);
        assert!(composer_focused(&chat, cx), "control: the box has the caret");
        click(cx, "chat-find-box");
        assert!(find_focused(cx), "a click into the find box puts the caret there");
        assert!(!composer_focused(&chat, cx));
        cx.update(|window, cx| chat.update(cx, |chat, cx| chat.close_find(window, cx)));
        frame(cx);

        chat.update(cx, |chat, cx| chat.ask_question("q-r1", "q-t1", cx));
        frame(cx);
        let other = chat.read_with(cx, |chat, _| chat.question_box("q-t1")).expect("the card has a box to type in");
        assert!(composer_focused(&chat, cx), "control: the box has the caret");
        click(cx, "chat-ask-other-q-t1-0");
        assert!(cx.update(|window, cx| other.read(cx).focus_handle(cx).is_focused(window)), "a click into the card's box puts the caret there");
        assert!(!composer_focused(&chat, cx));
    }

    #[test]
    fn a_click_on_a_fold_leaves_the_caret_where_it_was() {
        let mut app = TestAppContext::single();
        let (chat, cx) = chat_window(&mut app);
        let call = serde_json::json!({ "type": "assistant", "message": { "role": "assistant", "content": [{ "type": "tool_use", "id": "f1", "name": "Bash", "input": { "command": "ls" } }] }, "parent_tool_use_id": null });
        let result = serde_json::json!({ "type": "user", "message": { "role": "user", "content": [{ "type": "tool_result", "tool_use_id": "f1", "content": "a.txt", "is_error": false }] }, "parent_tool_use_id": null });
        chat.update(cx, |chat, cx| {
            chat.model.ingest_durable_line(&call);
            chat.model.ingest_durable_line(&result);
            chat.after_model_change(cx);
        });
        frame(cx);
        let folds = |cx: &mut gpui_test::VisualTestContext| chat.read_with(cx, |chat, _| (chat.expanded.clone(), chat.collapsed.clone()));

        cx.update(|window, cx| chat.update(cx, |chat, cx| chat.focus_composer(window, cx)));
        frame(cx);
        let before = folds(cx);
        click(cx, "chat-tool-f1");
        assert_ne!(folds(cx), before, "control: the click opened the call");
        assert!(composer_focused(&chat, cx), "the caret stays in the box");

        focus_pane(&chat, cx);
        let before = folds(cx);
        click(cx, "chat-tool-f1");
        assert_ne!(folds(cx), before, "control: the click closed it again");
        assert!(!composer_focused(&chat, cx), "a click on a control is the control's, not \"type here\"");
    }

    #[test]
    fn send_and_removing_an_attachment_give_the_box_the_keyboard() {
        let mut app = TestAppContext::single();
        let (chat, cx) = chat_window(&mut app);
        settings_known(&chat, cx);
        let png = {
            let mut out = std::io::Cursor::new(Vec::new());
            image::DynamicImage::new_rgba8(2, 2).write_to(&mut out, image::ImageFormat::Png).unwrap();
            out.into_inner()
        };
        cx.update(|window, cx| chat.update(cx, |chat, cx| chat.focus_composer(window, cx)));
        copy(cx, ClipboardItem { entries: vec![gpui_kit::ClipboardEntry::Image(Image::from_bytes(ImageFormat::Png, png))] });
        cx.simulate_keystrokes("ctrl-v");
        frame(cx);
        let id = chat.read_with(cx, |chat, _| chat.composer.shelf.first().map(|s| s.id)).expect("control: the image is attached");

        focus_pane(&chat, cx);
        let at = cx.debug_bounds(selector(format!("chat-shot-x-{id}"))).expect("the attachment's remove button is drawn");
        cx.simulate_click(at.center(), gpui_kit::Modifiers::default());
        frame(cx);
        assert!(chat.read_with(cx, |chat, _| chat.composer.shelf.is_empty()), "control: the attachment is gone");
        assert!(composer_focused(&chat, cx), "removing it gives the box the caret");

        let sent = host_lines(&chat, cx);
        type_into_box(&chat, cx, "hello");
        focus_pane(&chat, cx);
        click(cx, "chat-send");
        assert_eq!(sent.lock().unwrap().len(), 1, "control: the message went");
        assert!(composer_focused(&chat, cx), "sending gives the box the caret");
    }

    #[test]
    fn a_question_card_waiting_for_its_answer_holds_the_caret_and_a_spent_one_does_not() {
        let mut app = TestAppContext::single();
        let (chat, cx) = chat_window(&mut app);
        chat.update(cx, |chat, cx| chat.ask_question("q-r1", "q-t1", cx));
        frame(cx);
        let other = chat.read_with(cx, |chat, _| chat.question_box("q-t1")).expect("the card has a box to type in");
        let typing = |cx: &mut gpui_test::VisualTestContext| cx.update(|window, cx| chat.read(cx).has_text_input_focused(window, cx));

        cx.update(|window, cx| window.blur(cx));
        assert!(!typing(cx), "control: nothing has the caret");
        cx.update(|window, cx| other.update(cx, |b, cx| b.focus(window, cx)));
        assert!(typing(cx), "the card's box has it");
        assert!(!composer_focused(&chat, cx));

        chat.update(cx, |chat, _| {
            chat.asks.sent.insert("q-r1".into());
        });
        assert!(!typing(cx), "an answered card's box no longer counts");

        cx.update(|window, cx| chat.update(cx, |chat, cx| chat.focus_composer(window, cx)));
        assert!(typing(cx), "the message box does");
    }

    fn long_markdown_body(sections: usize) -> String {
        let mut out = String::new();
        for i in 0..sections {
            out.push_str(&format!(
                "## Section {i}\n\nParagraph {i} compares trend breakouts, position sizing, volatility scaling, and exit rules across multiple market regimes so each block exceeds the 4 KB synchronous parser cutoff.\n\n| Metric | Value | Notes |\n| --- | --- | --- |\n| Sharpe {i} | 1.42 | Net of slippage and fees |\n| Drawdown {i} | 18.4% | Peak to trough |\n\n"
            ));
        }
        assert!(out.len() > 4 * 1024, "control: must exceed GPUI's 4 KB sync-parse threshold");
        out
    }

    fn ingest_assistant_text(chat: &mut ChatView, uuid: &str, text: &str) {
        chat.model.ingest_durable_line(&serde_json::json!({
            "type": "assistant",
            "uuid": uuid,
            "message": { "role": "assistant", "content": [{ "type": "text", "text": text }] },
            "parent_tool_use_id": null
        }));
    }

    fn ingest_user_text(chat: &mut ChatView, uuid: &str, text: &str) {
        chat.model.ingest_durable_line(&serde_json::json!({
            "type": "user",
            "isReplay": true,
            "uuid": uuid,
            "message": { "role": "user", "content": text }
        }));
    }

    fn settle_chat_window(cx: &mut gpui_test::VisualTestContext) {
        cx.run_until_parked();
        let _ = cx.refresh();
        cx.run_until_parked();
        let _ = cx.refresh();
    }

    #[test]
    fn scrolling_up_past_a_long_message_after_returning_to_the_bottom_never_snaps_back_to_bottom() {
        let mut app = TestAppContext::single();
        app.update(gpui_kit::init);
        let (chat, cx) = app.add_window_view(|window, cx| {
            let state = cx.new(|_| AppState::default());
            let sink: AppActionSink = Arc::new(|_| {});
            ChatView::new(state, sink, window, cx)
        });
        cx.simulate_window_resize(cx.window_handle(), size(px(1200.), px(900.)));

        let long_earlier = long_markdown_body(28);
        let long_latest = long_markdown_body(16);
        chat.update(cx, |chat, cx| {
            ingest_assistant_text(chat, "a-long-1", &long_earlier);
            ingest_user_text(chat, "u-last", "How should we evaluate these concrete paths?");
            ingest_assistant_text(chat, "a-long-2", &long_latest);
            chat.after_model_change(cx);
        });
        settle_chat_window(cx);

        // Measure the earlier >4 KB assistant message (list_ix 1) first, then jump to the bottom where
        // the trailing >4 KB assistant message (list_ix 3) fills the viewport so list_ix 1 scrolls off-screen.
        let earlier_list_ix = transcript::item_list_ix(0);
        let user_list_ix = transcript::item_list_ix(1);
        chat.update(cx, |c, cx| {
            c.list.pause_following_tail();
            c.list.scroll_to(gpui_kit::ListOffset { item_ix: earlier_list_ix, offset_in_item: px(0.) });
            cx.notify();
        });
        settle_chat_window(cx);
        cx.update(|window, cx| chat.update(cx, |c, cx| c.jump_to_latest(window, cx)));
        settle_chat_window(cx);

        let initial_max = chat.read_with(cx, |c, _| f32::from(c.list.max_offset_for_scrollbar().y));
        assert!(initial_max > 4000.0, "control: both long messages should contribute to total scroll height (got {initial_max})");
        assert!(chat.read_with(cx, |c, _| c.list.is_following_tail()), "control: starts at bottom");

        let mut entered_earlier_at: Option<f32> = None;
        let mut prev_cur = chat.read_with(cx, |c, _| -f32::from(c.list.scroll_px_offset_for_scrollbar().y));
        for step in 1..=80 {
            cx.simulate_event(ScrollEvent {
                position: point(px(600.), px(450.)),
                delta: ScrollDelta::Lines(point(0., 3.)),
                ..Default::default()
            });
            let _ = cx.refresh();
            let (top_pre, follow_pre, max_pre) = chat.read_with(cx, |c, _| {
                (c.list.logical_scroll_top(), c.list.is_following_tail(), f32::from(c.list.max_offset_for_scrollbar().y))
            });
            cx.run_until_parked();
            let _ = cx.refresh();
            let (top, follow, max_y, cur_y) = chat.read_with(cx, |c, _| {
                (
                    c.list.logical_scroll_top(),
                    c.list.is_following_tail(),
                    f32::from(c.list.max_offset_for_scrollbar().y),
                    -f32::from(c.list.scroll_px_offset_for_scrollbar().y),
                )
            });

            assert!(!follow_pre && !follow, "step {step}: scrolling up snapped back to bottom (pre={top_pre:?}, post={top:?})");
            assert!(
                (max_pre - initial_max).abs() < 2.0 && (max_y - initial_max).abs() < 2.0,
                "step {step}: off-screen >4 KB message collapsed height (initial={initial_max}, pre={max_pre}, post={max_y})"
            );
            assert!(cur_y < prev_cur, "step {step}: scroll offset must move monotonically upward (prev={prev_cur}, cur={cur_y})");
            prev_cur = cur_y;

            if top.item_ix == earlier_list_ix && entered_earlier_at.is_none() {
                entered_earlier_at = Some(f32::from(top.offset_in_item));
            }
            if top.item_ix == earlier_list_ix && f32::from(top.offset_in_item) < 500.0 {
                break;
            }
        }
        let entry_offset = entered_earlier_at.expect("scrolling up past the last user message must enter the earlier assistant message");
        assert!(
            entry_offset > 1500.0,
            "entering a tall message from below must land near its bottom, not skip to its top (offset={entry_offset})"
        );
        assert!(chat.read_with(cx, |c, _| c.list.logical_scroll_top().item_ix < user_list_ix));

        // Scrolling back down through the trailing >4 KB message must also keep its height stable.
        for step in 1..=20 {
            cx.simulate_event(ScrollEvent {
                position: point(px(600.), px(450.)),
                delta: ScrollDelta::Lines(point(0., -3.)),
                ..Default::default()
            });
            settle_chat_window(cx);
            let max_y = chat.read_with(cx, |c, _| f32::from(c.list.max_offset_for_scrollbar().y));
            assert!((max_y - initial_max).abs() < 2.0, "down step {step}: height collapsed (initial={initial_max}, got={max_y})");
        }
    }

    #[test]
    fn scrolling_up_into_an_unvisited_long_message_measures_it_in_overdraw_without_jumping() {
        let mut app = TestAppContext::single();
        app.update(gpui_kit::init);
        let (chat, cx) = app.add_window_view(|window, cx| {
            let state = cx.new(|_| AppState::default());
            let sink: AppActionSink = Arc::new(|_| {});
            ChatView::new(state, sink, window, cx)
        });
        cx.simulate_window_resize(cx.window_handle(), size(px(1200.), px(900.)));

        let long_earlier = long_markdown_body(24);
        let long_latest = long_markdown_body(16);
        chat.update(cx, |chat, cx| {
            ingest_assistant_text(chat, "a-unvisited", &long_earlier);
            for i in 0..20 {
                ingest_user_text(chat, &format!("u-sep-{i}"), &format!("Short separator message {i}"));
            }
            ingest_assistant_text(chat, "a-tail", &long_latest);
            chat.after_model_change(cx);
        });
        settle_chat_window(cx);

        let earlier_key = chat.read_with(cx, |c, _| c.model.items()[0].key);
        let earlier_list_ix = transcript::item_list_ix(0);
        assert!(
            !chat.read_with(cx, |c, _| c.markdown.contains_key(&earlier_key)),
            "control: earlier >4 KB message starts off-screen and unparsed"
        );

        let mut entered_at: Option<f32> = None;
        for step in 1..=140 {
            cx.simulate_event(ScrollEvent {
                position: point(px(600.), px(450.)),
                delta: ScrollDelta::Lines(point(0., 3.)),
                ..Default::default()
            });
            settle_chat_window(cx);
            let (top, follow) = chat.read_with(cx, |c, _| (c.list.logical_scroll_top(), c.list.is_following_tail()));
            assert!(!follow, "step {step}: scrolling up snapped to bottom");
            if top.item_ix == earlier_list_ix {
                entered_at = Some(f32::from(top.offset_in_item));
                break;
            }
        }
        let entry_offset = entered_at.expect("must reach the earlier long message");
        assert!(
            entry_offset > 1500.0,
            "overdraw readiness must measure the unvisited >4 KB message before entry so scrolling lands near its bottom (offset={entry_offset})"
        );
    }

    #[test]
    fn fast_scroll_into_unready_long_message_preserves_anchor_without_snapping_to_bottom() {
        let mut app = TestAppContext::single();
        app.update(gpui_kit::init);
        let (chat, cx) = app.add_window_view(|window, cx| {
            let state = cx.new(|_| AppState::default());
            let sink: AppActionSink = Arc::new(|_| {});
            ChatView::new(state, sink, window, cx)
        });
        cx.simulate_window_resize(cx.window_handle(), size(px(1200.), px(900.)));

        let long_earlier = long_markdown_body(24);
        let long_latest = long_markdown_body(16);
        chat.update(cx, |chat, cx| {
            ingest_assistant_text(chat, "a-fast-1", &long_earlier);
            for i in 0..20 {
                ingest_user_text(chat, &format!("u-fast-{i}"), &format!("Separator {i}"));
            }
            ingest_assistant_text(chat, "a-fast-2", &long_latest);
            chat.after_model_change(cx);
        });
        settle_chat_window(cx);

        let earlier_key = chat.read_with(cx, |c, _| c.model.items()[0].key);
        let earlier_list_ix = transcript::item_list_ix(0);
        assert!(
            !chat.read_with(cx, |c, _| c.markdown.contains_key(&earlier_key)),
            "control: target >4 KB message starts unparsed"
        );
        // Jump straight onto the unparsed >4 KB item and render ONE frame before background parsing settles.
        chat.update(cx, |c, cx| {
            c.list.pause_following_tail();
            c.list.scroll_to(gpui_kit::ListOffset { item_ix: earlier_list_ix, offset_in_item: px(0.) });
            cx.notify();
        });
        let _ = cx.refresh();
        assert!(
            !chat.read_with(cx, |c, _| c.list.is_following_tail()),
            "an unready >4 KB row must stay provisional and never snap to bottom"
        );
        assert_eq!(chat.read_with(cx, |c, _| c.list.logical_scroll_top().item_ix), earlier_list_ix);

        settle_chat_window(cx);
        assert!(!chat.read_with(cx, |c, _| c.list.is_following_tail()));
        assert_eq!(chat.read_with(cx, |c, _| c.list.logical_scroll_top().item_ix), earlier_list_ix);
        assert!(chat.read_with(cx, |c, _| f32::from(c.list.max_offset_for_scrollbar().y)) > 4000.0);
    }

    #[test]
    fn markdown_cache_prunes_on_reset_and_removed_rows() {
        let mut app = TestAppContext::single();
        app.update(gpui_kit::init);
        let (chat, cx) = app.add_window_view(|window, cx| {
            let state = cx.new(|_| AppState::default());
            let sink: AppActionSink = Arc::new(|_| {});
            ChatView::new(state, sink, window, cx)
        });
        cx.simulate_window_resize(cx.window_handle(), size(px(1200.), px(900.)));

        chat.update(cx, |chat, cx| {
            ingest_assistant_text(chat, "a-keep", "First message");
            ingest_assistant_text(chat, "a-drop", "Second message");
            chat.after_model_change(cx);
        });
        settle_chat_window(cx);
        assert_eq!(chat.read_with(cx, |c, _| c.markdown.len()), 2);

        chat.update(cx, |chat, cx| {
            chat.started_over();
            chat.model.reset();
            chat.after_model_change(cx);
        });
        assert!(chat.read_with(cx, |c, _| c.markdown.is_empty()), "starting over drops cached markdown states");
    }

    #[test]
    fn shift_enter_adds_newline_in_composer_and_plain_enter_submits() {
        let mut app = TestAppContext::single();
        let (chat, cx) = chat_window(&mut app);
        let sent = host_lines(&chat, cx);
        cx.update(|window, cx| chat.update(cx, |chat, cx| chat.focus_composer(window, cx)));
        frame(cx);

        cx.simulate_input("first");
        cx.simulate_keystrokes("shift-enter");
        cx.simulate_input("second");
        frame(cx);

        assert!(sent.lock().unwrap().is_empty(), "Shift+Enter must add a newline rather than submit");
        let text = chat.read_with(cx, |c, cx| c.composer.input.read(cx).value().to_string());
        assert_eq!(text, "first\nsecond");

        cx.simulate_keystrokes("enter");
        frame(cx);

        let lines = sent.lock().unwrap().clone();
        assert_eq!(lines.len(), 1, "plain Enter submits the multi-line message");
        let outer: serde_json::Value = serde_json::from_str(&lines[0]).expect("valid outer JSON");
        let inner: serde_json::Value = serde_json::from_str(outer["data"].as_str().unwrap()).expect("valid inner JSON");
        assert_eq!(inner["message"]["content"].as_str(), Some("first\nsecond"));
        let after = chat.read_with(cx, |c, cx| c.composer.input.read(cx).value().to_string());
        assert!(after.is_empty(), "composer clears after submit");
    }

    #[test]
    fn clicking_a_chat_link_opens_it_even_with_pointer_jitter_while_a_real_drag_still_selects() {
        let mut app = TestAppContext::single();
        app.update(gpui_kit::init);
        let (sink, sent) = recording_sink();
        let (root, cx) = app.add_window_view(|window, cx| {
            let saved = sd_protocol::Settings { chat_zoom: 1.1, chat_column_width: Some(1728.0), ..Default::default() };
            let state = cx.new(|_| AppState::new(saved));
            let chat = cx.new(|cx| ChatView::new(state, sink, window, cx));
            gpui_kit::base::Root::new(chat, window, cx)
        });
        cx.simulate_window_resize(cx.window_handle(), size(px(1920.), px(1080.)));
        let chat = root.read_with(cx, |r, _| r.view().clone().downcast::<ChatView>().unwrap());
        chat.update(cx, |chat, cx| {
            ingest_assistant_text(chat, "a-link-1", "[Example link](https://example.com/md)");
            ingest_assistant_text(chat, "a-link-2", "https://example.com/bare");
            ingest_assistant_text(chat, "a-link-3", "- [`foo.rs`](file:///C:/foo.rs) and [#123](https://github.com/jeremywho/SessionDeck/pull/1)");
            chat.after_model_change(cx);
        });
        settle_chat_window(cx);
        cx.update(|window, cx| chat.update(cx, |chat, cx| chat.focus_composer(window, cx)));
        frame(cx);

        let mods = gpui_kit::Modifiers::default();
        for (ix, row_sel, expected_url) in [
            (0, "chat-row-0", "https://example.com/md"),
            (1, "chat-row-1", "https://example.com/bare"),
            (2, "chat-row-2", "file:///C:/foo.rs"),
        ] {
            let bounds = cx.debug_bounds(row_sel).unwrap_or_else(|| panic!("row {ix} drawn"));
            let click_pt = (20..220)
                .step_by(8)
                .find_map(|dx| {
                    let pt = point(bounds.left() + px(dx as f32), bounds.center().y);
                    sent.lock().unwrap().clear();
                    cx.simulate_mouse_down(pt, MouseButton::Left, mods);
                    cx.simulate_mouse_up(pt, MouseButton::Left, mods);
                    (!sent.lock().unwrap().is_empty()).then_some(pt)
                })
                .unwrap_or_else(|| panic!("row {ix} link hit not found"));

            // Hover + pointer jitter within 4px slop (with frames painted mid-click) must still open the link.
            for (dx, dy) in [(0.5_f32, 0.0_f32), (1.0, 0.0), (2.0, 1.5), (3.0, 2.0)] {
                sent.lock().unwrap().clear();
                cx.simulate_mouse_move(click_pt, None, mods);
                frame(cx);
                cx.simulate_mouse_down(click_pt, MouseButton::Left, mods);
                frame(cx);
                let jitter = point(click_pt.x + px(dx), click_pt.y + px(dy));
                cx.simulate_mouse_move(jitter, Some(MouseButton::Left), mods);
                frame(cx);
                cx.simulate_mouse_up(jitter, MouseButton::Left, mods);
                assert_eq!(
                    *sent.lock().unwrap(),
                    vec![AppCommand::OpenLink(expected_url.to_string())],
                    "row {ix} click with ({dx}, {dy}) px jitter must open {expected_url}"
                );
            }

            // Right-clicking a link must not open it.
            sent.lock().unwrap().clear();
            cx.simulate_mouse_down(click_pt, MouseButton::Right, mods);
            cx.simulate_mouse_up(click_pt, MouseButton::Right, mods);
            assert!(sent.lock().unwrap().is_empty(), "right-clicking a link must not open it");
        }

        // A genuine drag past the 4px slop selects text and must NOT open the link.
        let bounds = cx.debug_bounds("chat-row-0").unwrap();
        let start = point(bounds.left() + px(34.), bounds.center().y);
        let end = point(start.x + px(60.), start.y);
        sent.lock().unwrap().clear();
        cx.simulate_mouse_down(start, MouseButton::Left, mods);
        frame(cx);
        cx.simulate_mouse_move(point(start.x + px(2.), start.y), Some(MouseButton::Left), mods);
        frame(cx);
        cx.simulate_mouse_move(end, Some(MouseButton::Left), mods);
        frame(cx);
        cx.simulate_mouse_up(end, MouseButton::Left, mods);
        frame(cx);
        assert!(sent.lock().unwrap().is_empty(), "dragging to select across a link must not open it");
        let selected = cx.update(gpui_kit::base::TextSelection::selected_text);
        assert!(!selected.trim().is_empty(), "dragging past click slop must still select link text");
    }

    #[test]
    fn long_question_answers_and_option_labels_wrap_inside_the_card() {
        let mut app = TestAppContext::single();
        let (_sent, _state, chat, cx) = wide_chat(&mut app, sd_protocol::Settings::default());
        let long_answer = "(Recommended) Unblocked holdout + 16 middle-tier + tr-ble-web inspect.rs splits + LOC ratchet, \
            (Recommended) Clean up broken tr-cert CI/coverage ghost workflow refs, \
            (Recommended) Panic/expect/stderr lockdown + indexing_slicing on wire/packet decoders + expect reasons, \
            (Recommended) Workspace dependency consolidation + unused-dep audit + large_futures";
        let long_option = "(Recommended) Unblocked holdout + 16 middle-tier + tr-ble-web inspect.rs splits + LOC ratchet \
            with extra detail that spans well beyond the reading column width so it must wrap cleanly inside the option box";
        chat.update(cx, |chat, cx| {
            chat.model.ingest_durable_line(&serde_json::json!({
                "type": "control_request",
                "request_id": "ask-wrap-r1",
                "request": {
                    "subtype": "can_use_tool",
                    "tool_name": "AskUserQuestion",
                    "tool_use_id": "ask-wrap-t1",
                    "input": {
                        "questions": [{
                            "question": "Which tracks should we execute in this next series of waves?",
                            "multiSelect": true,
                            "options": [{ "label": "Track A" }]
                        }]
                    }
                }
            }));
            chat.model.ingest_durable_line(&serde_json::json!({
                "type": "control_response",
                "response": {
                    "subtype": "success",
                    "request_id": "ask-wrap-r1",
                    "response": {
                        "behavior": "allow",
                        "updatedInput": {
                            "answers": {
                                "Which tracks should we execute in this next series of waves?": long_answer
                            }
                        }
                    }
                }
            }));
            chat.model.ingest_durable_line(&serde_json::json!({
                "type": "control_request",
                "request_id": "ask-wrap-r2",
                "request": {
                    "subtype": "can_use_tool",
                    "tool_name": "AskUserQuestion",
                    "tool_use_id": "ask-wrap-t2",
                    "input": {
                        "questions": [{
                            "question": "Pick a wave?",
                            "options": [{ "label": long_option, "description": "Short detail" }]
                        }]
                    }
                }
            }));
            chat.after_model_change(cx);
        });
        frame(cx);

        let answered_card = cx.debug_bounds("chat-ask-ask-wrap-t1").expect("answered card is drawn");
        let answer = cx.debug_bounds("chat-ask-answer-ask-wrap-t1-0").expect("answer line is drawn");
        assert!(
            answer.right() <= answered_card.right() + px(0.5),
            "long answer must wrap inside the card, not overflow right: answer={answer:?} card={answered_card:?}"
        );
        assert!(
            f32::from(answer.size.height) > transcript::CHAT_TEXT_SIZE * transcript::CHAT_LINE_HEIGHT * 2.0,
            "long answer must wrap onto multiple lines: answer={answer:?}"
        );

        let open_card = cx.debug_bounds("chat-ask-ask-wrap-t2").expect("open question card is drawn");
        let option = cx.debug_bounds("chat-ask-option-ask-wrap-t2-0-0").expect("option row is drawn");
        let label = cx.debug_bounds("chat-ask-option-label-ask-wrap-t2-0-0").expect("option label is drawn");
        let rec = cx.debug_bounds("chat-ask-option-rec-ask-wrap-t2-0-0").expect("recommended badge is drawn");
        assert!(
            option.right() <= open_card.right() + px(0.5) && label.right() <= option.right() + px(0.5),
            "long option label must stay inside the option and card: label={label:?} option={option:?} card={open_card:?}"
        );
        assert!(
            f32::from(label.size.height) > transcript::CHAT_TEXT_SIZE * transcript::CHAT_LINE_HEIGHT * 1.5,
            "long option label must wrap onto multiple lines: label={label:?}"
        );
        assert!(
            f32::from(rec.top() - label.top()).abs() <= 6.0,
            "recommended badge stays aligned with line 1 when a label wraps: rec={rec:?} label={label:?}"
        );
    }

    #[test]
    fn a_hibernated_chat_shows_saved_history_and_wakes_only_on_click_or_message() {
        let mut app = TestAppContext::single();
        app.update(gpui_kit::init);
        let (sink, sent) = recording_sink();
        let (state, chat, cx) = {
            let mut state_slot = None;
            let (chat, cx) = app.add_window_view(|window, cx| {
                let state = cx.new(|_| AppState::default());
                state_slot = Some(state.clone());
                let mut chat = ChatView::for_host("h-nap".into(), state, sink, ChatCallbacks::default(), window, cx);
                chat.show_hibernated("s-nap", "Old chat", cx);
                chat
            });
            (state_slot.unwrap(), chat, cx)
        };
        let lines = vec![
            r#"{"type":"user","history":true,"message":{"role":"user","content":[{"type":"text","text":"earlier question"}]}}"#.to_string(),
            r#"{"type":"assistant","history":true,"message":{"role":"assistant","content":[{"type":"text","text":"earlier answer"}]}}"#.to_string(),
        ];
        chat.update(cx, |chat, cx| chat.apply_hibernated_transcript(&lines, cx));
        frame(cx);

        assert!(sent.lock().unwrap().is_empty(), "opening and loading history never wakes the session");
        assert_eq!(chat.read_with(cx, |c, _| c.model.items().len()), 2);
        assert!(cx.debug_bounds("chat-wake").is_some(), "Wake button is drawn above the composer");

        // Clicking Wake dispatches WakeSession { prompt: None }.
        click(cx, "chat-wake");
        assert_eq!(*sent.lock().unwrap(), vec![AppCommand::WakeSession { host_id: "h-nap".into(), prompt: None }]);
        sent.lock().unwrap().clear();

        // /rename in a hibernated chat renames without waking.
        submit_text(&chat, cx, "/rename Better Name");
        assert_eq!(
            *sent.lock().unwrap(),
            vec![AppCommand::RenameHibernatedSession { host_id: "h-nap".into(), name: "Better Name".into() }]
        );
        sent.lock().unwrap().clear();

        // Submitting a message dispatches WakeSession with the prompt and adds a pending user bubble.
        submit_text(&chat, cx, "resume this please");
        assert_eq!(
            *sent.lock().unwrap(),
            vec![AppCommand::WakeSession { host_id: "h-nap".into(), prompt: Some("resume this please".into()) }]
        );
        assert!(
            chat.read_with(cx, |c, _| c.model.items().iter().any(|i| matches!(&i.body, sd_chat_core::model::ItemBody::User(u) if u.text == "resume this please"))),
            "submitted prompt is shown optimistically as a pending user bubble"
        );

        // If the wake fails, the phantom pending user bubble is removed and the typed text is restored to the box.
        state.update(cx, |s, cx| {
            s.apply_inbound(crate::state::DaemonInbound::WakeFailed { host_id: "h-nap".into(), error: "offline".into() });
            cx.notify();
        });
        frame(cx);
        assert!(
            !chat.read_with(cx, |c, _| c.model.items().iter().any(|i| matches!(&i.body, sd_chat_core::model::ItemBody::User(u) if u.text == "resume this please"))),
            "failed wake rolls back the optimistic user bubble"
        );
        assert_eq!(chat.read_with(cx, |c, cx| c.composer.text(cx)), "resume this please", "typed message is restored on wake failure");

        // Once waking is in flight, clicking Wake or submitting again is ignored.
        sent.lock().unwrap().clear();
        state.update(cx, |s, cx| {
            s.handle(AppCommand::WakeSession { host_id: "h-nap".into(), prompt: None });
            cx.notify();
        });
        frame(cx);
        click(cx, "chat-wake");
        submit_text(&chat, cx, "duplicate");
        assert!(sent.lock().unwrap().is_empty());
    }
}
