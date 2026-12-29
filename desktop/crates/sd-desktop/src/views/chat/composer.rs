use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine as _;
use gpui_kit::component::input::{BufferPoint, Escape, IndentInline, InputEvent, MoveDown, MoveUp, Paste, Textarea, TextareaState};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, App, Entity, ExternalPaths, FontWeight, Hsla, Image, ImageFormat, MouseButton, ObjectFit, SharedString, Subscription,
    ScrollHandle, Task, Window, div, img, px, relative, rems,
};
use sd_chat_core::bars::{BarTone, format_goal_meta, goal_status_info, steps_summary};
use sd_chat_core::diff::{DiffSummary, diff_summary, parse_unified_diff};
use sd_chat_core::gist::{StepStatus, model_label, short_model, step_window};
use sd_chat_core::model::{ChatState, Tone};
use sd_chat_core::recall::Recall;
use sd_chat_core::slash::{
    CommandCaps, McpAsk, SessionEntry, SkillsAsk, SlashCommand, SwarmBoardAsk, btw_asked, command_query, filter_sessions,
    match_commands, mcp_asked, offered_commands, rename_asked, skills_asked, skills_note, swarm_board_asked,
};
use sd_chat_core::wire::{Attachment, AttachmentKind, ClientMessage, EFFORTS, Wire, claude_modes};
use serde_json::{Map, Value, json};

use super::blocks::{diff_box, small_button};
use super::transcript::{CHAT_SIDE_PADDING, COMPOSER_BOTTOM_PAD, COMPOSER_TOP_PAD, ago, chat_body};
use super::{ChatView, OwnsPress as _, keep_draft, now_ms};
use crate::state::AppCommand;
use crate::theme::{DeckPalette, chat_mono_font, with_alpha};

pub const MAX_FILE_BYTES: u64 = 20 * 1024 * 1024;
/// The chat host revision that first took PDF documents.
pub const HOST_DOCUMENTS: u32 = 8;
const STEPS_SHOWN: usize = 7;
const GOAL_CLEAR_ARMED: Duration = Duration::from_secs(4);
const BAR_MOST: f32 = 220.0;
/// `chat.css`: the message box's 16 px text at a 1.65 line height.
const LINE_PX: f32 = 26.4;
/// `chat.js`: a reload the host never answers is given up on.
pub(super) const SKILLS_WAIT: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttachKind {
    Image,
    Pdf,
    Audio,
}

impl AttachKind {
    /// What a file is attached as, by its name.
    pub fn for_path(path: &Path) -> Option<Self> {
        let ext = path.extension()?.to_str()?.to_ascii_lowercase();
        match ext.as_str() {
            "pdf" => Some(AttachKind::Pdf),
            "mp3" | "wav" | "m4a" | "ogg" | "flac" | "aac" | "webm" => Some(AttachKind::Audio),
            "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" => Some(AttachKind::Image),
            _ => None,
        }
    }
}

fn audio_mime(path: &Path) -> &'static str {
    match path.extension().and_then(|e| e.to_str()).map(str::to_ascii_lowercase).as_deref() {
        Some("wav") => "audio/wav",
        Some("m4a") => "audio/mp4",
        Some("ogg") => "audio/ogg",
        Some("flac") => "audio/flac",
        Some("aac") => "audio/aac",
        Some("webm") => "audio/webm",
        _ => "audio/mpeg",
    }
}

/// Whether a file may be attached, before it is read: PDFs need a host that takes documents and audio an agent
/// that takes audio, and neither may be empty or over 20 MB. Images are resized on the way, so any size goes.
pub fn validate_attachment(kind: AttachKind, size: u64, host_revision: u32, audio_supported: bool) -> Result<(), String> {
    match kind {
        AttachKind::Image => Ok(()),
        AttachKind::Pdf => {
            if host_revision > 0 && host_revision < HOST_DOCUMENTS {
                Err("Restart this session to attach PDFs: it was started by an older version.".into())
            } else if size == 0 {
                Err("This PDF file is empty".into())
            } else if size > MAX_FILE_BYTES {
                Err("PDF is too large (max 20 MB)".into())
            } else {
                Ok(())
            }
        }
        AttachKind::Audio => {
            if !audio_supported {
                Err("This agent does not take audio.".into())
            } else if size == 0 {
                Err("This audio file is empty".into())
            } else if size > MAX_FILE_BYTES {
                Err("Audio is too large (max 20 MB)".into())
            } else {
                Ok(())
            }
        }
    }
}

fn file_size_label(bytes: u64) -> String {
    if bytes == 0 {
        String::new()
    } else if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{} KB", (bytes / 1024).max(1))
    } else {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    }
}

/// `chat.js` `paintStatus`: what the composer says about the session, the most pressing first. A socket that is down
/// outranks what the model last said, unless the session has ended.
pub(super) fn composer_status(preparing: bool, resuming: bool, reloading: bool, state: ChatState, exit: Option<i64>, connected: bool) -> Option<String> {
    let offline = !connected && state != ChatState::Ended;
    if preparing {
        Some("Preparing image…".into())
    } else if resuming {
        Some("Resuming…".into())
    } else if reloading {
        Some("Reloading skills…".into())
    } else if offline {
        Some("Reconnecting…".into())
    } else if state == ChatState::Waiting {
        Some("Answer required".into())
    } else if state == ChatState::Ended {
        Some(exit.map_or_else(|| "Session ended".to_string(), |code| format!("Session ended (exit {code})")))
    } else {
        None
    }
}

/// The send button: Stop only while a turn runs and nothing is typed; neither while the session is gone, the socket
/// is down, an image is being prepared or the `/resume` picker is open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct SendState {
    pub stop: bool,
    pub disabled: bool,
}

pub(super) fn send_state(state: ChatState, connected: bool, nothing: bool, preparing: bool, picking: bool) -> SendState {
    let offline = !connected && state != ChatState::Ended;
    let stop = state == ChatState::Busy && nothing && !offline;
    let disabled = state == ChatState::Ended || offline || preparing || picking || (!stop && nothing);
    SendState { stop, disabled }
}

/// Enter on a highlighted command runs it when that is all there is to it: typed in full, runnable bare, taking no
/// argument, or the picker `/resume` opens. Otherwise it is completed for its argument.
pub(super) fn slash_runs(cmd: &SlashCommand, typed: &str) -> bool {
    typed.trim() == format!("/{}", cmd.name) || cmd.bare || cmd.hint.is_empty() || cmd.name == "resume"
}

/// `chat.js` `paintPickers`: the model, effort and mode pickers show once the host has listed its models and said
/// what is in force, until the session ends; each is hidden while its own value is unknown.
pub(super) fn picker_visible(settings_known: bool, ended: bool, models: usize, value: &str) -> bool {
    settings_known && !ended && models > 0 && !value.is_empty()
}

/// The turn-diff bar's heading.
pub(super) fn diff_bar_title(s: &DiffSummary) -> String {
    format!("Turn diff · {} {} (+{} -{})", s.files, if s.files == 1 { "file" } else { "files" }, s.added, s.removed)
}

/// A picker's rows, with what is in force added last when the list does not offer it, so the picker always says
/// what it is set to.
pub(super) fn with_current(mut rows: Vec<PickerRow>, current: &str) -> Vec<PickerRow> {
    if !current.is_empty() && !rows.iter().any(|r| r.value == current) {
        rows.push(PickerRow { heading: None, value: current.to_string(), label: current.to_string(), description: String::new(), on: true });
    }
    rows
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PickerRow {
    pub heading: Option<String>,
    pub value: String,
    pub label: String,
    pub description: String,
    pub on: bool,
}

/// Up and Down in a menu go round.
pub(super) fn step_wrapped(selected: usize, len: usize, down: bool) -> usize {
    if len == 0 {
        0
    } else if down {
        (selected.min(len - 1) + 1) % len
    } else {
        (selected.min(len - 1) + len - 1) % len
    }
}

/// Whether the caret is on the box's first (`up`) or last visual row, so the arrow belongs to recall rather than to
/// moving within a wrapped line. Before the box is laid out its rows are its lines.
pub(super) fn caret_on_edge_row(state: &TextareaState, up: bool) -> bool {
    let text = state.value().to_string();
    let range = state.selected_range();
    if range.start != range.end {
        return false;
    }
    let at = range.start.min(text.len());
    let Some(before) = text.get(..at) else { return false };
    let line = before.matches('\n').count();
    let col = at - before.rfind('\n').map_or(0, |i| i + 1);
    let map = state.display_map();
    let rows = map.display_row_count();
    if rows == 0 {
        return if up { line == 0 } else { line + 1 == text.split('\n').count() };
    }
    let row = map.buffer_pos_to_display_pos(BufferPoint::new(line, col)).row;
    if up { row == 0 } else { row + 1 >= rows }
}

/// What the pane can answer itself, for [`route_submit`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RouteCaps {
    pub host_revision: u32,
    pub fork: bool,
    pub cd: bool,
    pub btw: bool,
    pub reload: bool,
    pub swarm_board: bool,
    pub mcp: bool,
    pub has_attachments: bool,
    pub has_pdf: bool,
}

/// Where a submitted message goes. An empty argument is the command asked without one, which gets its usage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubmitRoute {
    Nothing,
    OpenResume,
    Fork,
    Cd(String),
    Btw(String),
    Rename(String),
    Skills(SkillsAsk),
    SwarmBoard(SwarmBoardAsk),
    Mcp(McpAsk),
    PdfNeedsRestart,
    Send,
}

/// `chat.js` `submit`, in its order: anything attached sends the message as it is, past every local command.
pub fn route_submit(message: &str, caps: &RouteCaps) -> SubmitRoute {
    let text = message.trim();
    let taken = caps.has_attachments;
    if text.is_empty() && !taken {
        return SubmitRoute::Nothing;
    }
    if !taken {
        if text == "/resume" && caps.host_revision >= 4 {
            return SubmitRoute::OpenResume;
        }
        if text == "/fork" && caps.fork {
            return SubmitRoute::Fork;
        }
        if caps.cd
            && let Some(rest) = text.strip_prefix("/cd")
            && (rest.is_empty() || rest.starts_with(char::is_whitespace))
        {
            return SubmitRoute::Cd(rest.trim().to_string());
        }
        if caps.btw
            && let Some(q) = btw_asked(text)
        {
            return SubmitRoute::Btw(q);
        }
        if caps.host_revision >= 5
            && let Some(name) = rename_asked(text)
        {
            return SubmitRoute::Rename(name);
        }
        if caps.reload
            && let Some(ask) = skills_asked(text)
        {
            return SubmitRoute::Skills(ask);
        }
        if caps.swarm_board
            && let Some(ask) = swarm_board_asked(text)
        {
            return SubmitRoute::SwarmBoard(ask);
        }
        if caps.mcp
            && let Some(ask) = mcp_asked(text)
        {
            return SubmitRoute::Mcp(ask);
        }
    }
    if caps.has_pdf && caps.host_revision > 0 && caps.host_revision < HOST_DOCUMENTS {
        return SubmitRoute::PdfNeedsRestart;
    }
    SubmitRoute::Send
}

/// The live-socket `mcp` frame an `/mcp` subcommand asks for; `None` for the ones the panel answers.
pub(super) fn mcp_payload(ask: &McpAsk) -> Option<Map<String, Value>> {
    let v = match ask {
        McpAsk::List => json!({ "action": "status" }),
        McpAsk::Toggle { name, disabled } => json!({ "action": "toggle", "name": name, "disabled": disabled }),
        McpAsk::Remove { name } => json!({ "action": "remove", "name": name }),
        McpAsk::AddHttp { scope, name, url } => json!({ "action": "add", "scope": scope, "name": name, "transport": "http", "url": url }),
        McpAsk::AddStdio { scope, name, command, args } => {
            json!({ "action": "add", "scope": scope, "name": name, "transport": "stdio", "command": command, "args": args })
        }
        McpAsk::Open | McpAsk::Usage => return None,
    };
    v.as_object().cloned()
}

pub(super) struct Shot {
    pub id: u64,
    pub kind: AttachKind,
    pub name: String,
    pub size: u64,
    pub preview: Option<Arc<Image>>,
    pub preview_png: Option<Vec<u8>>,
    pub payload: Option<Attachment>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PickerKind {
    Model,
    Effort,
    Mode,
}

pub(super) struct ResumePicker {
    pub request: String,
    pub current: String,
    pub sessions: Option<Vec<SessionEntry>>,
    pub selected: usize,
    pub resuming: Option<String>,
}

#[derive(Default)]
pub(super) struct SlashMenu {
    pub items: Vec<SlashCommand>,
    pub selected: usize,
    /// The message the menu was closed on; it stays closed until the message changes.
    pub closed_for: Option<String>,
}

pub(super) struct Composer {
    pub input: Entity<TextareaState>,
    pub draft_key: String,
    pub pending_text: Option<String>,
    pub shelf: Vec<Shot>,
    pub next_shot: u64,
    pub recall: Recall,
    pub recall_seeded: bool,
    pub slash: SlashMenu,
    pub resume: Option<ResumePicker>,
    pub picker: Option<PickerKind>,
    pub picked_model: String,
    pub skills_request: Option<String>,
    /// Each live `/mcp` subcommand still waiting on its answer, by request, so the answer is said for what was asked.
    pub mcp_requests: HashMap<String, McpAsk>,
    pub max_rows: usize,
    pub diff_open: bool,
    pub goal_open: bool,
    pub goal_clear_armed: Option<Instant>,
    pub steps_dismissed: Option<u64>,
    pub steps_open: bool,
    /// What the goal bar is doing ("Resuming…"), and the goal's status when it began: a new status ends it.
    pub goal_busy: Option<String>,
    /// Background tasks asked to stop from here, whose Stop is spent.
    pub stopping: HashSet<String>,
    pub menu_scroll: ScrollHandle,
    pub tasks: Vec<Task<()>>,
    pub placeholder: String,
}

impl Composer {
    pub fn new(host_id: &str, window: &mut Window, cx: &mut Context<ChatView>) -> (Self, Vec<Subscription>) {
        let input = cx.new(|cx| TextareaState::new(window, cx).auto_grow(1, 12).submit_on_enter(true).placeholder("Message"));
        let sub = cx.subscribe_in(&input, window, |this: &mut ChatView, _, event: &InputEvent, window, cx| match event {
            InputEvent::Change => this.composer_changed(cx),
            InputEvent::PressEnter { shift: false, .. } => this.submit(window, cx),
            _ => {}
        });
        let composer = Self {
            input,
            draft_key: format!("host:{host_id}"),
            pending_text: super::draft_of(&format!("host:{host_id}")),
            shelf: Vec::new(),
            next_shot: 1,
            recall: Recall::new(),
            recall_seeded: false,
            slash: SlashMenu::default(),
            resume: None,
            picker: None,
            picked_model: String::new(),
            skills_request: None,
            mcp_requests: HashMap::new(),
            max_rows: 12,
            diff_open: false,
            goal_open: false,
            goal_clear_armed: None,
            steps_dismissed: None,
            steps_open: true,
            goal_busy: None,
            stopping: HashSet::new(),
            menu_scroll: ScrollHandle::new(),
            tasks: Vec::new(),
            placeholder: "Message".into(),
        };
        (composer, vec![sub])
    }

    /// Work that needs the window, done at the start of a frame: a draft to put back and the box's tallest size.
    pub fn prepare(&mut self, zoom: f32, window: &mut Window, cx: &mut App) {
        if let Some(text) = self.pending_text.take() {
            self.input.update(cx, |s, cx| {
                if s.value().is_empty() {
                    s.set_value(text, window, cx);
                }
            });
        }
        let rows = ((f32::from(window.viewport_size().height) * 0.4) / (LINE_PX * zoom)).floor().max(3.0) as usize;
        if rows != self.max_rows {
            self.max_rows = rows;
            self.input.update(cx, |s, cx| s.set_auto_grow(1, rows, cx));
        }
    }

    pub(super) fn text(&self, cx: &App) -> String {
        self.input.read(cx).value().to_string()
    }
}

fn tone_color(tone: BarTone, p: &DeckPalette) -> Hsla {
    match tone {
        BarTone::Ok => p.chat_green,
        BarTone::Warn => p.chat_amber,
        BarTone::Bad => p.chat_red,
        BarTone::Info | BarTone::Active => p.chat_accent,
        BarTone::Muted => p.chat_fg3,
    }
}

fn pill(id: impl Into<SharedString>, text: impl Into<SharedString>, color: Hsla, p: &DeckPalette) -> gpui_kit::Stateful<gpui_kit::Div> {
    div()
        .id(id.into())
        .px_2()
        .py(px(2.))
        .rounded_full()
        .border_1()
        .border_color(p.chat_line)
        .text_xs()
        .text_color(color)
        .whitespace_nowrap()
        .child(text.into())
}

fn bar_shell(p: &DeckPalette) -> gpui_kit::Div {
    div().w_full().flex().flex_col().gap_1().px_3().py_2().rounded(rems(0.75)).border_1().border_color(p.chat_edge).bg(p.chat_raised)
}

fn bar_close(id: &'static str, p: &DeckPalette) -> gpui_kit::Stateful<gpui_kit::Div> {
    div()
        .id(id)
        .px(rems(0.375))
        .rounded(rems(0.375))
        .text_color(p.chat_fg3)
        .cursor_pointer()
        .owns_press()
        .hover(|s| s.bg(p.chat_tint).text_color(p.chat_fg))
        .child("×")
}

impl ChatView {
    fn route_caps(&self, cx: &App) -> RouteCaps {
        let c = &self.model.catalog;
        let _ = cx;
        RouteCaps {
            host_revision: self.model.stream.host_revision,
            fork: c.fork,
            cd: c.cd,
            btw: c.btw,
            reload: c.reload,
            swarm_board: self.can_swarm_board(),
            mcp: self.can_mcp(),
            has_attachments: self.composer.shelf.iter().any(|s| s.error.is_none()),
            has_pdf: self.composer.shelf.iter().any(|s| s.error.is_none() && s.kind == AttachKind::Pdf),
        }
    }

    fn command_caps(&self) -> CommandCaps {
        let c = &self.model.catalog;
        CommandCaps { reload: c.reload, swarm_board: self.can_swarm_board(), mcp: self.can_mcp(), fork: c.fork, cd: c.cd, btw: c.btw }
    }

    fn offered(&self) -> Vec<SlashCommand> {
        offered_commands(&self.model.catalog.commands, self.model.stream.host_revision, self.command_caps())
    }

    pub(super) fn composer_changed(&mut self, cx: &mut Context<Self>) {
        let text = self.composer.text(cx);
        keep_draft(&self.composer.draft_key, &text);
        if self.composer.resume.is_some() {
            if let Some(r) = self.composer.resume.as_mut() {
                r.selected = 0;
            }
            cx.notify();
            return;
        }
        if self.composer.slash.closed_for.as_deref() != Some(text.as_str()) {
            self.composer.slash.closed_for = None;
        }
        let items: Vec<SlashCommand> = match command_query(&text) {
            Some(q) if self.composer.slash.closed_for.is_none() => {
                let offered = self.offered();
                match_commands(&offered, q).into_iter().cloned().collect()
            }
            _ => Vec::new(),
        };
        if items != self.composer.slash.items {
            self.composer.slash.selected = 0;
        }
        self.composer.slash.items = items;
        cx.notify();
    }

    pub(super) fn set_box(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        let owned = text.to_string();
        let end = owned.len();
        self.composer.input.update(cx, |s, cx| {
            s.set_value(owned, window, cx);
            s.set_selected_range(end..end, cx);
        });
        keep_draft(&self.composer.draft_key, text);
        self.composer.slash.items.clear();
        cx.notify();
    }

    fn seed_recall(&mut self) {
        if !self.composer.recall_seeded {
            self.composer.recall_seeded = true;
            self.composer.recall.seed(self.model.user_texts());
        }
    }

    fn slash_open(&self) -> bool {
        !self.composer.slash.items.is_empty() && self.composer.resume.is_none()
    }

    fn complete_slash(&mut self, run: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(cmd) = self.composer.slash.items.get(self.composer.slash.selected).cloned() else { return };
        let typed = self.composer.text(cx);
        if run && slash_runs(&cmd, &typed) {
            self.set_box(&format!("/{}", cmd.name), window, cx);
            self.submit(window, cx);
        } else {
            self.set_box(&format!("/{} ", cmd.name), window, cx);
            self.composer.slash.closed_for = Some(format!("/{} ", cmd.name));
        }
    }

    fn step_menu(&mut self, down: bool, cx: &mut Context<Self>) -> bool {
        if self.composer.resume.is_some() {
            let len = self.resume_choices(cx).len();
            if let Some(r) = self.composer.resume.as_mut() {
                r.selected = step_wrapped(r.selected, len, down);
                self.composer.menu_scroll.scroll_to_item(r.selected);
            }
        } else if self.slash_open() {
            let n = self.composer.slash.items.len();
            self.composer.slash.selected = step_wrapped(self.composer.slash.selected, n, down);
            self.composer.menu_scroll.scroll_to_item(self.composer.slash.selected);
        } else {
            return false;
        }
        cx.stop_propagation();
        cx.notify();
        true
    }

    fn on_move_up(&mut self, _: &MoveUp, window: &mut Window, cx: &mut Context<Self>) {
        if self.step_menu(false, cx) {
            return;
        }
        let text = self.composer.text(cx);
        if !caret_on_edge_row(self.composer.input.read(cx), true) {
            return;
        }
        self.seed_recall();
        if let Some(older) = self.composer.recall.older(&text).map(str::to_string) {
            self.set_box(&older, window, cx);
            self.composer.slash.closed_for = Some(older);
            cx.stop_propagation();
        }
    }

    fn on_move_down(&mut self, _: &MoveDown, window: &mut Window, cx: &mut Context<Self>) {
        if self.step_menu(true, cx) {
            return;
        }
        if !caret_on_edge_row(self.composer.input.read(cx), false) {
            return;
        }
        if let Some(newer) = self.composer.recall.newer().map(str::to_string) {
            self.set_box(&newer, window, cx);
            self.composer.slash.closed_for = Some(newer);
            cx.stop_propagation();
        }
    }

    fn on_tab(&mut self, _: &IndentInline, window: &mut Window, cx: &mut Context<Self>) {
        if self.slash_open() {
            self.complete_slash(false, window, cx);
            cx.stop_propagation();
        }
    }

    fn on_escape(&mut self, _: &Escape, window: &mut Window, cx: &mut Context<Self>) {
        if self.composer.resume.is_some() {
            self.composer.resume = None;
            self.set_box("", window, cx);
        } else if self.composer.picker.is_some() {
            self.composer.picker = None;
        } else if self.slash_open() {
            self.composer.slash.closed_for = Some(self.composer.text(cx));
            self.composer.slash.items.clear();
        } else if self.find.open {
            self.close_find(window, cx);
        } else if matches!(self.model.state(), ChatState::Busy | ChatState::Waiting) {
            self.send_line(Wire::interrupt());
        } else {
            return;
        }
        cx.stop_propagation();
        cx.notify();
    }

    pub(super) fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.hibernated {
            let text = self.composer.text(cx).trim().to_string();
            if text.is_empty() || self.state.read(cx).is_waking(&self.host_id) {
                return;
            }
            if let Some(new_name) = rename_asked(&text) {
                if new_name.is_empty() {
                    self.note(Tone::Plain, "Give the session a name: /rename <name>", cx);
                } else {
                    self.set_box("", window, cx);
                    (self.sink)(AppCommand::RenameHibernatedSession { host_id: self.host_id.clone(), name: new_name });
                }
                return;
            }
            self.seed_recall();
            self.composer.recall.push(&text);
            let seen = self.state.read(cx).wake_failure_seq(&self.host_id);
            let key = self.model.add_pending_user(&text, Vec::new(), Vec::new(), Vec::new());
            self.pending_wake = Some((key, text.clone(), seen));
            self.set_box("", window, cx);
            self.jump_to_latest(window, cx);
            self.after_model_change(cx);
            (self.sink)(AppCommand::WakeSession { host_id: self.host_id.clone(), prompt: Some(text) });
            return;
        }
        if self.slash_open() {
            self.complete_slash(true, window, cx);
            return;
        }
        if self.composer.resume.is_some() {
            self.choose_resume(cx);
            return;
        }
        let text = self.composer.text(cx).trim().to_string();
        if self.composer.shelf.iter().any(|s| s.error.is_none() && s.payload.is_none()) {
            return;
        }
        let route = route_submit(&text, &self.route_caps(cx));
        if route == SubmitRoute::Nothing {
            return;
        }
        if !text.is_empty() {
            self.seed_recall();
            self.composer.recall.push(&text);
        }
        let usage = |this: &mut ChatView, words: &str, window: &mut Window, cx: &mut Context<ChatView>| {
            this.set_box("", window, cx);
            this.note(Tone::Plain, words, cx);
        };
        match route {
            SubmitRoute::Nothing => {}
            SubmitRoute::OpenResume => self.open_resume(window, cx),
            SubmitRoute::Fork => {
                self.set_box("", window, cx);
                if self.connected {
                    let message = self.model.request_fork(0);
                    self.send(&message);
                    self.after_model_change(cx);
                }
            }
            SubmitRoute::Cd(dir) if dir.is_empty() => usage(self, "Usage: /cd <directory>", window, cx),
            SubmitRoute::Cd(dir) => {
                self.set_box("", window, cx);
                let message = self.model.set_cwd(&dir);
                self.send(&message);
            }
            SubmitRoute::Btw(q) if q.is_empty() => usage(self, "Usage: /btw <question>", window, cx),
            SubmitRoute::Btw(q) => {
                self.set_box("", window, cx);
                let message = self.model.ask_btw(&q);
                self.send(&message);
                cx.notify();
            }
            SubmitRoute::Rename(name) if name.is_empty() => usage(self, "Usage: /rename <name>", window, cx),
            SubmitRoute::Rename(name) => {
                let request = self.model.request_id("n");
                if self.send(&ClientMessage::Rename { request, name }) {
                    self.set_box("", window, cx);
                }
            }
            SubmitRoute::Skills(SkillsAsk::List) => {
                let words = skills_note(&self.model.catalog.agent, &self.model.catalog.commands);
                usage(self, &words, window, cx);
            }
            SubmitRoute::Skills(SkillsAsk::Usage) => usage(self, "Usage: /skills [reload]", window, cx),
            SubmitRoute::Skills(SkillsAsk::Reload) => {
                if self.model.busy() {
                    usage(self, "Finish or stop the current turn before reloading skills.", window, cx);
                } else {
                    let request = self.model.request_id("k");
                    if self.send(&ClientMessage::Commands { request: request.clone() }) {
                        self.composer.skills_request = Some(request.clone());
                        self.set_box("", window, cx);
                        let task = cx.spawn(async move |this, cx| {
                            cx.background_executor().timer(SKILLS_WAIT).await;
                            let _ = this.update(cx, |this, cx| this.skills_timed_out(&request, cx));
                        });
                        self.composer.tasks.push(task);
                    }
                }
            }
            SubmitRoute::SwarmBoard(SwarmBoardAsk::Usage) => usage(self, "Usage: /swarm board [--channel <name>]", window, cx),
            SubmitRoute::SwarmBoard(SwarmBoardAsk::Channel(channel)) => {
                self.set_box("", window, cx);
                (self.callbacks.open_swarm_board)((!channel.is_empty()).then_some(channel));
            }
            SubmitRoute::Mcp(McpAsk::Usage) => usage(
                self,
                "Usage: /mcp [list | enable <name> | disable <name> | remove <name> | add [--workspace] <name> <url|command> [args...]]",
                window,
                cx,
            ),
            SubmitRoute::Mcp(ask) => {
                self.set_box("", window, cx);
                let live = self.model.catalog.mcp && self.model.catalog.agent != "Antigravity";
                match (mcp_payload(&ask), live) {
                    (None, _) => (self.callbacks.open_mcp_panel)(),
                    (Some(payload), true) => {
                        let request = self.model.request_id("m");
                        if self.send(&ClientMessage::Mcp { request: request.clone(), payload }) {
                            self.composer.mcp_requests.insert(request, ask);
                        }
                    }
                    (Some(_), false) => (self.callbacks.run_agy_mcp)(ask),
                }
            }
            SubmitRoute::PdfNeedsRestart => self.note(Tone::Plain, "Restart this session to attach PDFs: it was started by an older version.", cx),
            SubmitRoute::Send => self.send_message(text, window, cx),
        }
    }

    fn send_message(&mut self, text: String, window: &mut Window, cx: &mut Context<Self>) {
        let taken: Vec<usize> = (0..self.composer.shelf.len()).filter(|&i| self.composer.shelf[i].error.is_none()).collect();
        let attachments: Vec<Attachment> = taken.iter().filter_map(|&i| self.composer.shelf[i].payload.clone()).collect();
        if !self.send_line(Wire::user(Wire::content(&text, &attachments))) {
            return;
        }
        let mut images = Vec::new();
        let mut docs = Vec::new();
        let mut audios = Vec::new();
        let shots = std::mem::take(&mut self.composer.shelf);
        for shot in shots.into_iter().filter(|s| s.error.is_none()) {
            match shot.kind {
                AttachKind::Image => {
                    if let Some(png) = shot.preview_png {
                        images.push(self.add_preview(png));
                    }
                }
                AttachKind::Pdf => docs.push(if shot.name.is_empty() { "document.pdf".into() } else { shot.name }),
                AttachKind::Audio => audios.push(if shot.name.is_empty() { "audio".into() } else { shot.name }),
            }
        }
        self.model.add_pending_user(&text, images, docs, audios);
        self.set_box("", window, cx);
        self.jump_to_latest(window, cx);
        self.after_model_change(cx);
    }

    /// The reload asked for has had no answer: it is given up on, and a late answer is still taken as it comes.
    pub(super) fn skills_timed_out(&mut self, request: &str, cx: &mut Context<Self>) {
        if self.composer.skills_request.as_deref() == Some(request) {
            self.composer.skills_request = None;
            self.note(Tone::Error, "Timed out reloading skills.", cx);
        }
    }

    fn interrupt_or_send(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let state = self.send_button(cx);
        if state.disabled {
            return;
        }
        if state.stop {
            self.send_line(Wire::interrupt());
        } else {
            self.submit(window, cx);
        }
    }

    fn preparing(&self) -> bool {
        self.composer.shelf.iter().any(|s| s.error.is_none() && s.payload.is_none())
    }

    pub(super) fn send_button(&self, cx: &App) -> SendState {
        let nothing = self.composer.text(cx).trim().is_empty() && self.composer.shelf.is_empty();
        if self.hibernated {
            let waking = self.state.read(cx).is_waking(&self.host_id);
            return SendState { stop: false, disabled: nothing || waking };
        }
        send_state(self.model.state(), self.connected, nothing, self.preparing(), self.composer.resume.is_some())
    }

    pub(super) fn composer_status_text(&self, cx: &App) -> Option<String> {
        if self.hibernated {
            return Some(if self.state.read(cx).is_waking(&self.host_id) { "Waking…".into() } else { "Hibernated".into() });
        }
        let resuming = self.composer.resume.as_ref().is_some_and(|r| r.resuming.is_some());
        composer_status(self.preparing(), resuming, self.composer.skills_request.is_some(), self.model.state(), self.model.exit_code(), self.connected)
    }

    /// A task asked to stop is forgotten once it has gone.
    pub(super) fn settle_marks(&mut self) {
        let tasks = &self.model.bg_tasks;
        self.composer.stopping.retain(|id| tasks.iter().any(|t| &t.id == id));
    }

    /// Attachments go to a host that has said what is in force (so it takes images) and a session still running.
    pub(super) fn takes_attachments(&self) -> bool {
        !self.hibernated && self.model.host_takes_images() && self.model.state() != ChatState::Ended
    }

    // ---- /resume ----

    fn open_resume(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let request = self.model.request_id("p");
        if !self.send(&ClientMessage::Sessions { request: request.clone() }) {
            return;
        }
        self.composer.resume = Some(ResumePicker { request, current: String::new(), sessions: None, selected: 0, resuming: None });
        self.set_box("", window, cx);
        self.focus_composer(window, cx);
    }

    pub(super) fn got_sessions(&mut self, request: String, current: String, sessions: Vec<SessionEntry>, cx: &mut Context<Self>) {
        if let Some(r) = self.composer.resume.as_mut().filter(|r| r.request == request) {
            r.current = current;
            r.sessions = Some(sessions);
            r.selected = 0;
            cx.notify();
        }
    }

    pub(super) fn got_resumed(&mut self, _request: &str, ok: bool, error: String, cx: &mut Context<Self>) {
        if self.composer.resume.as_ref().is_some_and(|r| r.resuming.is_some()) {
            if ok {
                self.composer.resume = None;
            } else if let Some(r) = self.composer.resume.as_mut() {
                r.resuming = None;
            }
        }
        if !ok {
            self.model.add_note(Tone::Error, if error.is_empty() { "Could not resume that conversation.".to_string() } else { error });
        }
        cx.notify();
    }

    fn resume_choices(&self, cx: &App) -> Vec<SessionEntry> {
        let typed = self.composer.text(cx);
        self.composer
            .resume
            .as_ref()
            .and_then(|r| r.sessions.as_ref())
            .map(|list| filter_sessions(list, &typed).into_iter().cloned().collect())
            .unwrap_or_default()
    }

    fn choose_resume(&mut self, cx: &mut Context<Self>) {
        let choices = self.resume_choices(cx);
        let Some(r) = self.composer.resume.as_ref() else { return };
        if r.resuming.is_some() || choices.is_empty() {
            return;
        }
        let pick = choices[r.selected.min(choices.len() - 1)].clone();
        if pick.id == r.current {
            return;
        }
        let request = self.model.request_id("r");
        if self.send(&ClientMessage::Resume { request, session: pick.id.clone() }) {
            if let Some(r) = self.composer.resume.as_mut() {
                r.resuming = Some(pick.id);
            }
            cx.notify();
        }
    }

    // ---- attachments ----

    fn add_shot(&mut self, kind: AttachKind, name: String, size: u64) -> u64 {
        let id = self.composer.next_shot;
        self.composer.next_shot += 1;
        self.composer.shelf.push(Shot { id, kind, name, size, preview: None, preview_png: None, payload: None, error: None });
        id
    }

    fn shot_ready(&mut self, id: u64, result: Result<(Attachment, Option<Vec<u8>>), String>, cx: &mut Context<Self>) {
        if let Some(shot) = self.composer.shelf.iter_mut().find(|s| s.id == id) {
            match result {
                Ok((payload, png)) => {
                    shot.preview = png.as_ref().map(|b| Arc::new(Image::from_bytes(ImageFormat::Png, b.clone())));
                    shot.preview_png = png;
                    shot.payload = Some(payload);
                }
                Err(e) => shot.error = Some(e),
            }
            cx.notify();
        }
    }

    pub(super) fn prepare_image_bytes(&mut self, name: String, bytes: Vec<u8>, cx: &mut Context<Self>) {
        if !self.takes_attachments() {
            return;
        }
        let size = bytes.len() as u64;
        let id = self.add_shot(AttachKind::Image, name, size);
        let job = cx.background_executor().spawn(async move {
            crate::clipboard::prepare_image_attachment(&bytes).map(|prepared| {
                let attachment = Attachment {
                    kind: Some(AttachmentKind::Image),
                    media_type: prepared.media_type,
                    data: prepared.base64_data,
                    name: String::new(),
                };
                (attachment, Some(prepared.preview_png))
            })
        });
        let task = cx.spawn(async move |this, cx| {
            let result = job.await;
            let _ = this.update(cx, |this, cx| this.shot_ready(id, result, cx));
        });
        self.composer.tasks.push(task);
        cx.notify();
    }

    /// Taken ahead of the box's own paste, which opens the clipboard three times and tries each open once.
    fn on_paste(&mut self, _: &Paste, window: &mut Window, cx: &mut Context<Self>) {
        crate::panic_log::trace_paste(&format!("chat on_paste can_type={}", self.can_type()));
        if !self.can_type() {
            return;
        }
        self.paste_into_composer(window, cx);
        cx.stop_propagation();
    }

    pub(super) fn attach_paths(&mut self, paths: Vec<PathBuf>, cx: &mut Context<Self>) {
        if !self.takes_attachments() {
            return;
        }
        let revision = self.model.stream.host_revision;
        let audio = self.model.catalog.audio;
        let mut refused: Vec<String> = Vec::new();
        for path in paths {
            let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            let Some(kind) = AttachKind::for_path(&path) else {
                refused.push(format!("{name}: not an image, PDF or audio file"));
                continue;
            };
            let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
            if let Err(e) = validate_attachment(kind, size, revision, audio) {
                refused.push(if name.is_empty() { e } else { format!("{name}: {e}") });
                continue;
            }
            if kind == AttachKind::Image {
                let job = cx.background_executor().spawn(async move { std::fs::read(&path).map_err(|e| e.to_string()) });
                let task = cx.spawn(async move |this, cx| {
                    let bytes = job.await;
                    let _ = this.update(cx, |this, cx| match bytes {
                        Ok(bytes) => this.prepare_image_bytes(name, bytes, cx),
                        Err(e) => this.note(Tone::Error, format!("Could not read the image: {e}"), cx),
                    });
                });
                self.composer.tasks.push(task);
                continue;
            }
            let id = self.add_shot(kind, name.clone(), size);
            let job = cx.background_executor().spawn(async move {
                let bytes = std::fs::read(&path).map_err(|e| e.to_string())?;
                if bytes.is_empty() || bytes.len() as u64 > MAX_FILE_BYTES {
                    return Err("The file is empty or over 20 MB".to_string());
                }
                let data = base64::engine::general_purpose::STANDARD.encode(&bytes);
                let (attach, media) = match kind {
                    AttachKind::Pdf => (AttachmentKind::Document, "application/pdf"),
                    _ => (AttachmentKind::Audio, audio_mime(&path)),
                };
                Ok((Attachment { kind: Some(attach), media_type: media.to_string(), data, name }, None))
            });
            let task = cx.spawn(async move |this, cx| {
                let result = job.await;
                let _ = this.update(cx, |this, cx| this.shot_ready(id, result, cx));
            });
            self.composer.tasks.push(task);
        }
        self.composer.tasks.retain(|t| !t.is_ready());
        if !refused.is_empty() {
            self.note(Tone::Plain, refused.join("\n"), cx);
        }
        cx.notify();
    }

    fn pick_files(&mut self, cx: &mut Context<Self>) {
        if !self.takes_attachments() {
            return;
        }
        let mut kinds = vec!["png", "jpg", "jpeg", "gif", "webp", "bmp", "pdf"];
        if self.model.catalog.audio {
            kinds.extend(["mp3", "wav", "m4a", "ogg", "flac", "aac", "webm"]);
        }
        let dialog = rfd::AsyncFileDialog::new().set_title("Attach files").add_filter("Images, PDFs and audio", &kinds);
        let task = cx.spawn(async move |this, cx| {
            if let Some(files) = dialog.pick_files().await {
                let paths: Vec<PathBuf> = files.iter().map(|f| f.path().to_path_buf()).collect();
                let _ = this.update(cx, |this, cx| this.attach_paths(paths, cx));
            }
        });
        self.composer.tasks.push(task);
    }

    // ---- drawing ----

    pub(super) fn render_drop_overlay(&self, p: &DeckPalette, _cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .absolute()
            .inset_0()
            .p_2()
            .invisible()
            .drag_over::<ExternalPaths>(|style, _, _, _| style.visible())
            .child(
                div()
                    .size_full()
                    .rounded_lg()
                    .border_2()
                    .border_dashed()
                    .border_color(p.chat_accent)
                    .bg(p.chat_tint)
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_color(p.chat_fg)
                    .child("Drop images, PDFs or audio to attach"),
            )
    }

    pub(super) fn render_composer(&mut self, p: &DeckPalette, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let width = self.column();
        let zoom = self.zoom;
        div().w_full().flex().justify_center().child(
            div()
                .w(px(width))
                .max_w_full()
                .px(px(CHAT_SIDE_PADDING * zoom))
                .pt(px(COMPOSER_TOP_PAD * zoom))
                .pb(px(COMPOSER_BOTTOM_PAD * zoom))
                .flex()
                .flex_col()
                .gap_2()
                .children(self.render_bars(p, cx))
                .child(self.render_box(p, window, cx)),
        )
    }

    fn render_bars(&self, p: &DeckPalette, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let mut bars = Vec::new();
        if self.hibernated {
            let waking = self.state.read(cx).is_waking(&self.host_id);
            let sink = self.sink.clone();
            let host_id = self.host_id.clone();
            let words = if waking {
                "Waking session — restoring conversation…"
            } else {
                "Session hibernated (0 MB) — send a message or click Wake to resume."
            };
            bars.push(
                bar_shell(p)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(div().flex_1().min_w_0().truncate().text_xs().text_color(p.chat_fg2).child(words))
                            .child(
                                super::blocks::primary_button("chat-wake", if waking { "Waking…" } else { "Wake" }, p)
                                    .debug_selector(|| "chat-wake".into())
                                    .text_xs()
                                    .py(rems(0.125))
                                    .when(waking, |d| d.opacity(0.45).cursor_default())
                                    .on_click(move |_, _, _| {
                                        if !waking {
                                            sink(AppCommand::WakeSession { host_id: host_id.clone(), prompt: None });
                                        }
                                    }),
                            ),
                    )
                    .into_any_element(),
            );
            return bars;
        }
        if self.model.btw.visible() {
            bars.push(self.render_btw(p, cx));
        }
        if let Some(summary) = diff_summary(&self.model.turn_diff).filter(|_| self.composer.diff_open) {
            let parsed = parse_unified_diff(&self.model.turn_diff);
            bars.push(
                bar_shell(p)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(div().flex_1().min_w_0().truncate().text_xs().text_color(p.chat_fg2).child(diff_bar_title(&summary)))
                            .child(bar_close("diff-close", p).on_click(cx.listener(|this, _, _, cx| {
                                this.composer.diff_open = false;
                                cx.notify();
                            }))),
                    )
                    .child(div().max_h(px(BAR_MOST * self.zoom)).child(diff_box("turn-diff", &parsed.view.lines, parsed.view.truncated, true, p)))
                    .into_any_element(),
            );
        }
        if let Some(steps) = self.render_steps(p, cx) {
            bars.push(steps);
        }
        if let Some(goal) = self.render_goal(p, cx) {
            bars.push(goal);
        }
        if let Some(tasks) = self.render_tasks(p, cx) {
            bars.push(tasks);
        }
        bars
    }

    fn render_btw(&self, p: &DeckPalette, cx: &mut Context<Self>) -> AnyElement {
        let mut list = div().flex().flex_col().gap_2();
        for (i, e) in self.model.btw.entries.iter().enumerate() {
            list = list.child(div().text_xs().font_weight(FontWeight::MEDIUM).text_color(p.chat_fg2).child(format!("/btw {}", e.question)));
            list = if e.error.is_empty() {
                list.child(div().text_sm().child(self.markdown_view(None, format!("btw-{i}-{}", super::blocks::hash_key("q", &e.question)), &e.response, p)))
            } else {
                list.child(div().text_sm().text_color(p.chat_red).child(e.error.clone()))
            };
        }
        if let Some(q) = &self.model.btw.pending {
            list = list
                .child(div().text_xs().font_weight(FontWeight::MEDIUM).text_color(p.chat_fg2).child(format!("/btw {q}")))
                .child(div().text_xs().text_color(p.chat_fg3).child("Thinking…"));
        }
        bar_shell(p)
            .child(
                div()
                    .flex()
                    .items_center()
                    .child(div().flex_1().text_xs().text_color(p.chat_fg3).child("Side questions"))
                    .child(bar_close("btw-dismiss", p).on_click(cx.listener(|this, _, _, cx| {
                        this.model.btw.dismiss();
                        cx.notify();
                    }))),
            )
            .border_color(p.chat_accent)
            .child(div().id("btw-scroll").max_h(px(BAR_MOST * self.zoom)).overflow_y_scroll().child(list))
            .into_any_element()
    }

    fn render_steps(&self, p: &DeckPalette, cx: &mut Context<Self>) -> Option<AnyElement> {
        let summary = steps_summary(self.model.steps(), self.model.busy())?;
        if !summary.visible || self.composer.steps_dismissed == Some(self.model.steps_rev()) {
            return None;
        }
        let steps = self.model.steps()?;
        let items = &steps.items;
        let explanation = steps.explanation.trim().to_string();
        let open = self.composer.steps_open;
        let window = step_window(items, STEPS_SHOWN);
        let mut list = div().flex().flex_col().gap(px(2.));
        if window.earlier_count > 0 {
            list = list.child(div().text_xs().text_color(p.chat_fg3).child(format!("⋮ {} earlier", window.earlier_count)));
        }
        for step in &items[window.start..window.end] {
            let (mark, color) = match step.status {
                StepStatus::Done => ("✓", p.chat_green),
                StepStatus::InProgress => ("▶", p.chat_accent),
                StepStatus::Failed => ("✗", p.chat_red),
                StepStatus::Skipped => ("–", p.chat_fg3),
                StepStatus::Pending => ("○", p.chat_fg3),
            };
            let words = if step.status == StepStatus::InProgress && !step.active_form.is_empty() { &step.active_form } else { &step.title };
            list = list.child(
                div()
                    .flex()
                    .gap_2()
                    .text_xs()
                    .child(div().w(px(12.)).text_color(color).child(mark))
                    .child(div().min_w_0().flex_1().truncate().text_color(if step.status == StepStatus::Done { p.chat_fg3 } else { p.chat_fg2 }).child(words.clone())),
            );
        }
        if window.more_count > 0 {
            list = list.child(div().text_xs().text_color(p.chat_fg3).child(format!("⋮ {} more", window.more_count)));
        }
        let rev = self.model.steps_rev();
        Some(
            bar_shell(p)
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .id("steps-toggle")
                                .flex()
                                .items_center()
                                .gap_2()
                                .min_w_0()
                                .flex_1()
                                .cursor_pointer()
                                .child(div().text_xs().text_color(p.chat_fg3).child(if open { "▾" } else { "▸" }))
                                .child(div().text_xs().font_weight(FontWeight::SEMIBOLD).text_color(tone_color(summary.tone, p)).child(summary.badge.clone()))
                                .child(div().min_w_0().flex_1().truncate().text_xs().text_color(p.chat_fg2).child(summary.headline.clone()))
                                .owns_press()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.composer.steps_open = !this.composer.steps_open;
                                    cx.notify();
                                })),
                        )
                        .child(bar_close("steps-dismiss", p).on_click(cx.listener(move |this, _, _, cx| {
                            this.composer.steps_dismissed = Some(rev);
                            cx.notify();
                        }))),
                )
                .when(open && !explanation.is_empty(), |d| d.child(div().text_xs().text_color(p.chat_fg2).child(explanation)))
                .when(open, |d| d.child(list))
                .into_any_element(),
        )
    }

    fn render_goal(&self, p: &DeckPalette, cx: &mut Context<Self>) -> Option<AnyElement> {
        let goal = self.model.goal.as_ref()?;
        let info = goal_status_info(&goal.status);
        let meta = format_goal_meta(goal);
        let armed = self.composer.goal_clear_armed.is_some_and(|at| at.elapsed() < GOAL_CLEAR_ARMED);
        let open = self.composer.goal_open;
        let busy = self.composer.goal_busy.clone();
        let usable = self.connected && self.model.state() != ChatState::Ended && busy.is_none();
        let mut row = div()
            .flex()
            .items_center()
            .gap_2()
            .child(pill("goal-status", info.label.clone(), tone_color(info.tone, p), p))
            .child(
                div()
                    .id("goal-objective")
                    .min_w_0()
                    .flex_1()
                    .text_xs()
                    .text_color(p.chat_fg2)
                    .cursor_pointer()
                    .when(!open, |d| d.truncate())
                    .child(goal.objective.clone())
                    .owns_press()
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.composer.goal_open = !this.composer.goal_open;
                        cx.notify();
                    })),
            );
        if let Some(words) = &busy {
            row = row.child(div().text_xs().text_color(p.chat_fg3).child(words.clone()));
        }
        if info.can_resume && busy.is_none() {
            row = row.child(
                super::blocks::primary_button("goal-resume", "Resume", p).text_xs().py(rems(0.125)).when(!usable, |d| d.opacity(0.45)).on_click(cx.listener(
                    move |this, _, _, cx| {
                        if this.goal_usable() && this.send_line(Wire::set_goal("active", None)) {
                            this.composer.goal_busy = Some("Resuming…".into());
                            cx.notify();
                        }
                    },
                )),
            );
        }
        if info.can_pause && busy.is_none() {
            row = row.child(small_button("goal-pause", "Pause", p).debug_selector(|| "chat-goal-pause".into()).when(!usable, |d| d.opacity(0.45)).on_click(cx.listener(move |this, _, _, cx| {
                if this.goal_usable() && this.send_line(Wire::set_goal("paused", None)) {
                    this.composer.goal_busy = Some("Pausing…".into());
                    cx.notify();
                }
            })));
        }
        row = row.child(
            small_button("goal-clear", if armed { "Confirm clear" } else { "Clear" }, p)
                .when(armed, |d| d.border_color(p.chat_red).text_color(p.chat_red))
                .when(!usable, |d| d.opacity(0.45))
                .on_click(cx.listener(|this, _, _, cx| {
                    if !this.goal_usable() {
                        return;
                    }
                    let armed = this.composer.goal_clear_armed.is_some_and(|at| at.elapsed() < GOAL_CLEAR_ARMED);
                    if armed {
                        this.composer.goal_clear_armed = None;
                        this.send_line(Wire::clear_goal());
                    } else {
                        this.composer.goal_clear_armed = Some(Instant::now());
                        let task = cx.spawn(async move |this, cx| {
                            cx.background_executor().timer(GOAL_CLEAR_ARMED + Duration::from_millis(20)).await;
                            let _ = this.update(cx, |_, cx| cx.notify());
                        });
                        this.composer.tasks.push(task);
                    }
                    cx.notify();
                })),
        );
        Some(
            bar_shell(p)
                .child(row)
                .when(!meta.is_empty(), |d| d.child(div().text_xs().text_color(p.chat_fg3).child(meta)))
                .into_any_element(),
        )
    }

    /// The goal's buttons answer only on a live socket, a running session, and not while a change is on its way.
    pub(super) fn goal_usable(&self) -> bool {
        self.connected && self.model.state() != ChatState::Ended && self.composer.goal_busy.is_none()
    }

    /// `chat.js`: a change on its way is over at the next goal frame or control answer, whatever the status, and when
    /// the socket drops or the conversation starts over.
    pub(super) fn goal_answered_by(frame: &sd_chat_core::wire::HostFrame) -> bool {
        use sd_chat_core::wire::HostFrame;
        match frame {
            HostFrame::Goal(_) => true,
            HostFrame::Live(line) => line.get("type").and_then(Value::as_str) == Some("control_response"),
            _ => false,
        }
    }

    fn render_tasks(&self, p: &DeckPalette, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.model.bg_tasks.is_empty() {
            return None;
        }
        let mut list = div().flex().flex_col().gap_1();
        for (i, t) in self.model.bg_tasks.iter().enumerate() {
            let badge = if !t.subagent.is_empty() {
                t.subagent.clone()
            } else if !t.kind.is_empty() {
                t.kind.trim_start_matches("local_").to_string()
            } else {
                "task".into()
            };
            let desc = if t.description.is_empty() { t.id.clone() } else { t.description.clone() };
            let tip = format!("{} ({})", t.kind, t.id);
            let (out_id, stop_id) = (t.id.clone(), t.id.clone());
            list = list.child(
                div()
                    .id(SharedString::from(format!("task-{i}")))
                    .flex()
                    .items_center()
                    .gap_2()
                    .text_xs()
                    .child(pill(SharedString::from(format!("task-{i}-kind")), badge, p.chat_accent, p))
                    .child(div().min_w_0().flex_1().truncate().text_color(p.chat_fg2).child(desc))
                    .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
                    .when(t.can_output, |d| {
                        d.child(small_button(SharedString::from(format!("task-{i}-out")), "Output", p).on_click(cx.listener(move |this, _, _, _| {
                            let message = this.model.task_action("output", &out_id);
                            this.send(&message);
                        })))
                    })
                    .child({
                        let spent = self.composer.stopping.contains(&t.id);
                        small_button(SharedString::from(format!("task-{i}-stop")), if spent { "Stopping…" } else { "Stop" }, p)
                            .debug_selector(move || format!("chat-task-stop-{i}"))
                            .when(spent, |d| d.opacity(0.45).cursor_default())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if this.composer.stopping.contains(&stop_id) {
                                    return;
                                }
                                let message = this.model.task_action("stop", &stop_id);
                                if this.send(&message) {
                                    this.composer.stopping.insert(stop_id.clone());
                                    cx.notify();
                                }
                            }))
                    }),
            );
        }
        Some(bar_shell(p).child(div().text_xs().text_color(p.chat_fg3).child("Background tasks")).child(list).into_any_element())
    }

    fn render_shelf(&self, p: &DeckPalette, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.composer.shelf.is_empty() {
            return None;
        }
        let z = self.zoom;
        let mut row = div().flex().flex_wrap().gap_2().pt(px(6. * z));
        for shot in &self.composer.shelf {
            let id = shot.id;
            let remove = div()
                .id(SharedString::from(format!("shot-{id}-x")))
                .debug_selector(move || format!("chat-shot-x-{id}"))
                .absolute()
                .top(px(-6. * z))
                .right(px(-6. * z))
                .size(px(18. * z))
                .rounded_full()
                .flex()
                .items_center()
                .justify_center()
                .bg(p.chat_fg)
                .text_color(p.chat_bg)
                .text_xs()
                .cursor_pointer()
                .hover(|s| s.opacity(0.85))
                .child("×")
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.composer.shelf.retain(|s| s.id != id);
                    cx.notify();
                }));
            let body = match (&shot.preview, shot.kind) {
                (Some(image), AttachKind::Image) => img(image.clone())
                    .id(SharedString::from(format!("shot-{id}-img")))
                    .h(px(64. * z))
                    .max_w(px(160. * z))
                    .rounded(px(8. * z))
                    .object_fit(ObjectFit::Cover)
                    .into_any_element(),
                _ => {
                    let (label, tint) = match shot.kind {
                        AttachKind::Image => ("IMAGE", p.chat_fg3),
                        AttachKind::Pdf => ("PDF", p.chat_red),
                        AttachKind::Audio => ("AUDIO", p.chat_fg3),
                    };
                    let name = if shot.name.is_empty() { "pasted image".to_string() } else { shot.name.clone() };
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .h(px(64. * z))
                        .px_2()
                        .max_w(px(220. * z))
                        .child(
                            div()
                                .debug_selector(move || format!("chat-shot-badge-{id}"))
                                .flex_none()
                                .px(px(6. * z))
                                .py(px(2. * z))
                                .rounded(px(4. * z))
                                .bg(with_alpha(tint, 0.15))
                                .text_color(tint)
                                .text_xs()
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(label),
                        )
                        .child(
                            div()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .child(div().text_xs().truncate().child(name))
                                .child(div().text_xs().text_color(p.chat_fg3).child(file_size_label(shot.size))),
                        )
                        .into_any_element()
                }
            };
            let status = if let Some(e) = &shot.error {
                Some((e.clone(), p.chat_red))
            } else if shot.payload.is_none() {
                Some(("Preparing…".to_string(), p.chat_fg3))
            } else {
                None
            };
            row = row.child(
                div()
                    .relative()
                    .flex()
                    .flex_col()
                    .rounded(px(8. * z))
                    .border_1()
                    .border_color(if shot.error.is_some() { p.chat_red } else { p.chat_edge })
                    .bg(p.chat_raised)
                    .child(body)
                    .when_some(status, |d, (t, c)| d.child(div().px_1().max_w(px(220. * z)).text_xs().text_color(c).child(t)))
                    .child(remove),
            );
        }
        Some(row.into_any_element())
    }

    fn render_menu(&self, p: &DeckPalette, cx: &mut Context<Self>) -> Option<AnyElement> {
        if let Some(r) = &self.composer.resume {
            let choices = self.resume_choices(cx);
            let now = now_ms();
            let mut list = div().id("resume-list").max_h(px(280. * self.zoom)).overflow_y_scroll().track_scroll(&self.composer.menu_scroll).flex().flex_col();
            match &r.sessions {
                None => list = list.child(div().px_3().py_2().text_xs().text_color(p.chat_fg3).child("Loading conversations…")),
                Some(_) if choices.is_empty() => list = list.child(div().px_3().py_2().text_xs().text_color(p.chat_fg3).child("No conversations match")),
                Some(_) => {
                    let selected = r.selected.min(choices.len().saturating_sub(1));
                    for (i, s) in choices.iter().enumerate() {
                        let current = s.id == r.current;
                        let resuming = r.resuming.as_deref() == Some(s.id.as_str());
                        let title = if s.title.is_empty() { s.id.clone() } else { s.title.clone() };
                        list = list.child(
                            div()
                                .id(SharedString::from(format!("resume-{i}")))
                                .flex()
                                .items_center()
                                .gap_2()
                                .px_3()
                                .py_1()
                                .text_sm()
                                .cursor_pointer()
                                .rounded(rems(0.375))
                                .when(i == selected, |d| d.bg(p.chat_tint_strong))
                                .hover(|s| s.bg(p.chat_tint))
                                .child(div().min_w_0().flex_1().truncate().child(title))
                                .when(current, |d| d.child(div().text_xs().text_color(p.chat_fg3).child("open here")))
                                .when(s.live && !current, |d| d.child(div().px_2().rounded_full().border_1().border_color(p.chat_amber).text_xs().text_color(p.chat_amber).child("open in another session")))
                                .when(resuming, |d| d.child(div().text_xs().text_color(p.chat_accent).child("Resuming…")))
                                .child(div().text_xs().text_color(p.chat_fg3).child(if s.at > 0 { ago(s.at, now) } else { String::new() }))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if let Some(r) = this.composer.resume.as_mut() {
                                        r.selected = i;
                                    }
                                    this.choose_resume(cx);
                                })),
                        );
                    }
                }
            }
            return Some(
                self.menu_shell(p)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .px_3()
                            .py_1()
                            .child(div().flex_1().min_w_0().truncate().text_xs().text_color(p.chat_fg3).child("Resume a conversation — type to filter, Enter to open"))
                            .child(super::blocks::plain_button("resume-close", "Close", p).debug_selector(|| "chat-resume-close".into()).text_xs().on_click(cx.listener(|this, _, window, cx| {
                                this.composer.resume = None;
                                this.set_box("", window, cx);
                                this.focus_composer(window, cx);
                                cx.notify();
                            }))),
                    )
                    .child(list)
                    .into_any_element(),
            );
        }
        if !self.slash_open() {
            return None;
        }
        let mut list = div().id("slash-list").max_h(px(280. * self.zoom)).overflow_y_scroll().track_scroll(&self.composer.menu_scroll).flex().flex_col();
        for (i, c) in self.composer.slash.items.iter().enumerate() {
            let selected = i == self.composer.slash.selected;
            list = list.child(
                div()
                    .id(SharedString::from(format!("slash-{i}")))
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_3()
                    .py_1()
                    .cursor_pointer()
                    .rounded(rems(0.375))
                    .when(selected, |d| d.bg(p.chat_tint_strong))
                    .hover(|s| s.bg(p.chat_tint))
                    .child(div().text_sm().font_family(chat_mono_font()).text_color(p.chat_fg).child(format!("/{}", c.name)))
                    .when(!c.hint.is_empty(), |d| d.child(div().text_xs().font_family(chat_mono_font()).text_color(p.chat_fg3).child(c.hint.clone())))
                    .child(div().min_w_0().flex_1().truncate().text_xs().text_color(p.chat_fg2).child(c.description.clone()))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.composer.slash.selected = i;
                        this.complete_slash(true, window, cx);
                    })),
            );
        }
        Some(self.menu_shell(p).child(list).into_any_element())
    }

    fn menu_shell(&self, p: &DeckPalette) -> gpui_kit::Div {
        div()
            .absolute()
            .left_0()
            .right_0()
            .bottom(relative(1.0))
            .mb_1()
            .flex()
            .flex_col()
            .p_1()
            .rounded(rems(0.75))
            .border_1()
            .border_color(p.chat_edge)
            .bg(p.chat_over)
            .shadow_lg()
            .occlude()
    }

    fn render_box(&mut self, p: &DeckPalette, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let ended = self.model.state() == ChatState::Ended;
        let placeholder = if self.hibernated {
            "Session hibernated — send a message to wake…".to_string()
        } else if self.composer.resume.is_some() {
            "Type to filter, Enter to open, Esc to close".to_string()
        } else if self.model.catalog.agent.is_empty() {
            "Message".to_string()
        } else {
            format!("Message {}", self.model.catalog.agent)
        };
        if self.composer.placeholder != placeholder {
            self.composer.placeholder = placeholder.clone();
            self.composer.input.update(cx, |s, cx| s.set_placeholder(placeholder, window, cx));
        }
        let textarea = Textarea::new(&self.composer.input).appearance(false).disabled(ended);
        let focused = self.composer_focused(window, cx) && window.is_window_active();
        let zoom = self.zoom;

        div()
            .debug_selector(|| "chat-composer-box".into())
            .relative()
            .w_full()
            .flex()
            .flex_col()
            .gap_1()
            .pt(px(12. * zoom))
            .pr(px(12. * zoom))
            .pb(px(8. * zoom))
            .pl(px(16. * zoom))
            .rounded(px(16. * zoom))
            .border_1()
            .border_color(if focused { p.chat_accent } else { p.chat_edge })
            .bg(p.input_bg)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    if this.can_type() {
                        if !this.composer_focused(window, cx) {
                            this.focus_composer(window, cx);
                        }
                        window.prevent_default();
                    }
                }),
            )
            .capture_action(cx.listener(Self::on_move_up))
            .capture_action(cx.listener(Self::on_move_down))
            .capture_action(cx.listener(Self::on_tab))
            .capture_action(cx.listener(Self::on_escape))
            .capture_action(cx.listener(Self::on_paste))
            .children(self.render_menu(p, cx))
            .children(self.render_shelf(p, cx))
            .child(chat_body(div(), self.zoom).w_full().child(textarea))
            .child(self.render_controls(p, window, cx))
            .children(self.render_picker(p, cx))
    }

    /// The model's entry, its effort list and the mode list, as the pickers offer them.
    pub(super) fn picker_rows(&self, kind: PickerKind) -> (Vec<PickerRow>, String) {
        let catalog = &self.model.catalog;
        let settings = &self.model.settings;
        let entry = catalog.model_in_force(&settings.model, &self.composer.picked_model);
        match kind {
            PickerKind::Model => {
                let current = entry.map(|m| m.value.clone()).unwrap_or_else(|| settings.model.clone());
                let mut last_group = String::new();
                let mut rows = Vec::new();
                for m in &catalog.models {
                    let label = model_label(&m.value, &m.name);
                    let heading = (label.group != last_group && !label.group.is_empty()).then(|| label.group.clone());
                    last_group = label.group.clone();
                    rows.push(PickerRow { heading, value: m.value.clone(), label: label.label, description: m.description.clone(), on: m.value == current });
                }
                (with_current(rows, &current), current)
            }
            PickerKind::Effort => {
                let efforts: Vec<String> = entry.filter(|m| !m.efforts.is_empty()).map(|m| m.efforts.clone()).unwrap_or_else(|| EFFORTS.iter().map(|e| e.to_string()).collect());
                let rows = efforts.into_iter().map(|e| PickerRow { heading: None, on: e == settings.effort, label: e.clone(), value: e, description: String::new() }).collect();
                (with_current(rows, &settings.effort), settings.effort.clone())
            }
            PickerKind::Mode => {
                let modes = if catalog.modes.is_empty() { claude_modes() } else { catalog.modes.clone() };
                let rows = modes
                    .into_iter()
                    .filter(|m| m.value != "bypassPermissions" || settings.resume == "bypassPermissions" || settings.mode == "bypassPermissions")
                    .map(|m| PickerRow { heading: None, on: m.value == settings.mode, value: m.value, label: m.label, description: String::new() })
                    .collect();
                (with_current(rows, &settings.mode), settings.mode.clone())
            }
        }
    }

    fn picker_shows(&self, kind: PickerKind) -> bool {
        let settings = &self.model.settings;
        let value = match kind {
            PickerKind::Model => &settings.model,
            PickerKind::Effort => &settings.effort,
            PickerKind::Mode => &settings.mode,
        };
        picker_visible(self.model.host_takes_images(), self.model.state() == ChatState::Ended, self.model.catalog.models.len(), value)
    }

    fn render_controls(&self, p: &DeckPalette, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let catalog = &self.model.catalog;
        let settings = &self.model.settings;
        let z = self.zoom;
        let entry = catalog.model_in_force(&settings.model, &self.composer.picked_model);
        let model_text = entry
            .map(|m| short_model(&model_label(&m.value, &m.name).label))
            .or_else(|| (!settings.model.is_empty()).then(|| short_model(&settings.model)))
            .or_else(|| (!self.model.model().is_empty()).then(|| short_model(self.model.model())))
            .unwrap_or_else(|| "Model".into());
        let model_tip = entry.map(|m| m.description.clone()).unwrap_or_default();
        let effort_text = if settings.effort.is_empty() { "Effort".to_string() } else { settings.effort.clone() };
        let modes = if catalog.modes.is_empty() { claude_modes() } else { catalog.modes.clone() };
        let mode_text = modes.iter().find(|m| m.value == settings.mode).map_or_else(|| if settings.mode.is_empty() { "Mode".to_string() } else { settings.mode.clone() }, |m| m.label.clone());
        let can_pick = self.connected && self.model.state() != ChatState::Ended;
        let picker_button = |id: &'static str, text: String, kind: PickerKind, tip: String| {
            div()
                .id(id)
                .debug_selector(move || id.to_string())
                .px(rems(0.5))
                .py(rems(0.25))
                .rounded(rems(0.375))
                .text_size(rems(0.875))
                .text_color(p.chat_fg2)
                .whitespace_nowrap()
                .when(self.composer.picker == Some(kind), |d| d.bg(p.chat_tint))
                .child(format!("{text} ▾"))
                .when(!tip.is_empty(), |d| d.tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx)))
                .when(can_pick, |d| {
                    d.cursor_pointer().hover(|s| s.bg(p.chat_tint).text_color(p.chat_fg)).on_click(cx.listener(move |this, _, _, cx| {
                        this.composer.picker = if this.composer.picker == Some(kind) { None } else { Some(kind) };
                        cx.notify();
                    }))
                })
        };
        let diff = diff_summary(&self.model.turn_diff);
        let queued = self.model.queue_count;
        let send = self.send_button(cx);
        let status = self.composer_status_text(cx);
        let urgent = matches!(status.as_deref(), Some("Answer required" | "Reconnecting…"));
        let show_bg = catalog.bg_tasks && self.connected && self.model.state() == ChatState::Busy;
        let (fill, ink) = if send.stop { (p.chat_tint, p.chat_fg) } else { (p.chat_accent, p.chat_onaccent) };

        div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_1()
            .when(self.takes_attachments(), |d| {
                d.child(
                    div()
                        .id("chat-attach")
                        .debug_selector(|| "chat-attach".into())
                        .size(px(30. * z))
                        .rounded(px(8. * z))
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_color(p.chat_fg2)
                        .cursor_pointer()
                        .hover(|s| s.bg(p.chat_tint).text_color(p.chat_fg))
                        .child("+")
                        .tooltip(|window, cx| Tooltip::new("Attach images, PDFs or audio (or drop them here)").build(window, cx))
                        .on_click(cx.listener(|this, _, _, cx| this.pick_files(cx))),
                )
            })
            .when(self.picker_shows(PickerKind::Model), |d| d.child(picker_button("chat-model", model_text, PickerKind::Model, model_tip)))
            .when(self.picker_shows(PickerKind::Effort), |d| d.child(picker_button("chat-effort", effort_text, PickerKind::Effort, String::new())))
            .when(self.picker_shows(PickerKind::Mode), |d| d.child(picker_button("chat-mode", mode_text, PickerKind::Mode, String::new())))
            .when_some(diff, |d, s| {
                d.child(
                    pill("chat-diff", s.label(), p.chat_fg2, p)
                        .cursor_pointer()
                        .when(self.composer.diff_open, |d| d.bg(p.chat_tint))
                        .hover(|s| s.bg(p.chat_tint))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.composer.diff_open = !this.composer.diff_open;
                            cx.notify();
                        })),
                )
            })
            .when(queued > 0, |d| d.child(pill("chat-queued", format!("{queued} queued"), p.chat_amber, p)))
            .when(show_bg, |d| {
                d.child(
                    pill("chat-bg", "Background", p.chat_fg2, p)
                        .cursor_pointer()
                        .hover(|s| s.bg(p.chat_tint))
                        .tooltip(|window, cx| Tooltip::new("Send the running foreground command or agent to the background").build(window, cx))
                        .on_click(cx.listener(|this, _, _, _| {
                            let message = this.model.task_action("background", "");
                            this.send(&message);
                        })),
                )
            })
            .child(div().flex_1())
            .when_some(status, |d, words| {
                d.child(
                    div()
                        .debug_selector(|| "chat-composer-status".into())
                        .px_1()
                        .text_xs()
                        .whitespace_nowrap()
                        .text_color(if urgent { p.chat_amber } else { p.chat_fg3 })
                        .child(words),
                )
            })
            .child(
                div()
                    .id("chat-send")
                    .debug_selector(|| "chat-send".into())
                    .size(px(34. * z))
                    .rounded(px(8. * z))
                    .flex()
                    .items_center()
                    .justify_center()
                    .bg(fill)
                    .text_color(ink)
                    .when(send.stop, |d| d.border_1().border_color(p.chat_edge))
                    .when(send.disabled, |d| d.opacity(0.45).cursor_default())
                    .when(!send.disabled, |d| d.cursor_pointer().hover(|s| s.opacity(0.9)))
                    .child(if send.stop { "■" } else { "↑" })
                    .tooltip(move |window, cx| Tooltip::new(if send.stop { "Stop (Esc)" } else { "Send (Enter)" }).build(window, cx))
                    .on_mouse_down(MouseButton::Left, |_, window, _| window.prevent_default())
                    .on_click(cx.listener(|this, _, window, cx| this.interrupt_or_send(window, cx))),
            )
    }

    fn render_picker(&self, p: &DeckPalette, cx: &mut Context<Self>) -> Option<AnyElement> {
        let kind = self.composer.picker?;
        let (rows, _) = self.picker_rows(kind);
        let mut list = div().id("picker-list").max_h(px(320. * self.zoom)).overflow_y_scroll().flex().flex_col();
        for (i, row) in rows.into_iter().enumerate() {
            let PickerRow { heading, value, label, description, on } = row;
            if let Some(h) = heading {
                list = list.child(div().px_3().pt_2().pb_1().text_xs().font_weight(FontWeight::MEDIUM).text_color(p.chat_fg3).child(h));
            }
            list = list.child(
                div()
                    .id(SharedString::from(format!("picker-{i}")))
                    .debug_selector(move || format!("chat-picker-{i}"))
                    .flex()
                    .gap_2()
                    .px_3()
                    .py_1()
                    .rounded(rems(0.375))
                    .text_sm()
                    .cursor_pointer()
                    .when(on, |d| d.bg(p.chat_tint_strong))
                    .hover(|s| s.bg(p.chat_tint))
                    .child(div().w(px(12. * self.zoom)).text_color(p.chat_accent).child(if on { "✓" } else { "" }))
                    .child(label)
                    .when(!description.is_empty(), |d| d.tooltip(move |window, cx| Tooltip::new(description.clone()).build(window, cx)))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        let line = match kind {
                            PickerKind::Model => {
                                this.composer.picked_model = value.clone();
                                Wire::set_model(&value)
                            }
                            PickerKind::Effort => Wire::set_effort(&value),
                            PickerKind::Mode => Wire::set_permission_mode(&value),
                        };
                        this.send_line(line);
                        this.composer.picker = None;
                        this.focus_composer(window, cx);
                        cx.notify();
                    })),
            );
        }
        Some(
            self.menu_shell(p)
                .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                    this.composer.picker = None;
                    cx.notify();
                }))
                .child(list)
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn caps() -> RouteCaps {
        RouteCaps { host_revision: 11, fork: true, cd: true, btw: true, reload: true, swarm_board: true, mcp: true, has_attachments: false, has_pdf: false }
    }

    #[test]
    fn local_commands_route_before_anything_is_sent() {
        let c = caps();
        assert_eq!(route_submit("  ", &c), SubmitRoute::Nothing);
        assert_eq!(route_submit("/swarm board", &c), SubmitRoute::SwarmBoard(SwarmBoardAsk::Channel(String::new())));
        assert_eq!(route_submit("/swarm board --channel ops", &c), SubmitRoute::SwarmBoard(SwarmBoardAsk::Channel("ops".into())));
        assert_eq!(route_submit("/mcp", &c), SubmitRoute::Mcp(McpAsk::Open));
        assert_eq!(route_submit("/mcp disable gh", &c), SubmitRoute::Mcp(McpAsk::Toggle { name: "gh".into(), disabled: true }));
        assert_eq!(route_submit("/btw what is this?", &c), SubmitRoute::Btw("what is this?".into()));
        assert_eq!(route_submit("/btw", &c), SubmitRoute::Btw(String::new()));
        assert_eq!(route_submit("/resume", &c), SubmitRoute::OpenResume);
        assert_eq!(route_submit("/fork", &c), SubmitRoute::Fork);
        assert_eq!(route_submit("/cd C:\\src", &c), SubmitRoute::Cd("C:\\src".into()));
        assert_eq!(route_submit("/cdrom", &c), SubmitRoute::Send);
        assert_eq!(route_submit("/rename Bees", &c), SubmitRoute::Rename("Bees".into()));
        assert_eq!(route_submit("/skills reload", &c), SubmitRoute::Skills(SkillsAsk::Reload));
        assert_eq!(route_submit("/compact", &c), SubmitRoute::Send);
        assert_eq!(route_submit("/review", &c), SubmitRoute::Send);
        assert_eq!(route_submit("/swarm plan the work", &c), SubmitRoute::Send);
    }

    #[test]
    fn commands_the_host_or_agent_cannot_answer_go_to_the_agent_as_words() {
        let none = RouteCaps { host_revision: 3, ..Default::default() };
        assert_eq!(route_submit("/swarm board", &none), SubmitRoute::Send);
        assert_eq!(route_submit("/mcp", &none), SubmitRoute::Send);
        assert_eq!(route_submit("/btw hi", &none), SubmitRoute::Send);
        assert_eq!(route_submit("/resume", &none), SubmitRoute::Send);
        assert_eq!(route_submit("/rename x", &RouteCaps { host_revision: 4, ..Default::default() }), SubmitRoute::Send);
    }

    #[test]
    fn anything_attached_sends_the_message_as_it_stands() {
        let c = RouteCaps { has_attachments: true, ..caps() };
        assert_eq!(route_submit("/mcp", &c), SubmitRoute::Send);
        assert_eq!(route_submit("/swarm board", &c), SubmitRoute::Send);
        assert_eq!(route_submit("", &c), SubmitRoute::Send);
        let old = RouteCaps { host_revision: 7, has_attachments: true, has_pdf: true, ..Default::default() };
        assert_eq!(route_submit("read this", &old), SubmitRoute::PdfNeedsRestart);
    }

    #[test]
    fn pdfs_and_audio_are_held_to_twenty_megabytes_and_to_what_the_host_takes() {
        let mb = 1024 * 1024;
        assert!(validate_attachment(AttachKind::Pdf, 20 * mb, 11, false).is_ok());
        assert_eq!(validate_attachment(AttachKind::Pdf, 20 * mb + 1, 11, false), Err("PDF is too large (max 20 MB)".into()));
        assert_eq!(validate_attachment(AttachKind::Pdf, 0, 11, false), Err("This PDF file is empty".into()));
        assert!(validate_attachment(AttachKind::Pdf, 5 * mb, 7, false).unwrap_err().starts_with("Restart this session"));
        assert!(validate_attachment(AttachKind::Pdf, 5 * mb, 0, false).is_ok());
        assert!(validate_attachment(AttachKind::Audio, 5 * mb, 11, true).is_ok());
        assert_eq!(validate_attachment(AttachKind::Audio, 21 * mb, 11, true), Err("Audio is too large (max 20 MB)".into()));
        assert!(validate_attachment(AttachKind::Audio, 5 * mb, 11, false).is_err());
        assert!(validate_attachment(AttachKind::Image, 50 * mb, 1, false).is_ok());
        assert_eq!(AttachKind::for_path(Path::new("a/B.PDF")), Some(AttachKind::Pdf));
        assert_eq!(AttachKind::for_path(Path::new("x.m4a")), Some(AttachKind::Audio));
        assert_eq!(AttachKind::for_path(Path::new("x.jpeg")), Some(AttachKind::Image));
        assert_eq!(AttachKind::for_path(Path::new("x.exe")), None);
    }

    #[test]
    fn the_composer_says_the_most_pressing_thing_first() {
        use ChatState::*;
        assert_eq!(composer_status(true, true, true, Waiting, None, false).as_deref(), Some("Preparing image…"));
        assert_eq!(composer_status(false, true, true, Waiting, None, false).as_deref(), Some("Resuming…"));
        assert_eq!(composer_status(false, false, true, Waiting, None, false).as_deref(), Some("Reloading skills…"));
        assert_eq!(composer_status(false, false, false, Waiting, None, false).as_deref(), Some("Reconnecting…"), "a dropped socket outranks a question");
        assert_eq!(composer_status(false, false, false, Waiting, None, true).as_deref(), Some("Answer required"));
        assert_eq!(composer_status(false, false, false, Ended, Some(3), false).as_deref(), Some("Session ended (exit 3)"), "an ended session is not reconnecting");
        assert_eq!(composer_status(false, false, false, Ended, None, true).as_deref(), Some("Session ended"));
        assert_eq!(composer_status(false, false, false, Busy, None, true), None);
        assert_eq!(composer_status(false, false, false, Idle, None, true), None);
    }

    #[test]
    fn send_stops_only_a_running_turn_with_nothing_typed_and_is_dead_when_it_could_not_send() {
        use ChatState::*;
        let s = |state, connected, nothing, preparing, picking| send_state(state, connected, nothing, preparing, picking);
        assert_eq!(s(Busy, true, true, false, false), SendState { stop: true, disabled: false });
        assert_eq!(s(Busy, true, false, false, false), SendState { stop: false, disabled: false }, "typed words are sent into the turn");
        assert_eq!(s(Waiting, true, true, false, false), SendState { stop: false, disabled: true }, "a question is answered on its card");
        assert_eq!(s(Idle, true, true, false, false), SendState { stop: false, disabled: true });
        assert_eq!(s(Idle, true, false, false, false), SendState { stop: false, disabled: false });
        assert_eq!(s(Busy, false, true, false, false), SendState { stop: false, disabled: true }, "nothing reaches a closed socket");
        assert_eq!(s(Idle, true, false, true, false), SendState { stop: false, disabled: true }, "an image still being prepared");
        assert_eq!(s(Idle, true, false, false, true), SendState { stop: false, disabled: true }, "the /resume picker owns Enter");
        assert_eq!(s(Ended, true, false, false, false), SendState { stop: false, disabled: true });
    }

    #[test]
    fn enter_runs_a_command_that_needs_nothing_more_and_completes_one_that_does() {
        let cmd = |name: &str, hint: &str, bare: bool| SlashCommand { name: name.into(), description: String::new(), hint: hint.into(), bare };
        assert!(slash_runs(&cmd("compact", "", false), "/comp"), "takes no argument");
        assert!(slash_runs(&cmd("model", "<name>", true), "/mo"), "runnable bare");
        assert!(slash_runs(&cmd("rename", "<name>", false), "/rename "), "typed in full");
        assert!(slash_runs(&cmd("resume", "<id>", false), "/res"), "opens the picker");
        assert!(!slash_runs(&cmd("rename", "<name>", false), "/ren"), "wants its argument");
    }

    #[test]
    fn pickers_wait_for_the_model_list_and_their_own_value_and_go_when_the_session_ends() {
        assert!(picker_visible(true, false, 3, "high"));
        assert!(!picker_visible(false, false, 3, "high"), "nothing said yet about what is in force");
        assert!(!picker_visible(true, true, 3, "high"), "ended");
        assert!(!picker_visible(true, false, 0, "high"), "a host that lists no models shows no pickers");
        assert!(!picker_visible(true, false, 3, ""), "a picker that cannot say what is in force is worse than none");
    }

    #[test]
    fn menus_go_round_both_ways() {
        assert_eq!(step_wrapped(0, 3, true), 1);
        assert_eq!(step_wrapped(2, 3, true), 0);
        assert_eq!(step_wrapped(0, 3, false), 2);
        assert_eq!(step_wrapped(9, 3, false), 1, "a selection past the end counts as the last");
        assert_eq!(step_wrapped(0, 0, true), 0);
    }

    #[test]
    fn a_picker_always_offers_what_is_in_force() {
        let row = |v: &str, on: bool| PickerRow { heading: None, value: v.into(), label: v.into(), description: String::new(), on };
        let rows = with_current(vec![row("low", false), row("high", false)], "xhigh");
        assert_eq!(rows[2], row("xhigh", true), "the value the list does not have comes last, ticked");
        assert_eq!(rows.len(), 3);
        assert_eq!(with_current(vec![row("low", true)], "low").len(), 1, "a listed value is not repeated");
        assert_eq!(with_current(vec![row("low", false)], "").len(), 1, "nothing in force adds nothing");
    }

    #[test]
    fn the_turn_diff_bar_counts_files_and_lines() {
        assert_eq!(diff_bar_title(&DiffSummary { files: 1, added: 2, removed: 0 }), "Turn diff · 1 file (+2 -0)");
        assert_eq!(diff_bar_title(&DiffSummary { files: 3, added: 10, removed: 4 }), "Turn diff · 3 files (+10 -4)");
    }

    #[test]
    fn mcp_subcommands_become_live_socket_frames() {
        assert_eq!(mcp_payload(&McpAsk::Open), None);
        assert_eq!(mcp_payload(&McpAsk::List), json!({ "action": "status" }).as_object().cloned());
        assert_eq!(
            mcp_payload(&McpAsk::Toggle { name: "gh".into(), disabled: false }),
            json!({ "action": "toggle", "name": "gh", "disabled": false }).as_object().cloned()
        );
    }
}
