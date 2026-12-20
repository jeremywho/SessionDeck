use std::ops::Range;

use chrono::{Datelike, Local, TimeZone};
use gpui_kit::component::Sizable;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, ClickEvent, CursorStyle, Entity, FontWeight, ListState, MouseButton, MouseDownEvent, MouseMoveEvent,
    SharedString, Subscription, Window, canvas, div, list, px, relative, rems,
};
use sd_chat_core::display::{DisplayBlock, Interaction, SubView, ToolDetail, ToolOutput, ToolView};
use sd_chat_core::model::{ChatState, ItemBody, ItemKey, QUIET_MS};
use sd_chat_core::wire::HOST_REPLAYS;

use super::{ChatView, GripDrag, OwnsPress as _, now_ms};
use crate::state::AppCommand;
use crate::theme::DeckPalette;

pub const MIN_COLUMN_WIDTH: f32 = 480.0;
pub const DEFAULT_COLUMN_WIDTH: f32 = 880.0;
/// `chat.css` `--chat-side`: inside the column's width, as `box-sizing: border-box` puts it.
pub const CHAT_SIDE_PADDING: f32 = 28.0;
pub const TRANSCRIPT_BOTTOM_PAD: f32 = 18.0;
pub const COMPOSER_TOP_PAD: f32 = 4.0;
pub const COMPOSER_BOTTOM_PAD: f32 = 16.0;
/// `chat.js` `GRIP_INSET`: a column as wide as its pane would otherwise put its grips under the pane's edges.
pub const GRIP_INSET: f32 = 6.0;
const GRIP_HIT: f32 = 11.0;
/// How far above the latest message the reader must be before the jump button shows.
pub(super) const JUMP_AFTER: f32 = 240.0;

/// `chat.css`: `font: 16px/1.65` for the conversation, `line-height: 1.5` for code.
pub const CHAT_TEXT_SIZE: f32 = 16.0;
pub const CHAT_LINE_HEIGHT: f32 = 1.65;
pub const CODE_LINE_HEIGHT: f32 = 1.5;

/// The pane's zoom scales rems on its own; this size is in pixels, so it is scaled here.
pub fn chat_body<E: Styled>(el: E, zoom: f32) -> E {
    el.text_size(px(CHAT_TEXT_SIZE * zoom)).line_height(relative(CHAT_LINE_HEIGHT))
}

const CLICK_SLOP: f32 = 4.0;

/// A plain click hands the keyboard to the message box, as `chat.js` does; a drag or a double click is a selection
/// and leaves it alone.
pub fn click_focuses_composer(event: &ClickEvent) -> bool {
    match event {
        ClickEvent::Mouse(click) => {
            let moved = click.up.position - click.down.position;
            click.down.button == MouseButton::Left
                && click.down.click_count <= 1
                && f32::from(moved.x).hypot(f32::from(moved.y)) <= CLICK_SLOP
        }
        _ => false,
    }
}

/// Room above a row: the most where the turn changes hands, the least between one fold and the next.
pub const EDGE_GAP: f32 = 28.0;
pub const USER_GAP: f32 = 38.0;
pub const BLOCK_GAP: f32 = 22.0;
pub const TIME_AFTER_GAP: f32 = 10.0;
pub const TIGHT_GAP: f32 = 6.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowKind {
    User,
    /// Thinking, a tool call or a run of them: what `chat.js` draws as a `<details>`.
    Fold,
    TimeDivider,
    Other,
}

pub fn row_kind(body: &ItemBody) -> RowKind {
    match body {
        ItemBody::User(_) => RowKind::User,
        ItemBody::Thinking(_) | ItemBody::ToolRun(_) | ItemBody::Tool(_) => RowKind::Fold,
        ItemBody::Time { .. } => RowKind::TimeDivider,
        _ => RowKind::Other,
    }
}

/// `chat.css`'s `.chat-column > *` margins, with `details.tight` for a fold straight after a fold and a time mark
/// standing clear of what came before it and close above what it times.
pub fn row_gap(prev: Option<RowKind>, this: RowKind) -> f32 {
    match (prev, this) {
        (None, _) => EDGE_GAP,
        (Some(RowKind::TimeDivider), _) => TIME_AFTER_GAP,
        (_, RowKind::User | RowKind::TimeDivider) => USER_GAP,
        (Some(RowKind::Fold), RowKind::Fold) => TIGHT_GAP,
        _ => BLOCK_GAP,
    }
}

/// A width the person chose, held to the narrowest a reading column may be.
pub fn clamp_column_width(width: f32) -> f32 {
    if width.is_finite() { width.max(MIN_COLUMN_WIDTH) } else { DEFAULT_COLUMN_WIDTH }
}

/// `chat.js` `clampWide`: a dragged width no narrower than reads well and no wider than the pane, unless the pane is
/// narrower than that minimum.
pub fn clamp_dragged_width(width: f32, available: f32) -> f32 {
    let width = clamp_column_width(width);
    if available.is_finite() && available > 0.0 { width.min(available.max(MIN_COLUMN_WIDTH)) } else { width }
}

/// The column as drawn: the chosen width (or the default), never wider than the pane it sits in.
pub fn column_width(chosen: Option<f32>, available: f32) -> f32 {
    let width = chosen.map_or(DEFAULT_COLUMN_WIDTH, clamp_column_width);
    if available.is_finite() && available > 0.0 { width.min(available) } else { width }
}

/// Rows whose text holds every word of `query`, case-insensitively, in row order.
pub fn find_matches(texts: &[String], query: &str) -> Vec<usize> {
    let words: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
    if words.is_empty() {
        return Vec::new();
    }
    texts
        .iter()
        .enumerate()
        .filter(|(_, text)| {
            let lower = text.to_lowercase();
            words.iter().all(|w| lower.contains(w.as_str()))
        })
        .map(|(ix, _)| ix)
        .collect()
}

fn tool_search_text(tool: &ToolView, questions: &dyn Fn(&ToolView) -> Vec<serde_json::Value>, out: &mut String) {
    out.push_str(&tool.name);
    out.push(' ');
    out.push_str(&tool.brief);
    out.push(' ');
    match &tool.detail {
        ToolDetail::ShellCommand(t) | ToolDetail::WriteFile(t) | ToolDetail::Json(t) | ToolDetail::SubagentPrompt(t) => {
            out.push_str(t);
            out.push('\n');
        }
        ToolDetail::EditDiff(diff) => diff.lines.iter().for_each(|l| {
            out.push_str(&l.text);
            out.push('\n');
        }),
        ToolDetail::UnifiedDiff(summary) => summary.view.lines.iter().for_each(|l| {
            out.push_str(&l.text);
            out.push('\n');
        }),
        ToolDetail::None => {}
    }
    match &tool.output {
        ToolOutput::Verdict(t) | ToolOutput::Live(t) | ToolOutput::Block { text: t, .. } => out.push_str(t),
        ToolOutput::None => {}
    }
    out.push('\n');
    if let Interaction::Plan { text, .. } = &tool.interaction {
        out.push_str(text);
        out.push('\n');
    }
    if matches!(tool.interaction, Interaction::Question { .. }) {
        for q in questions(tool) {
            for key in ["header", "question"] {
                if let Some(t) = q.get(key).and_then(serde_json::Value::as_str) {
                    out.push_str(t);
                    out.push('\n');
                }
            }
            for o in q.get("options").and_then(serde_json::Value::as_array).into_iter().flatten() {
                for key in ["label", "description"] {
                    if let Some(t) = o.get(key).and_then(serde_json::Value::as_str) {
                        out.push_str(t);
                        out.push('\n');
                    }
                }
            }
        }
    }
    for step in &tool.subagents {
        match step {
            SubView::Tool(child) => tool_search_text(child, questions, out),
            SubView::Said(t) => {
                out.push_str(t);
                out.push('\n');
            }
        }
    }
}

/// The words a row is found by. `questions` reads a question card's questions, which live on its request.
pub(super) fn block_search_text(block: &DisplayBlock<'_>, questions: &dyn Fn(&ToolView) -> Vec<serde_json::Value>) -> String {
    let mut out = String::new();
    match block {
        DisplayBlock::TimeDivider { .. } => {}
        DisplayBlock::User { message, .. } => out.push_str(&message.text),
        DisplayBlock::AssistantText { block, .. } | DisplayBlock::Thinking { block, .. } => out.push_str(&block.text),
        DisplayBlock::Note { note, .. } => {
            out.push_str(&note.text);
            if let Some(detail) = &note.detail {
                out.push('\n');
                out.push_str(detail);
            }
        }
        DisplayBlock::ToolRun { tools, .. } => tools.iter().for_each(|t| tool_search_text(t, questions, &mut out)),
        DisplayBlock::Tool { tool, .. } => tool_search_text(tool, questions, &mut out),
        DisplayBlock::SwarmRoster { roster, .. } => {
            out.push_str(&roster.title);
            for m in &roster.members {
                out.push(' ');
                out.push_str(&m.name);
                out.push(' ');
                out.push_str(&m.role);
            }
        }
        DisplayBlock::SwarmPost { post, .. } => {
            out.push_str(&post.agent);
            out.push(' ');
            out.push_str(&post.text);
        }
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Splice {
    pub old: Range<usize>,
    pub count: usize,
}

/// The one splice that turns `old` into `new` around what they share at both ends: an append, a prepended page
/// and a removal are each a single splice, which keeps the list's scroll anchor where the reader left it.
pub(super) fn key_splice(old: &[ItemKey], new: &[ItemKey]) -> Option<Splice> {
    let prefix = old.iter().zip(new).take_while(|(a, b)| a == b).count();
    if prefix == old.len() && prefix == new.len() {
        return None;
    }
    let room = old.len().min(new.len()) - prefix;
    let suffix = old.iter().rev().zip(new.iter().rev()).take(room).take_while(|(a, b)| a == b).count();
    Some(Splice { old: prefix..old.len() - suffix, count: new.len() - prefix - suffix })
}

pub(super) fn distance_from_bottom(list: &ListState) -> f32 {
    let max = f32::from(list.max_offset_for_scrollbar().y);
    let at = -f32::from(list.scroll_px_offset_for_scrollbar().y);
    (max - at).max(0.0)
}

/// `chat.js` `timeLabel`: the clock today, "Yesterday", a weekday within the week, else the date.
pub(super) fn time_label(at: i64, now: i64, in_sentence: bool) -> String {
    let (Some(when), Some(today)) = (Local.timestamp_millis_opt(at).single(), Local.timestamp_millis_opt(now).single()) else {
        return String::new();
    };
    let clock = when.format("%-I:%M %p").to_string();
    let days = (today.date_naive() - when.date_naive()).num_days();
    if days <= 0 {
        if in_sentence { clock } else { format!("Today {clock}") }
    } else if days == 1 {
        format!("{} {clock}", if in_sentence { "yesterday" } else { "Yesterday" })
    } else if days < 7 {
        format!("{} {clock}", when.format("%A"))
    } else if when.year() != today.year() {
        when.format("%b %-d, %Y, %-I:%M %p").to_string()
    } else {
        when.format("%b %-d, %-I:%M %p").to_string()
    }
}

/// `chat.js` `fullTime` (`dateStyle: full, timeStyle: short`), for tooltips.
pub(super) fn full_time(at: i64) -> String {
    Local.timestamp_millis_opt(at).single().map(|d| d.format("%A, %B %-d, %Y at %-I:%M %p").to_string()).unwrap_or_default()
}

/// `chat.js` `since`: how long ago, in whole words.
pub(super) fn since(at: i64, now: i64) -> String {
    let count = |n: i64, unit: &str| format!("{n} {unit}{} ago", if n == 1 { "" } else { "s" });
    let minutes = ((now - at) / 60_000).max(0);
    if minutes < 60 {
        return count(minutes.max(1), "minute");
    }
    if minutes < 24 * 60 {
        return count(minutes / 60, "hour");
    }
    let days = minutes / (24 * 60);
    if days < 60 {
        count(days, "day")
    } else if days < 730 {
        count(days / 30, "month")
    } else {
        count(days / 365, "year")
    }
}

/// `chat.js` `ago`: the short form the `/resume` picker uses.
pub(super) fn ago(at: i64, now: i64) -> String {
    let minutes = ((now - at) / 60_000).max(0);
    if minutes < 1 {
        "just now".into()
    } else if minutes < 60 {
        format!("{minutes}m ago")
    } else if minutes < 24 * 60 {
        format!("{}h ago", minutes / 60)
    } else if minutes / (24 * 60) < 30 {
        format!("{}d ago", minutes / (24 * 60))
    } else {
        Local.timestamp_millis_opt(at).single().map(|d| d.format("%b %-d, %Y").to_string()).unwrap_or_default()
    }
}

/// The line under the last message (`chat.js` `paintTail`): "Working…" while a turn runs, saying how long it has
/// been quiet once that is a minute; otherwise, once the conversation has been quiet a minute, when it was last heard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct TailLine {
    pub text: String,
    /// When the quiet began, for the full time on hover.
    pub at: Option<i64>,
    pub working: bool,
}

pub(super) fn tail_line(state: ChatState, last_activity: Option<i64>, last_at: Option<i64>, has_items: bool, now: i64) -> Option<TailLine> {
    if state == ChatState::Busy {
        let quiet = last_activity.filter(|&at| now - at >= QUIET_MS);
        return Some(match quiet {
            Some(at) => TailLine { text: format!("Working… last activity {}, {}", since(at, now), time_label(at, now, true)), at: Some(at), working: true },
            None => TailLine { text: "Working…".into(), at: None, working: true },
        });
    }
    last_at.filter(|&at| has_items && now - at >= QUIET_MS).map(|at| TailLine {
        text: format!("Last message {}, {}", since(at, now), time_label(at, now, true)),
        at: Some(at),
        working: false,
    })
}

pub(super) const HOST_BEHIND_TEXT: &str =
    "This session was started by an older Session Deck. Restart it from the sidebar to pick up newer features.";

/// A host that says a revision, and one older than the one that tells every viewer the same thing.
pub(super) fn host_behind(revision: u32) -> bool {
    revision > 0 && revision < HOST_REPLAYS
}

/// The list holds a head row (load earlier, the empty state) before the conversation and a tail row after it.
pub(super) const HEAD_ROWS: usize = 1;

/// What a list row is: the head, an item of the conversation (by its index), or the tail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ListRow {
    Head,
    Item(usize),
    Tail,
}

pub(super) fn list_row(list_ix: usize, items: usize) -> ListRow {
    if list_ix < HEAD_ROWS {
        ListRow::Head
    } else if list_ix - HEAD_ROWS < items {
        ListRow::Item(list_ix - HEAD_ROWS)
    } else {
        ListRow::Tail
    }
}

pub(super) fn item_list_ix(item_ix: usize) -> usize {
    item_ix + HEAD_ROWS
}

pub(super) struct FindState {
    pub open: bool,
    pub input: Entity<InputState>,
    pub matches: Vec<usize>,
    pub current: usize,
    pub query: String,
}

impl FindState {
    pub fn new(window: &mut Window, cx: &mut Context<ChatView>) -> (Self, Vec<Subscription>) {
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("Find in chat"));
        let sub = cx.subscribe_in(&input, window, |this: &mut ChatView, _, event: &InputEvent, window, cx| match event {
            InputEvent::Change => {
                this.refind(cx);
                this.find.current = 0;
                this.reveal_match();
                cx.notify();
            }
            InputEvent::PressEnter { shift, .. } => this.step_match(if *shift { -1 } else { 1 }, window, cx),
            _ => {}
        });
        (Self { open: false, input, matches: Vec::new(), current: 0, query: String::new() }, vec![sub])
    }
}

impl ChatView {
    pub(super) fn refind(&mut self, cx: &mut Context<Self>) {
        let query = self.find.input.read(cx).value().to_string();
        let model = &self.model;
        let questions = |tool: &ToolView| super::interactive::questions_of(model, tool.idx);
        let texts: Vec<String> = model.display_blocks().iter().map(|b| block_search_text(b, &questions)).collect();
        self.find.matches = find_matches(&texts, &query);
        self.find.query = query;
        if self.find.current >= self.find.matches.len() {
            self.find.current = 0;
        }
    }

    fn reveal_match(&mut self) {
        if let Some(&row) = self.find.matches.get(self.find.current) {
            self.list.scroll_to_reveal_item(item_list_ix(row));
            self.follow_bottom = false;
        }
    }

    pub(super) fn step_match(&mut self, delta: i32, _window: &mut Window, cx: &mut Context<Self>) {
        let n = self.find.matches.len();
        if n == 0 {
            return;
        }
        let at = self.find.current as i64 + i64::from(delta);
        self.find.current = at.rem_euclid(n as i64) as usize;
        self.reveal_match();
        cx.notify();
    }

    /// A click anywhere in the chat that a control did not take: not while the find bar is open, not when the press
    /// put the keyboard in a text box (an answer field on a question card keeps it), and not at the end of selecting
    /// text, which a shift-click extends without moving.
    pub(super) fn clicked_pane(&mut self, event: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.find.open || !self.can_type() || !click_focuses_composer(event) {
            return;
        }
        if crate::app::has_input_context(&window.context_stack()) || gpui_kit::base::TextSelection::has_selection(window, cx) {
            return;
        }
        self.focus_composer(window, cx);
    }

    fn current_match_row(&self) -> Option<usize> {
        if self.find.open { self.find.matches.get(self.find.current).copied() } else { None }
    }

    pub(super) fn render_row(&mut self, list_ix: usize, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        match list_row(list_ix, self.model.items().len()) {
            ListRow::Head => self.render_head(cx),
            ListRow::Tail => self.render_tail(cx),
            ListRow::Item(ix) => self.render_item(ix, window, cx),
        }
    }

    fn render_item(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        self.prepare_row(ix, window, cx);
        let p = DeckPalette::get(cx);
        let head = self.head_shows();
        let tail_empty = self.tail_content(now_ms()).is_none();
        let items = self.model.items();
        let Some(item) = items.get(ix) else { return div().into_any_element() };
        let prev = match ix.checked_sub(1) {
            Some(i) => items.get(i).map(|i| row_kind(&i.body)),
            None => head.then_some(RowKind::Other),
        };
        let gap = row_gap(prev, row_kind(&item.body));
        let block = self.model.display_block(item);
        let width = self.column();
        let found = self.current_match_row() == Some(ix);
        let last = ix + 1 == items.len() && tail_empty;
        let zoom = self.zoom;
        let content = self.render_block(ix, &block, &p, window, cx);
        div()
            .debug_selector(|| format!("chat-slot-{ix}"))
            .w_full()
            .flex()
            .justify_center()
            .pt(px(gap * zoom))
            .when(last, |d| d.pb(px(TRANSCRIPT_BOTTOM_PAD * zoom)))
            .child(
                chat_body(div(), zoom)
                    .debug_selector(|| format!("chat-row-{ix}"))
                    .w(px(width))
                    .max_w_full()
                    .min_w_0()
                    .px(px(CHAT_SIDE_PADDING * zoom))
                    .child(div().min_w_0().when(found, |d| d.border_l_2().border_color(p.chat_accent).pl_2()).child(content)),
            )
            .into_any_element()
    }

    /// Load earlier sits above the conversation only when the host can page and there is more; the empty state shows
    /// while there is nothing.
    pub(super) fn head_shows(&self) -> bool {
        self.earlier_offered() || self.model.items().is_empty()
    }

    pub(super) fn earlier_offered(&self) -> bool {
        self.model.has_earlier() && self.model.host_pages()
    }

    /// What the head draws, as words: the list measures it again when this changes.
    pub(super) fn head_signature(&self) -> String {
        let earlier = if self.earlier_offered() { if self.model.loading_earlier() { "loading" } else if self.connected { "earlier" } else { "earlier-off" } } else { "" };
        format!("{earlier}|{}", self.model.items().is_empty())
    }

    fn render_head(&self, cx: &mut Context<Self>) -> AnyElement {
        let p = DeckPalette::get(cx);
        let zoom = self.zoom;
        let earlier = self.earlier_offered();
        let empty = self.model.items().is_empty();
        let slot = div().debug_selector(|| "chat-head".into()).w_full().flex().flex_col().items_center();
        if !earlier && !empty {
            return slot.into_any_element();
        }
        let loading = self.model.loading_earlier();
        let usable = self.connected && !loading;
        slot.pt(px(EDGE_GAP * zoom))
            .when(earlier, |d| {
                d.child(
                    div()
                        .id("chat-earlier")
                        .debug_selector(|| "chat-earlier".into())
                        .px(px(14. * zoom))
                        .py(px(6. * zoom))
                        .rounded(px(8. * zoom))
                        .border_1()
                        .border_color(p.chat_edge)
                        .text_size(rems(0.875))
                        .text_color(if usable { p.chat_fg } else { p.chat_fg2 })
                        .when(usable, |d| {
                            d.cursor_pointer().hover(|s| s.bg(p.chat_over)).owns_press().on_click(cx.listener(|this, _, _, cx| {
                                if this.connected
                                    && !this.model.loading_earlier()
                                    && let Some(ask) = this.model.ask_earlier()
                                {
                                    this.send(&ask);
                                    this.after_model_change(cx);
                                }
                            }))
                        })
                        .child(if loading { "Loading…" } else { "Load earlier messages" }),
                )
            })
            .when(empty, |d| {
                d.child(
                    chat_body(div(), zoom)
                        .debug_selector(|| "chat-empty".into())
                        .py(px(56. * zoom))
                        .text_color(p.chat_fg3)
                        .child("Type a message to start."),
                )
            })
            .into_any_element()
    }

    /// The tail's line and whether the host-behind note shows; `None` when the tail draws nothing.
    pub(super) fn tail_content(&self, now: i64) -> Option<(Option<TailLine>, bool)> {
        let line = tail_line(self.model.state(), self.model.last_activity_ms(), self.model.last_at(), !self.model.items().is_empty(), now);
        let behind = host_behind(self.model.stream.host_revision);
        (line.is_some() || behind).then_some((line, behind))
    }

    pub(super) fn tail_signature(&self) -> String {
        match self.tail_content(now_ms()) {
            None => String::new(),
            Some((line, behind)) => format!("{}|{}|{behind}", line.as_ref().map_or("", |l| l.text.as_str()), self.model.items().len()),
        }
    }

    fn render_tail(&self, cx: &mut Context<Self>) -> AnyElement {
        let slot = div().debug_selector(|| "chat-tail".into()).w_full().flex().justify_center();
        let Some((line, behind)) = self.tail_content(now_ms()) else { return slot.into_any_element() };
        let p = DeckPalette::get(cx);
        let zoom = self.zoom;
        let prev = self.model.items().last().map(|i| row_kind(&i.body));
        let gap = row_gap(prev, RowKind::Other);
        slot.pt(px(gap * zoom)).pb(px(TRANSCRIPT_BOTTOM_PAD * zoom))
            .child(
                chat_body(div(), zoom)
                    .debug_selector(|| "chat-tail-column".into())
                    .w(px(self.column()))
                    .max_w_full()
                    .min_w_0()
                    .px(px(CHAT_SIDE_PADDING * zoom))
                    .flex()
                    .flex_col()
                    .gap(px(BLOCK_GAP * zoom))
                    .when_some(line, |d, line| {
                        let tip = line.at.map(full_time).filter(|t| !t.is_empty());
                        d.child(
                            div()
                                .id("chat-tail-line")
                                .w_full()
                                .text_size(rems(0.875))
                                .text_color(p.chat_fg3)
                                .when(!line.working, |d| d.flex().justify_center())
                                .child(line.text)
                                .when_some(tip, |d, tip| d.tooltip(move |window, cx| gpui_kit::component::tooltip::Tooltip::new(tip.clone()).build(window, cx))),
                        )
                    })
                    .when(behind, |d| d.child(div().text_size(rems(0.875)).text_color(p.chat_amber).child(HOST_BEHIND_TEXT))),
            )
            .into_any_element()
    }

    pub(super) fn render_transcript(&mut self, p: &DeckPalette, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let width = self.column();
        let rows = list(self.list.clone(), cx.processor(|this: &mut ChatView, ix: usize, window, cx| this.render_row(ix, window, cx))).size_full();
        let show_jump = !self.row_keys.is_empty() && (self.far_from_bottom || (self.has_unread_below && !self.follow_bottom));

        div()
            .id("chat-transcript")
            .flex_1()
            .min_h_0()
            .relative()
            .flex()
            .flex_col()
            .child(
                div()
                    .id("chat-rows")
                    .debug_selector(|| "chat-rows".into())
                    .flex_1()
                    .min_h_0()
                    .relative()
                    .child(self.pane_width_recorder())
                    .child(rows)
                    .child(self.render_grips(width, p, cx)),
            )
            .when(self.find.open, |d| d.child(self.render_find_bar(p, cx)))
            .when(show_jump, |d| d.child(self.render_jump(p, cx)))
    }

    /// The pane's width as last laid out, unzoomed; unbounded until the pane has been drawn once.
    fn available_width(&self) -> f32 {
        let drawn = self.pane_width.get();
        if drawn > 0.0 { drawn / self.zoom } else { f32::INFINITY }
    }

    /// Records the pane's width for the grips to read at a press; nothing is drawn or notified from here.
    fn pane_width_recorder(&self) -> impl IntoElement {
        let pane_width = self.pane_width.clone();
        canvas(move |bounds, _, _| pane_width.set(f32::from(bounds.size.width)), |_, _, _, _| {}).absolute().inset_0()
    }

    fn render_grips(&self, width: f32, p: &DeckPalette, cx: &mut Context<Self>) -> impl IntoElement {
        let zoom = self.zoom;
        let sizing = self.grip.is_some();
        let hit = GRIP_HIT * zoom;
        let line = |w: f32| div().absolute().top_0().bottom_0().left(px((hit - w) / 2.0)).w(px(w));
        let grip = |id: &'static str, side: f32| {
            div()
                .id(id)
                .debug_selector(move || id.into())
                .group(id)
                .absolute()
                .top_0()
                .bottom_0()
                .w(px(hit))
                .when(side < 0.0, |d| d.left(px(-hit / 2.0)))
                .when(side > 0.0, |d| d.right(px(-hit / 2.0)))
                .cursor(CursorStyle::ResizeLeftRight)
                .child(line(1.0).group_hover("chat-pane", |s| s.bg(p.chat_edge.opacity(0.6))))
                .child(
                    line(3.0)
                        .rounded(px(2.))
                        .when(sizing, |d| d.bg(p.chat_accent))
                        .group_hover(id, |s| s.bg(p.chat_accent)),
                )
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                        if event.click_count >= 2 {
                            this.grip = None;
                            this.show_column_width(None, window, cx);
                            (this.sink)(AppCommand::SetChatColumnWidth(None));
                        } else {
                            let start = column_width(this.chosen_width, this.available_width());
                            this.grip = Some(GripDrag { start_x: f32::from(event.position.x), start_width: start, side });
                            cx.notify();
                        }
                        cx.stop_propagation();
                    }),
                )
        };
        div().absolute().inset_0().flex().justify_center().px(px(GRIP_INSET * zoom)).child(
            div()
                .relative()
                .w(px(width))
                .max_w_full()
                .h_full()
                .child(grip("chat-grip-left", -1.0))
                .child(grip("chat-grip-right", 1.0)),
        )
    }

    pub(super) fn drag_grip(&mut self, event: &MouseMoveEvent, window: &mut Window, cx: &mut Context<Self>) {
        let Some(drag) = self.grip else { return };
        if event.pressed_button != Some(MouseButton::Left) {
            self.end_grip(cx);
            return;
        }
        let dx = (f32::from(event.position.x) - drag.start_x) / self.zoom;
        let width = clamp_dragged_width(drag.start_width + 2.0 * drag.side * dx, self.available_width());
        self.show_column_width(Some(width), window, cx);
    }

    /// Every pane reads the width from the state; saving it waits for the grip to be let go.
    fn show_column_width(&mut self, width: Option<f32>, window: &mut Window, cx: &mut Context<Self>) {
        self.state.update(cx, |s, _| s.chat_column_width = width);
        self.chosen_width = width;
        self.list.remeasure();
        window.refresh();
    }

    pub(super) fn end_grip(&mut self, cx: &mut Context<Self>) {
        if self.grip.take().is_some() {
            (self.sink)(AppCommand::SetChatColumnWidth(self.chosen_width));
            cx.notify();
        }
    }

    fn render_find_bar(&self, p: &DeckPalette, cx: &mut Context<Self>) -> impl IntoElement {
        let n = self.find.matches.len();
        let counter = if self.find.query.trim().is_empty() {
            String::new()
        } else if n == 0 {
            "No results".into()
        } else {
            format!("{} / {n}", self.find.current + 1)
        };
        let button = |id: &'static str, label: &'static str| {
            div()
                .id(id)
                .px_2()
                .py(px(2.))
                .rounded_sm()
                .text_xs()
                .text_color(p.chat_fg2)
                .cursor_pointer()
                .hover(|s| s.bg(p.chat_over).text_color(p.chat_fg))
                .child(label)
        };
        div()
            .id("chat-find")
            .absolute()
            .top_2()
            .right_4()
            .flex()
            .items_center()
            .gap_1()
            .p_1()
            .rounded_md()
            .border_1()
            .border_color(p.chat_edge)
            .bg(p.chat_raised)
            .shadow_md()
            .occlude()
            .child(div().debug_selector(|| "chat-find-box".into()).w(px(200.)).child(Input::new(&self.find.input).small()))
            .child(div().min_w(px(64.)).text_xs().text_color(p.chat_fg3).child(counter))
            .child(button("chat-find-prev", "Prev").on_click(cx.listener(|this, _, window, cx| this.step_match(-1, window, cx))))
            .child(button("chat-find-next", "Next").on_click(cx.listener(|this, _, window, cx| this.step_match(1, window, cx))))
            .child(button("chat-find-close", "×").on_click(cx.listener(|this, _, window, cx| this.close_find(window, cx))))
    }

    fn render_jump(&self, p: &DeckPalette, cx: &mut Context<Self>) -> impl IntoElement {
        let unread = self.has_unread_below;
        div().absolute().bottom_4().left_0().right_0().flex().justify_center().child(
            div()
                .id("chat-jump")
                .relative()
                .size(px(34.))
                .rounded_full()
                .border_1()
                .border_color(p.chat_edge)
                .bg(p.chat_raised)
                .shadow_md()
                .flex()
                .items_center()
                .justify_center()
                .text_color(p.chat_fg)
                .font_weight(FontWeight::MEDIUM)
                .cursor_pointer()
                .hover(|s| s.bg(p.chat_over))
                .occlude()
                .child("↓")
                .when(unread, |d| d.child(div().absolute().top(px(1.)).right(px(1.)).size(px(9.)).rounded_full().bg(p.chat_accent)))
                .tooltip(|window, cx| gpui_kit::component::tooltip::Tooltip::new("Jump to latest").build(window, cx))
                .on_click(cx.listener(|this, _, window, cx| this.jump_to_latest(window, cx))),
        )
    }

    pub(super) fn render_time_divider(&self, at_ms: i64, p: &DeckPalette) -> AnyElement {
        let tip = full_time(at_ms);
        div()
            .w_full()
            .flex()
            .justify_center()
            .child(
                div()
                    .id(SharedString::from(format!("time-{at_ms}")))
                    .text_size(rems(0.875))
                    .text_color(p.chat_fg3)
                    .child(SharedString::from(time_label(at_ms, now_ms(), false)))
                    .when(!tip.is_empty(), |d| d.tooltip(move |window, cx| gpui_kit::component::tooltip::Tooltip::new(tip.clone()).build(window, cx))),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn find_matches_every_word_across_rows_case_insensitively() {
        let rows = texts(&["Fix the Login bug", "", "Bash ls -la", "login page copy", "unrelated"]);
        assert_eq!(find_matches(&rows, "login"), vec![0, 3]);
        assert_eq!(find_matches(&rows, "LOGIN copy"), vec![3]);
        assert_eq!(find_matches(&rows, "ls"), vec![2]);
        assert!(find_matches(&rows, "   ").is_empty());
        assert!(find_matches(&rows, "absent").is_empty());
    }

    #[test]
    fn find_reads_the_text_of_every_kind_of_block() {
        use sd_chat_core::model::ChatModel;
        let mut model = ChatModel::new();
        model.add_pending_user("where is the needle", vec![], vec![], vec![]);
        model.add_note(sd_chat_core::model::Tone::Plain, "a haystack note");
        let none = |_: &ToolView| Vec::new();
        let rows: Vec<String> = model.display_blocks().iter().map(|b| block_search_text(b, &none)).collect();
        assert_eq!(find_matches(&rows, "needle").len(), 1);
        assert_eq!(find_matches(&rows, "haystack").len(), 1);
    }

    #[test]
    fn find_reads_what_a_call_carries_its_subagent_its_questions_and_its_plan() {
        use sd_chat_core::model::ChatModel;
        use serde_json::json;
        let call = |id: &str, name: &str, input: serde_json::Value| {
            json!({ "type": "assistant", "message": { "role": "assistant", "content": [{ "type": "tool_use", "id": id, "name": name, "input": input }] }, "parent_tool_use_id": null })
        };
        let mut model = ChatModel::new();
        model.ingest_durable_line(&call("w1", "Write", json!({ "file_path": "a.txt", "content": "giraffe content" })));
        model.ingest_durable_line(&call("e1", "Edit", json!({ "file_path": "b.rs", "old_string": "ocelot", "new_string": "okapi" })));
        model.ingest_durable_line(&call("j1", "Frobnicate", json!({ "thing": "pangolin" })));
        model.ingest_durable_line(&call("a1", "Agent", json!({ "description": "look around", "prompt": "find the narwhal" })));
        model.ingest_durable_line(&json!({ "type": "assistant", "message": { "role": "assistant", "content": [{ "type": "text", "text": "the wombat is here" }] }, "parent_tool_use_id": "a1" }));
        model.ingest_durable_line(&call("q1", "AskUserQuestion", json!({})));
        model.ingest_durable_line(&json!({ "type": "control_request", "request_id": "r1", "request": { "subtype": "can_use_tool", "tool_name": "AskUserQuestion", "tool_use_id": "q1",
            "input": { "questions": [{ "header": "Pick", "question": "Which quokka?", "options": [{ "label": "Tapir", "description": "a striped marmoset" }] }] } } }));
        model.ingest_durable_line(&call("p1", "ExitPlanMode", json!({})));
        model.ingest_durable_line(&json!({ "type": "control_request", "request_id": "r2", "request": { "subtype": "can_use_tool", "tool_name": "ExitPlanMode", "tool_use_id": "p1",
            "input": { "plan": "# Plan
build the capybara" } } }));

        let questions = |tool: &ToolView| crate::views::chat::interactive::questions_of(&model, tool.idx);
        let rows: Vec<String> = model.display_blocks().iter().map(|b| block_search_text(b, &questions)).collect();
        for word in ["giraffe", "ocelot", "okapi", "pangolin", "narwhal", "wombat", "quokka", "tapir", "marmoset", "capybara"] {
            assert_eq!(find_matches(&rows, word).len(), 1, "{word} in {rows:#?}");
        }
        let none = |_: &ToolView| Vec::new();
        let blind: Vec<String> = model.display_blocks().iter().map(|b| block_search_text(b, &none)).collect();
        assert!(find_matches(&blind, "marmoset").is_empty(), "control: an option's words come from the request, through the reader");
    }

    #[test]
    fn the_column_is_never_narrower_than_480_unless_the_pane_is() {
        assert_eq!(clamp_column_width(100.0), MIN_COLUMN_WIDTH);
        assert_eq!(clamp_column_width(900.0), 900.0);
        assert_eq!(clamp_column_width(f32::NAN), DEFAULT_COLUMN_WIDTH);
        assert_eq!(column_width(None, 2000.0), DEFAULT_COLUMN_WIDTH);
        assert_eq!(column_width(Some(10.0), 2000.0), MIN_COLUMN_WIDTH);
        assert_eq!(column_width(Some(1500.0), 1000.0), 1000.0);
        assert_eq!(column_width(Some(600.0), f32::INFINITY), 600.0);
    }

    #[test]
    fn a_dragged_width_stays_between_480_and_the_pane_like_clamp_wide() {
        assert_eq!(clamp_dragged_width(1322.0, 600.0), 600.0, "no wider than the pane");
        assert_eq!(clamp_dragged_width(100.0, 600.0), MIN_COLUMN_WIDTH);
        assert_eq!(clamp_dragged_width(560.0, 600.0), 560.0);
        assert_eq!(clamp_dragged_width(700.0, 300.0), MIN_COLUMN_WIDTH, "a pane under the minimum is simply filled");
        assert_eq!(clamp_dragged_width(1322.0, f32::INFINITY), 1322.0, "unbounded before the pane is drawn");
    }

    #[test]
    fn one_splice_covers_append_prepend_and_removal() {
        assert_eq!(key_splice(&[1, 2], &[1, 2]), None);
        assert_eq!(key_splice(&[1, 2], &[1, 2, 3, 4]), Some(Splice { old: 2..2, count: 2 }));
        assert_eq!(key_splice(&[5, 6], &[3, 4, 5, 6]), Some(Splice { old: 0..0, count: 2 }));
        assert_eq!(key_splice(&[1, 2, 3], &[1, 3]), Some(Splice { old: 1..2, count: 0 }));
        assert_eq!(key_splice(&[1, 2, 3], &[]), Some(Splice { old: 0..3, count: 0 }));
        assert_eq!(key_splice(&[1, 1], &[1, 1, 1]), Some(Splice { old: 2..2, count: 1 }));
    }

    #[test]
    fn quiet_sessions_say_how_long_ago_in_words() {
        let now = 10 * 86_400_000;
        assert_eq!(since(now - 30_000, now), "1 minute ago");
        assert_eq!(since(now - 5 * 60_000, now), "5 minutes ago");
        assert_eq!(since(now - 3 * 3_600_000, now), "3 hours ago");
        assert_eq!(ago(now - 10_000, now), "just now");
        assert_eq!(ago(now - 2 * 3_600_000, now), "2h ago");
    }

    #[test]
    fn the_tail_says_working_or_when_the_conversation_was_last_heard_from() {
        let now = 10 * 86_400_000;
        let working = tail_line(ChatState::Busy, Some(now - 1_000), None, true, now).expect("a turn is running");
        assert_eq!((working.text.as_str(), working.at, working.working), ("Working…", None, true));
        let still = tail_line(ChatState::Busy, Some(now - 120_000), None, true, now).unwrap();
        assert!(still.text.starts_with("Working… last activity 2 minutes ago, "), "{}", still.text);
        assert_eq!(still.at, Some(now - 120_000));
        assert_eq!(tail_line(ChatState::Busy, None, None, false, now).map(|l| l.text), Some("Working…".into()), "busy before anything is said");

        assert_eq!(tail_line(ChatState::Idle, None, Some(now - 1_000), true, now), None, "not quiet for a minute yet");
        let quiet = tail_line(ChatState::Idle, None, Some(now - 5 * 60_000), true, now).unwrap();
        assert!(quiet.text.starts_with("Last message 5 minutes ago, "), "{}", quiet.text);
        assert_eq!((quiet.at, quiet.working), (Some(now - 5 * 60_000), false));
        assert!(tail_line(ChatState::Waiting, None, Some(now - 5 * 60_000), true, now).is_some(), "a question waiting still says when");
        assert!(tail_line(ChatState::Ended, None, Some(now - 5 * 60_000), true, now).is_some());
        assert_eq!(tail_line(ChatState::Idle, None, Some(now - 5 * 60_000), false, now), None, "nothing shown, nothing to time");
    }

    #[test]
    fn a_host_from_before_replays_is_behind_and_an_unknown_one_is_not() {
        assert!(!host_behind(0), "a host that has not said its revision yet");
        assert!(host_behind(1));
        assert!(host_behind(HOST_REPLAYS - 1));
        assert!(!host_behind(HOST_REPLAYS));
        assert!(!host_behind(HOST_REPLAYS + 4));
    }

    #[test]
    fn the_list_holds_a_head_then_the_items_then_a_tail() {
        assert_eq!(list_row(0, 3), ListRow::Head);
        assert_eq!(list_row(1, 3), ListRow::Item(0));
        assert_eq!(list_row(3, 3), ListRow::Item(2));
        assert_eq!(list_row(4, 3), ListRow::Tail);
        assert_eq!(list_row(1, 0), ListRow::Tail);
        assert_eq!(item_list_ix(0), 1);
        assert_eq!(item_list_ix(5), 6);
    }

    #[test]
    fn a_full_time_names_the_day_the_date_and_the_clock() {
        let at = Local.with_ymd_and_hms(2026, 11, 24, 15, 7, 0).single().unwrap().timestamp_millis();
        assert_eq!(full_time(at), "Tuesday, November 24, 2026 at 3:07 PM");
    }

    #[test]
    fn rows_breathe_like_the_webview_chat() {
        use RowKind::*;
        assert_eq!(row_gap(None, User), 28.0, "the first row has nothing above it to pull away from");
        assert_eq!(row_gap(None, TimeDivider), 28.0);
        assert_eq!(row_gap(Some(Other), User), 38.0);
        assert_eq!(row_gap(Some(Fold), User), 38.0);
        assert_eq!(row_gap(Some(User), Other), 22.0);
        assert_eq!(row_gap(Some(Other), Fold), 22.0);
        assert_eq!(row_gap(Some(Fold), Other), 22.0);
        assert_eq!(row_gap(Some(Fold), Fold), 6.0);
        assert_eq!(row_gap(Some(Other), TimeDivider), 38.0, "a time mark stands clear of what came before");
        assert_eq!(row_gap(Some(Fold), TimeDivider), 38.0);
        assert_eq!(row_gap(Some(TimeDivider), User), 10.0, "and sits close above what it times");
        assert_eq!(row_gap(Some(TimeDivider), Fold), 10.0);
        assert_eq!(row_gap(Some(TimeDivider), Other), 10.0);
    }

    #[test]
    fn folds_are_thinking_and_tool_calls() {
        use sd_chat_core::model::TextBlock;
        assert_eq!(row_kind(&ItemBody::Thinking(TextBlock::default())), RowKind::Fold);
        assert_eq!(row_kind(&ItemBody::ToolRun(Vec::new())), RowKind::Fold);
        assert_eq!(row_kind(&ItemBody::AssistantText(TextBlock::default())), RowKind::Other);
        assert_eq!(row_kind(&ItemBody::Time { at_ms: 0 }), RowKind::TimeDivider);
    }

    struct OneLine {
        body: bool,
    }

    impl Render for OneLine {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let markdown = gpui_kit::component::text::TextView::markdown("one-line", "A single line of prose.");
            let holder = div().w(px(600.)).debug_selector(|| "chat-line".into()).child(markdown);
            div().size_full().child(if self.body { chat_body(holder, 1.0) } else { holder.text_sm() })
        }
    }

    fn drawn_line_height(body: bool) -> f32 {
        let mut app = gpui_test::TestAppContext::single();
        app.update(gpui_kit::init);
        let cx = app.add_empty_window();
        cx.draw(gpui_kit::point(px(0.), px(0.)), gpui_kit::size(px(800.), px(200.)), |_, cx| cx.new(|_| OneLine { body }).into_any_element());
        f32::from(cx.debug_bounds("chat-line").expect("the line is drawn").size.height)
    }

    #[test]
    fn markdown_prose_takes_the_webview_size_and_leading() {
        let body = drawn_line_height(true);
        assert!((body - CHAT_TEXT_SIZE * CHAT_LINE_HEIGHT).abs() < 1.0, "one line of chat prose is {body}px tall");
        let compact = drawn_line_height(false);
        assert!((body - compact).abs() >= 2.0, "the old 14px prose ({compact}px) must measure differently");
    }
}
