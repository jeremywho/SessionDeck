use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::{Arc, LazyLock};

use gpui_kit::base::text::{MarkdownExtensions, RenderedText, TextView, TextViewState, TextViewStyle};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, App, Div, Entity, FontWeight, HighlightStyle, Hsla, Image, ImageSource, ObjectFit, Overflow, SharedString, Stateful,
    StyleRefinement, Subscription, Window, div, img, px, relative, rems,
};
use sd_chat_core::diff::{DiffKind, DiffLine};
use sd_chat_core::display::{DisplayBlock, Interaction, RunOverview, SubView, ToolDetail, ToolOutput, ToolState, ToolView};
use sd_chat_core::markdown::{has_wide_blocks, prepare_markdown, safe_link};
use sd_chat_core::model::{ARMED_REWIND_MS, ItemKey, Note, NoteKind, SwarmPost, SwarmRoster, TextBlock, Tone, UserMessage, swarm_word};
use sd_chat_core::slash::is_open_board_hint;

use super::transcript::{CHAT_LINE_HEIGHT, CODE_LINE_HEIGHT, full_time};
use super::{ChatView, OwnsPress as _, copy_text, now_ms, was_copied};
use crate::state::AppCommand;
use crate::theme::{DeckPalette, chat_mono_font, with_alpha};

const BOX_MOST: f32 = 340.0;

/// `chat.css` caps a paragraph at 74ch; in the chat's 16 px sans that is about 41.5 rem.
pub(super) const PROSE_MOST_REMS: f32 = 41.5;

/// The rewind button between its two clicks: the first asked what a rewind would do, the second does it, while
/// `expires_at` has not passed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RewindArm {
    pub item: ItemKey,
    pub summary: String,
    pub expires_at: i64,
}

impl RewindArm {
    pub fn arm(item: ItemKey, summary: impl Into<String>, now: i64) -> Self {
        Self { item, summary: summary.into(), expires_at: now + ARMED_REWIND_MS }
    }

    pub fn expired(&self, now: i64) -> bool {
        now >= self.expires_at
    }

    pub fn remaining(&self, now: i64) -> i64 {
        (self.expires_at - now).max(0)
    }

    /// Whether a click on `item`'s button now is the confirming second click.
    pub fn confirms(&self, item: ItemKey, now: i64) -> bool {
        self.item == item && !self.expired(now)
    }
}

pub(super) fn hash_key(prefix: &str, text: &str) -> String {
    let mut h = DefaultHasher::new();
    text.hash(&mut h);
    format!("{prefix}:{:x}", h.finish())
}

/// `#channel` names a swarm post mentions; a `#` followed by digits is a post number, not a channel.
pub(super) fn post_channels(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let starts = chars[i] == '#' && (i == 0 || !(chars[i - 1].is_alphanumeric() || chars[i - 1] == '#'));
        if starts {
            let mut j = i + 1;
            while j < chars.len() && (chars[j].is_ascii_alphanumeric() || chars[j] == '_' || chars[j] == '-') {
                j += 1;
            }
            let name: String = chars[i + 1..j].iter().collect();
            if !name.is_empty() && !name.chars().all(|c| c.is_ascii_digit()) && !out.contains(&name) {
                out.push(name);
            }
            i = j;
        } else {
            i += 1;
        }
    }
    out
}

/// Whether any line or paragraph of a reply is Antigravity's "open the live board" hint, which the CLI can print
/// inside a longer message.
pub(super) fn mentions_open_board(text: &str) -> bool {
    if is_open_board_hint(text) {
        return true;
    }
    let text = text.replace("\r\n", "\n");
    text.lines().any(is_open_board_hint) || text.split("\n\n").any(|para| is_open_board_hint(&para.split('\n').collect::<Vec<_>>().join(" ")))
}

/// What a user message says it carries beyond the previews and names shown.
pub(super) fn attachment_words(message: &UserMessage, shown_images: usize) -> Vec<String> {
    let mut out = Vec::new();
    if shown_images == 0 && message.image_count > 0 {
        out.push(if message.image_count == 1 { "1 image attached".to_string() } else { format!("{} images attached", message.image_count) });
    }
    if message.docs.is_empty() && message.doc_count > 0 {
        out.push(if message.doc_count == 1 { "1 PDF attached".to_string() } else { format!("{} PDFs attached", message.doc_count) });
    }
    if message.audios.is_empty() && message.audio_count > 0 {
        out.push(if message.audio_count == 1 { "1 audio attached".to_string() } else { format!("{} audio files attached", message.audio_count) });
    }
    out
}

/// The member line of a swarm roster: its state, and "last step failed" only while it is not stopped.
pub(super) fn roster_state(word: &str, failed: bool) -> String {
    if failed && word != "stopped" { format!("{word}, last step failed") } else { word.to_string() }
}

pub(super) fn roster_count(members: usize, working: usize) -> String {
    let base = format!("{members} {}", if members == 1 { "member" } else { "members" });
    if working > 0 { format!("{base}, {working} working") } else { base }
}

pub(super) fn steps_words(steps: f64) -> String {
    if steps == 1.0 { "1 step".to_string() } else { format!("{steps} steps") }
}

/// The word at the end of a run's header, and whether it is the amber "answer required".
pub(super) fn run_word(overview: &RunOverview) -> Option<(String, RunWord)> {
    if overview.asking {
        Some(("answer required".into(), RunWord::Asking))
    } else if overview.running {
        Some(("running".into(), RunWord::Running))
    } else if overview.failed > 0 {
        Some((format!("{} failed", overview.failed), RunWord::Failed))
    } else {
        None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RunWord {
    Asking,
    Running,
    Failed,
}

/// An edit's lines carry no `+`/`-` of their own; a unified diff's do.
pub(super) fn diff_line_text(line: &DiffLine, raw: bool) -> String {
    if raw { line.text.clone() } else { format!("{} {}", line.kind.op(), line.text) }
}

/// The rich-text look of `chat.css` `.md`, for text on the conversation (`on_raised` false) or on a raised card.
pub(super) fn chat_markdown_style(p: &DeckPalette, on_raised: bool) -> TextViewStyle {
    let code_bg = if on_raised { p.chat_tint } else { p.chat_raised };
    let fg = p.chat_fg;
    let mut table = StyleRefinement::default().bg(gpui_kit::transparent_black()).border_0().text_size(rems(0.9));
    table.overflow.x = Some(Overflow::Scroll);
    TextViewStyle::default()
        .with_foreground(p.chat_fg)
        .with_muted_foreground(p.chat_fg2)
        .with_link(p.chat_accent)
        .with_selection(with_alpha(p.chat_accent, 0.38))
        .with_code_background(code_bg)
        .with_border(p.chat_line)
        .with_dark(p.is_dark)
        .with_paragraph_gap(rems(0.75))
        .with_heading(move |level| {
            let size = match level {
                1 => 1.3,
                2 => 1.18,
                _ => 1.05,
            };
            StyleRefinement::default().text_size(rems(size)).line_height(relative(1.3)).font_weight(FontWeight::SEMIBOLD).text_color(fg)
        })
        .with_code_block(
            StyleRefinement::default()
                .bg(code_bg)
                .border_0()
                .rounded(rems(0.625))
                .font_family(chat_mono_font())
                .text_size(rems(0.875))
                .line_height(relative(CODE_LINE_HEIGHT))
                .px(rems(0.875))
                .pt(rems(1.9))
                .pb(rems(0.75)),
        )
        .with_inline_code(HighlightStyle { background_color: Some(p.chat_tint), ..Default::default() })
        .with_inline_code_style(
            StyleRefinement::default().font_family(chat_mono_font()).text_size(rems(0.88)).bg(p.chat_tint).rounded(rems(0.3125)).px(rems(0.3125)).py(rems(0.0625)),
        )
        .with_blockquote_style(StyleRefinement::default().border_l(px(3.)).border_color(p.chat_edge).pl(rems(0.875)).py(rems(0.125)).text_color(p.chat_fg2))
        .with_table(table)
        .with_table_head(StyleRefinement::default().bg(gpui_kit::transparent_black()).text_color(p.chat_fg2).font_weight(FontWeight::SEMIBOLD))
        .with_table_row_hover(p.chat_tint)
}

pub(super) fn small_button(id: impl Into<SharedString>, label: impl Into<SharedString>, p: &DeckPalette) -> Stateful<Div> {
    div()
        .id(id.into())
        .px(rems(0.5))
        .py(rems(0.125))
        .rounded(rems(0.375))
        .border_1()
        .border_color(p.chat_line)
        .text_xs()
        .text_color(p.chat_fg2)
        .whitespace_nowrap()
        .cursor_pointer()
        .owns_press()
        .hover(|s| s.bg(p.chat_over).text_color(p.chat_fg))
        .child(label.into())
}

pub(super) fn primary_button(id: impl Into<SharedString>, label: impl Into<SharedString>, p: &DeckPalette) -> Stateful<Div> {
    div()
        .id(id.into())
        .px_3()
        .py_1()
        .rounded(rems(0.5))
        .bg(p.chat_accent)
        .text_sm()
        .text_color(p.chat_onaccent)
        .font_weight(FontWeight::MEDIUM)
        .cursor_pointer()
        .owns_press()
        .hover(|s| s.opacity(0.9))
        .child(label.into())
}

pub(super) fn plain_button(id: impl Into<SharedString>, label: impl Into<SharedString>, p: &DeckPalette) -> Stateful<Div> {
    div()
        .id(id.into())
        .px_3()
        .py_1()
        .rounded(rems(0.5))
        .border_1()
        .border_color(p.chat_edge)
        .text_sm()
        .text_color(p.chat_fg)
        .cursor_pointer()
        .owns_press()
        .hover(|s| s.bg(p.chat_over))
        .child(label.into())
}

pub(super) fn copy_button(id: impl Into<SharedString>, key: String, text: String, p: &DeckPalette) -> Stateful<Div> {
    let label = if was_copied(&key) { "Copied" } else { "Copy" };
    small_button(id, label, p).on_click(move |_, _, cx| copy_text(key.clone(), text.clone(), cx))
}

/// The copy button in a code block's corner: quiet until the pointer is on it.
fn code_copy_button(id: impl Into<SharedString>, key: String, text: String, p: &DeckPalette) -> Stateful<Div> {
    let label = if was_copied(&key) { "Copied" } else { "Copy" };
    let (fg, tint) = (p.chat_fg, p.chat_tint);
    div()
        .id(id.into())
        .px(rems(0.5))
        .py(rems(0.125))
        .rounded(rems(0.375))
        .text_xs()
        .text_color(p.chat_fg3)
        .cursor_pointer()
        .owns_press()
        .hover(move |s| s.bg(tint).text_color(fg))
        .child(label)
        .on_click(move |_, _, cx| copy_text(key.clone(), text.clone(), cx))
}

fn mono_box(id: impl Into<SharedString>, text: String, error: bool, p: &DeckPalette) -> Stateful<Div> {
    div()
        .id(id.into())
        .w_full()
        .max_h(rems(BOX_MOST / 16.0))
        .overflow_scroll()
        .rounded(rems(0.625))
        .when(error, |d| d.border_1().border_color(p.chat_red))
        .bg(p.chat_raised)
        .px(rems(0.75))
        .py(rems(0.625))
        .font_family(chat_mono_font())
        .text_size(rems(0.8125))
        .line_height(relative(CODE_LINE_HEIGHT))
        .text_color(p.chat_fg2)
        .child(text)
}

/// `raw` lines are a unified diff's own, which already carry their `+`/`-`; an edit's lines do not.
pub(super) fn diff_box(id: impl Into<SharedString>, lines: &[DiffLine], truncated: usize, raw: bool, p: &DeckPalette) -> impl IntoElement {
    let rows = lines.iter().map(|l| {
        let (bg, fg) = match l.kind {
            DiffKind::Add => (Some(p.diff_add_bg), p.chat_green),
            DiffKind::Del => (Some(p.diff_del_bg), p.chat_red),
            DiffKind::Same => (None, p.chat_fg2),
        };
        div().px(rems(0.75)).whitespace_nowrap().text_color(fg).when_some(bg, |d, bg| d.bg(bg)).child(diff_line_text(l, raw))
    });
    div()
        .flex()
        .flex_col()
        .w_full()
        .child(
            div()
                .id(id.into())
                .w_full()
                .max_h(rems(BOX_MOST / 16.0))
                .overflow_scroll()
                .rounded(rems(0.625))
                .bg(p.chat_raised)
                .py(rems(0.5))
                .font_family(chat_mono_font())
                .text_size(rems(0.8125))
                .line_height(relative(CODE_LINE_HEIGHT))
                .child(div().flex().flex_col().min_w_full().children(rows)),
        )
        .when(truncated > 0, |d| d.child(div().text_xs().text_color(p.chat_fg3).child(format!("… {truncated} more lines not shown"))))
}

pub(super) fn state_color(state: ToolState, p: &DeckPalette) -> Hsla {
    match state {
        ToolState::Asking => p.chat_amber,
        ToolState::Denied | ToolState::Error => p.chat_red,
        ToolState::Running | ToolState::Waiting | ToolState::Stopped | ToolState::Done => p.chat_fg3,
    }
}

fn chevron(open: bool) -> &'static str {
    if open { "▾" } else { "▸" }
}

static NO_RAW_HTML: LazyLock<MarkdownExtensions> = LazyLock::new(|| MarkdownExtensions::default().raw_html(false));

/// Cached markdown view state owned by `ChatView` so off-screen messages over 4 KB keep their
/// parsed document instead of resetting to 0 px height whenever they scroll out of the list window.
pub(super) struct MarkdownEntry {
    pub(super) id: String,
    raw: String,
    prepared: SharedString,
    state: Entity<TextViewState>,
    last_rendered: RenderedText,
    _sub: Subscription,
}

impl MarkdownEntry {
    pub(super) fn is_ready(&self, cx: &App) -> bool {
        self.state.read(cx).rendered_text().source() == self.prepared.as_str()
    }
}

impl ChatView {
    fn collect_tool_markdown(&self, tool: &ToolView, out: &mut Vec<(String, String)>) {
        if let Interaction::Plan { text, .. } = &tool.interaction {
            if !text.is_empty() {
                out.push((format!("plan-{}", tool.id), text.clone()));
            }
            return;
        }
        if !tool.subagents.is_empty() && self.is_open(&format!("tool:{}", tool.id), tool.opens) {
            for step in &tool.subagents {
                if let SubView::Tool(child) = step {
                    self.collect_tool_markdown(child, out);
                }
            }
        }
    }

    fn collect_markdown_specs(&self, ix: usize) -> Option<(ItemKey, Vec<(String, String)>)> {
        let item = self.model.items().get(ix)?;
        let key = item.key;
        let block = self.model.display_block(item);
        let mut specs = Vec::new();
        match block {
            DisplayBlock::AssistantText { key, block, .. } => {
                specs.push((format!("md-{key}"), block.text.clone()));
            }
            DisplayBlock::SwarmPost { key, post, folds, .. } if !folds || self.is_open(&format!("post:{key}"), false) => {
                specs.push((format!("post-{key}"), post.text.clone()));
            }
            DisplayBlock::Tool { tool, .. } => {
                self.collect_tool_markdown(&tool, &mut specs);
            }
            DisplayBlock::ToolRun { key, tools, overview, .. } if self.is_open(&format!("run:{key}"), overview.asking) => {
                for tool in &tools {
                    self.collect_tool_markdown(tool, &mut specs);
                }
            }
            _ => {}
        }
        Some((key, specs))
    }

    /// Creates or updates persistent `TextViewState` entities for markdown blocks in row `ix` before
    /// `render_block` borrows `self.model`.
    pub(super) fn prepare_markdown_row(&mut self, ix: usize, cx: &mut Context<Self>) {
        let Some((item_key, specs)) = self.collect_markdown_specs(ix) else { return };
        if specs.is_empty() {
            return;
        }
        let entries = self.markdown.entry(item_key).or_default();
        for (id, raw) in specs {
            if let Some(entry) = entries.iter_mut().find(|e| e.id == id) {
                if entry.raw != raw {
                    let prepared = SharedString::from(prepare_markdown(&raw));
                    entry.raw = raw;
                    entry.prepared = prepared.clone();
                    entry.state.update(cx, |state, cx| state.set_text(prepared.as_str(), cx));
                    entry.last_rendered = entry.state.read(cx).rendered_text();
                }
                continue;
            }
            let prepared = SharedString::from(prepare_markdown(&raw));
            let state = cx.new(|cx| TextViewState::markdown(prepared.as_str(), cx));
            let last_rendered = state.read(cx).rendered_text();
            let weak = cx.entity().downgrade();
            let id_for_sub = id.clone();
            let sub = cx.observe(&state, move |this, state, cx| {
                let rendered = state.read(cx).rendered_text();
                let Some(entry) = this.markdown.get_mut(&item_key).and_then(|list| list.iter_mut().find(|e| e.id == id_for_sub)) else {
                    return;
                };
                if entry.last_rendered == rendered {
                    return;
                }
                entry.last_rendered = rendered;
                let weak = weak.clone();
                cx.defer(move |cx| {
                    let _ = weak.update(cx, |this, cx| {
                        this.remeasure_item_key(item_key);
                        cx.notify();
                    });
                });
            });
            entries.push(MarkdownEntry { id, raw, prepared, state, last_rendered, _sub: sub });
        }
    }

    pub(super) fn markdown_view(&self, key: Option<ItemKey>, id: String, text: &str, p: &DeckPalette) -> crate::views::SelectClickSlop<TextView> {
        self.markdown_view_on(key, id, text, p, false)
    }

    pub(super) fn markdown_view_on(&self, key: Option<ItemKey>, id: String, text: &str, p: &DeckPalette, on_raised: bool) -> crate::views::SelectClickSlop<TextView> {
        let sink = self.sink.clone();
        let palette = *p;
        let view = match key.and_then(|k| self.markdown.get(&k)).and_then(|list| list.iter().find(|e| e.id == id)) {
            Some(entry) => TextView::new(&entry.state),
            None => TextView::markdown(SharedString::from(id), SharedString::from(prepare_markdown(text))),
        };
        let view = view
            .style(chat_markdown_style(p, on_raised))
            .selectable(true)
            .markdown_extensions(NO_RAW_HTML.clone())
            .image_source(|_| ImageSource::from(Arc::new(Image::empty())))
            .link(|link, _| safe_link(&link.url).then(|| link.clone()))
            .link_tooltip(|url, window, cx| Tooltip::new(url.clone()).build(window, cx))
            .on_link_click(move |url, event, _, _| {
                if !event.is_right_click() && safe_link(url) {
                    sink(AppCommand::OpenLink(url.to_string()));
                }
            })
            .code_block_actions(move |block, _, _| {
                let code = block.code().to_string();
                let key = hash_key("code", &code);
                let lang = block.lang().filter(|l| !l.is_empty());
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .when_some(lang, |d, lang| d.child(div().text_xs().text_color(palette.chat_fg3).child(lang)))
                    .child(code_copy_button(SharedString::from(format!("{key}-btn")), key, code, &palette))
            });
        self.link_slop.wrap(view)
    }

    pub(super) fn render_block(&self, row: usize, block: &DisplayBlock<'_>, p: &DeckPalette, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        match block {
            DisplayBlock::TimeDivider { at_ms, .. } => self.render_time_divider(*at_ms, p),
            DisplayBlock::User { key, message, can_fork, can_rewind, armed_rewind, .. } => {
                self.render_user(*key, message, *can_fork, *can_rewind, *armed_rewind, p, cx)
            }
            DisplayBlock::AssistantText { key, block, .. } => self.render_assistant(*key, block, p),
            DisplayBlock::Thinking { key, block, gist, .. } => self.render_thinking(row, *key, block, gist, p, cx),
            DisplayBlock::Note { key, note, .. } => self.render_note(row, *key, note, p, cx),
            DisplayBlock::ToolRun { key, tools, overview, .. } => self.render_run(row, *key, tools, overview, p, window, cx),
            DisplayBlock::Tool { tool, .. } => self.render_tool(row, tool, 0, p, window, cx),
            DisplayBlock::SwarmRoster { key, roster, .. } => self.render_roster(*key, roster, p),
            DisplayBlock::SwarmPost { key, post, folds, gist, .. } => self.render_post(row, *key, post, *folds, gist, p, cx),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn render_user(
        &self,
        key: ItemKey,
        message: &UserMessage,
        can_fork: bool,
        can_rewind: bool,
        armed: Option<&str>,
        p: &DeckPalette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let z = self.zoom;
        let group = SharedString::from(format!("user-{key}"));
        let armed = armed.filter(|_| self.rewind.as_ref().is_some_and(|r| r.confirms(key, now_ms()))).map(str::to_string);
        let chip = |text: String| {
            div().px(rems(0.5)).py(px(1. * z)).rounded_full().border_1().border_color(p.chat_line).text_xs().text_color(p.chat_fg2).child(text)
        };

        let mut chips: Vec<AnyElement> = Vec::new();
        for name in &message.docs {
            chips.push(chip(format!("PDF · {name}")).into_any_element());
        }
        for name in &message.audios {
            chips.push(chip(format!("AUDIO · {name}")).into_any_element());
        }
        let shown_images = message.images.iter().filter(|id| self.previews.contains_key(*id)).count();
        for words in attachment_words(message, shown_images) {
            chips.push(chip(words).into_any_element());
        }

        let images = message.images.iter().filter_map(|id| self.previews.get(id)).enumerate().map(|(i, image)| {
            img(image.clone())
                .id(SharedString::from(format!("user-{key}-img-{i}")))
                .max_h(px(160. * z))
                .max_w(px(240. * z))
                .rounded(px(8. * z))
                .object_fit(ObjectFit::Contain)
        });

        let text = message.text.clone();
        let mut actions = div()
            .id(SharedString::from(format!("user-{key}-actions")))
            .debug_selector(move || format!("chat-user-actions-{key}"))
            .absolute()
            .right(relative(1.))
            .bottom_0()
            .pr(px(8. * z))
            .flex()
            .gap_1()
            .whitespace_nowrap()
            .opacity(if armed.is_some() { 1.0 } else { 0.0 })
            .group_hover(group.clone(), |s| s.opacity(1.0));
        if !text.is_empty() {
            actions = actions.child(copy_button(SharedString::from(format!("user-{key}-copy")), format!("msg:{key}"), text.clone(), p));
        }
        if can_fork {
            actions = actions.child(
                small_button(SharedString::from(format!("user-{key}-fork")), "Fork", p)
                    .tooltip(|window, cx| Tooltip::new("Fork the conversation from this message").build(window, cx))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if this.connected {
                            let message = this.model.request_fork(key);
                            this.send(&message);
                            this.after_model_change(cx);
                        }
                    })),
            );
        }
        if can_rewind {
            let label = armed.clone().unwrap_or_else(|| "Rewind".into());
            let confirming = armed.is_some();
            let mut button = small_button(SharedString::from(format!("user-{key}-rewind")), label, p);
            if confirming {
                button = button.border_color(p.chat_red).text_color(p.chat_red);
            }
            actions = actions.child(
                button
                    .tooltip(|window, cx| Tooltip::new("Rewind the conversation and files to before this message").build(window, cx))
                    .on_click(cx.listener(move |this, _, _, cx| this.rewind_clicked(key, cx))),
            );
        }
        let has_actions = !text.is_empty() || can_fork || can_rewind;
        let tip = message.at_ms.map(full_time).filter(|t| !t.is_empty());

        let bubble = div()
            .id(SharedString::from(format!("user-{key}-bubble")))
            .debug_selector(move || format!("chat-user-bubble-{key}"))
            .flex()
            .flex_col()
            .items_end()
            .gap(px(6. * z))
            .px(px(16. * z))
            .py(px(10. * z))
            .rounded(px(14. * z))
            .border_1()
            .when(message.pending, |d| d.border_dashed().border_color(p.chat_edge).text_color(p.chat_fg2))
            .when(!message.pending, |d| d.bg(p.chat_raised).border_color(gpui_kit::transparent_black()).text_color(p.chat_fg))
            .when(shown_images > 0, |d| d.child(div().flex().flex_wrap().justify_end().gap_1().children(images)))
            .when(!text.is_empty(), |d| d.child(div().w_full().child(text)))
            .when(!chips.is_empty(), |d| d.child(div().flex().flex_wrap().justify_end().gap_1().children(chips)))
            .when_some(tip, |d, tip| d.tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx)));

        div()
            .group(group)
            .w_full()
            .flex()
            .justify_end()
            .child(div().relative().max_w(relative(0.80)).flex().flex_col().items_end().child(bubble).when(has_actions, |d| d.child(actions)))
            .into_any_element()
    }

    fn rewind_clicked(&mut self, key: ItemKey, cx: &mut Context<Self>) {
        if !self.connected {
            return;
        }
        let confirms = self.rewind.as_ref().is_some_and(|r| r.confirms(key, now_ms()));
        if let Some(message) = self.model.request_rewind(key, !confirms) {
            self.send(&message);
        }
        if confirms {
            self.rewind = None;
            self.rewind_timer = None;
            self.model.clear_armed_rewind();
        }
        self.after_model_change(cx);
    }

    fn render_assistant(&self, key: ItemKey, block: &TextBlock, p: &DeckPalette) -> AnyElement {
        let z = self.zoom;
        let group = SharedString::from(format!("asst-{key}"));
        let hint = mentions_open_board(&block.text) && self.can_swarm_board();
        let open_board = self.callbacks.open_swarm_board.clone();
        let capped = self.chosen_width.is_none() && !has_wide_blocks(&block.text);
        div()
            .group(group.clone())
            .relative()
            .w_full()
            .flex()
            .flex_col()
            .gap_1()
            .text_color(p.chat_fg)
            .child(
                div()
                    .w_full()
                    .when(capped, |d| d.max_w(rems(PROSE_MOST_REMS)))
                    .line_height(relative(CHAT_LINE_HEIGHT))
                    .child(self.markdown_view(Some(key), format!("md-{key}"), &block.text, p)),
            )
            .when(hint, |d| {
                d.child(div().flex().child(small_button(SharedString::from(format!("asst-{key}-board")), "Open board", p).on_click(move |_, _, _| open_board(None))))
            })
            .when(block.partial, |d| {
                d.child(div().flex().child(div().px(rems(0.5)).rounded_full().bg(p.chat_over).text_xs().text_color(p.chat_fg3).child("partial")))
            })
            .when(!block.text.is_empty(), |d| {
                d.child(
                    div()
                        .debug_selector(move || format!("chat-asst-copy-{key}"))
                        .absolute()
                        .right_0()
                        .bottom_0()
                        .rounded(px(6. * z))
                        .bg(p.chat_bg)
                        .opacity(0.0)
                        .group_hover(group, |s| s.opacity(1.0))
                        .child(copy_button(SharedString::from(format!("asst-{key}-copy")), format!("msg:{key}"), block.text.clone(), p)),
                )
            })
            .into_any_element()
    }

    fn render_thinking(&self, row: usize, key: ItemKey, block: &TextBlock, gist: &str, p: &DeckPalette, cx: &mut Context<Self>) -> AnyElement {
        let open_key = format!("think:{key}");
        let open = self.is_open(&open_key, false);
        div()
            .w_full()
            .flex()
            .flex_col()
            .gap(rems(0.375))
            .child(
                div()
                    .id(SharedString::from(format!("think-{key}")))
                    .flex()
                    .items_center()
                    .gap_2()
                    .text_size(rems(0.875))
                    .text_color(p.chat_fg3)
                    .cursor_pointer()
                    .hover(|s| s.text_color(p.chat_fg2))
                    .child(chevron(open))
                    .child(div().child("Thinking"))
                    .when(!open && !gist.is_empty(), |d| d.child(div().min_w_0().flex_1().truncate().text_color(p.chat_fg2).child(gist.to_string())))
                    .owns_press()
                    .on_click(cx.listener(move |this, _, _, cx| this.toggle_open(open_key.clone(), false, row, cx))),
            )
            .when(open, |d| {
                d.child(div().pl_4().text_size(rems(0.9)).line_height(relative(CHAT_LINE_HEIGHT)).text_color(p.chat_fg2).child(block.text.clone()))
            })
            .into_any_element()
    }

    fn render_note(&self, row: usize, key: ItemKey, note: &Note, p: &DeckPalette, cx: &mut Context<Self>) -> AnyElement {
        let error = note.tone == Tone::Error;
        let open_key = format!("note:{key}");
        let open = self.is_open(&open_key, false);
        let detail = note.detail.clone().filter(|d| !d.is_empty());
        let boundary = matches!(note.kind, NoteKind::CompactBoundary | NoteKind::CompactSummary);
        let tip = detail.clone();
        div()
            .id(SharedString::from(format!("note-{key}")))
            .w_full()
            .flex()
            .flex_col()
            .gap_1()
            .text_size(rems(0.875))
            .text_color(if error { p.chat_red } else { p.chat_fg3 })
            .when(boundary, |d| d.pt_1().border_t_1().border_color(p.chat_line))
            .child(note.text.clone())
            .when_some(tip.filter(|_| !open), |d, tip| d.tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx)))
            .when_some(detail, |d, detail| {
                d.child(
                    div()
                        .id(SharedString::from(format!("note-{key}-toggle")))
                        .flex()
                        .gap_1()
                        .cursor_pointer()
                        .hover(|s| s.text_color(p.chat_fg2))
                        .child(chevron(open))
                        .child(if open { "Hide summary" } else { "Show summary" })
                        .owns_press()
                        .on_click(cx.listener(move |this, _, _, cx| this.toggle_open(open_key.clone(), false, row, cx))),
                )
                .when(open, |d| d.child(div().pl_4().text_color(p.chat_fg2).child(detail)))
            })
            .into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
    fn render_run(
        &self,
        row: usize,
        key: ItemKey,
        tools: &[ToolView],
        overview: &RunOverview,
        p: &DeckPalette,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let open_key = format!("run:{key}");
        let open = self.is_open(&open_key, overview.asking);
        let going = tools.iter().find(|t| t.idx == overview.going);
        let (summary, plain) = if overview.running {
            (going.map(|t| format!("{} {}", t.name, t.brief)).unwrap_or_default(), going.is_some_and(|t| t.brief_is_prose))
        } else if !overview.about.is_empty() {
            (overview.about.clone(), true)
        } else {
            (overview.breakdown.clone(), false)
        };
        let word = run_word(overview).map(|(text, kind)| {
            let color = match kind {
                RunWord::Asking => p.chat_amber,
                RunWord::Running => p.chat_fg3,
                RunWord::Failed => p.chat_red,
            };
            div().flex_none().text_color(color).child(text)
        });
        let mut body = div().flex().flex_col().gap(rems(0.25)).pl_4();
        if open {
            for tool in tools {
                body = body.child(self.render_tool(row, tool, 0, p, window, cx));
            }
        }
        div()
            .w_full()
            .flex()
            .flex_col()
            .gap(rems(0.375))
            .child(
                div()
                    .id(SharedString::from(format!("run-{key}")))
                    .flex()
                    .items_center()
                    .gap_2()
                    .text_size(rems(0.9))
                    .text_color(p.chat_fg2)
                    .cursor_pointer()
                    .hover(|s| s.text_color(p.chat_fg))
                    .child(div().text_color(p.chat_fg3).child(chevron(open)))
                    .child(div().flex_none().font_weight(FontWeight::SEMIBOLD).text_color(p.chat_fg).child(overview.words.clone()))
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .truncate()
                            .text_color(p.chat_fg2)
                            .when(!plain, |d| d.font_family(chat_mono_font()).text_size(rems(0.83)))
                            .child(summary),
                    )
                    .children(word)
                    .owns_press()
                    .on_click(cx.listener(move |this, _, _, cx| this.toggle_open(open_key.clone(), overview_asking(&this.model, key), row, cx))),
            )
            .when(open, |d| d.child(body))
            .into_any_element()
    }

    pub(super) fn render_tool(&self, row: usize, tool: &ToolView, depth: usize, p: &DeckPalette, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        if let Interaction::Question { .. } | Interaction::Plan { .. } = tool.interaction {
            return self.render_card_tool(row, tool, p, window, cx);
        }
        let open_key = format!("tool:{}", tool.id);
        let opens = tool.opens;
        let open = self.is_open(&open_key, opens);
        let word = tool.state.word();
        let color = state_color(tool.state, p);
        let has_body = !matches!(tool.detail, ToolDetail::None)
            || !matches!(tool.output, ToolOutput::None)
            || !tool.subagents.is_empty()
            || !matches!(tool.interaction, Interaction::None)
            || tool.guardian.is_some();
        let live = (!open || !has_body).then(|| tool.live_step.clone()).filter(|s| !s.is_empty());
        let name = if tool.is_server_tool && tool.name == "advisor" { "Advisor".to_string() } else { tool.name.clone() };
        let tool_id = tool.id.clone();
        let header = div()
            .id(SharedString::from(format!("tool-{}-{depth}", tool.id)))
            .debug_selector({
                let id = tool.id.clone();
                move || format!("chat-tool-{id}")
            })
            .flex()
            .items_center()
            .gap_2()
            .text_size(rems(0.9))
            .text_color(p.chat_fg2)
            .when(has_body, |d| d.cursor_pointer().hover(|s| s.text_color(p.chat_fg)))
            .child(div().w(rems(0.625)).text_color(p.chat_fg3).child(if has_body { chevron(open) } else { "·" }))
            .child(div().flex_none().font_weight(FontWeight::SEMIBOLD).text_color(p.chat_fg).child(name))
            .child(
                div()
                    .min_w_0()
                    .flex_1()
                    .truncate()
                    .text_color(p.chat_fg2)
                    .when(!tool.brief_is_prose, |d| d.font_family(chat_mono_font()).text_size(rems(0.83)))
                    .child(tool.brief.clone()),
            )
            .when_some(live, |d, live| {
                d.child(
                    div()
                        .debug_selector({
                            let id = tool.id.clone();
                            move || format!("chat-tool-live-{id}")
                        })
                        .min_w_0()
                        .max_w(relative(0.4))
                        .truncate()
                        .italic()
                        .text_color(p.chat_fg3)
                        .child(live),
                )
            })
            .when_some(word, |d, w| d.child(div().flex_none().text_color(color).child(w)))
            .when(has_body, |d| {
                d.owns_press().on_click(cx.listener(move |this, _, _, cx| {
                    let auto = this.model.tool_index(&tool_id).is_some_and(|i| this.model.asks(i));
                    this.toggle_open(format!("tool:{tool_id}"), auto, row, cx);
                }))
            });

        let mut body = div().flex().flex_col().gap(rems(0.5)).pl_4();
        if open && has_body {
            body = body.child(self.render_tool_detail(tool, depth, p));
            if let Interaction::Permission { request, always } = &tool.interaction {
                body = body.child(self.render_permission(*request, always.as_ref(), p, cx));
            }
            if let Some(g) = &tool.guardian {
                body = body.child(self.render_guardian(&tool.id, g, p, cx));
            }
            body = body.child(self.render_tool_output(tool, depth, p));
            if !tool.subagents.is_empty() {
                body = body.child(self.render_subagents(row, tool, depth, p, window, cx));
            }
        }
        div().w_full().flex().flex_col().gap(rems(0.375)).child(header).when(open && has_body, |d| d.child(body)).into_any_element()
    }

    fn render_tool_detail(&self, tool: &ToolView, depth: usize, p: &DeckPalette) -> AnyElement {
        let id = format!("tool-{}-{depth}-detail", tool.id);
        let copyable = |text: &String, label: Option<&str>| {
            div()
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .when_some(label.map(str::to_string), |d, l| d.child(div().text_xs().text_color(p.chat_fg3).child(l)))
                        .child(div().flex_1())
                        .child(copy_button(SharedString::from(format!("{id}-copy")), hash_key("detail", text), text.clone(), p)),
                )
                .child(mono_box(SharedString::from(id.clone()), text.clone(), false, p))
                .into_any_element()
        };
        match &tool.detail {
            ToolDetail::None => div().into_any_element(),
            ToolDetail::EditDiff(diff) => div()
                .flex()
                .flex_col()
                .gap_1()
                .child(div().text_xs().text_color(p.chat_fg3).child(format!("+{} -{}", diff.added, diff.removed)))
                .child(diff_box(SharedString::from(id.clone()), &diff.lines, diff.truncated, false, p))
                .into_any_element(),
            ToolDetail::UnifiedDiff(summary) => div()
                .flex()
                .flex_col()
                .gap_1()
                .when_some(summary.summary, |d, s| d.child(div().text_xs().text_color(p.chat_fg3).child(s.label())))
                .child(diff_box(SharedString::from(id.clone()), &summary.view.lines, summary.view.truncated, true, p))
                .into_any_element(),
            ToolDetail::WriteFile(text) => copyable(text, Some("Content")),
            ToolDetail::ShellCommand(text) => copyable(text, Some("Command")),
            ToolDetail::SubagentPrompt(text) => div()
                .debug_selector({
                    let id = id.clone();
                    move || format!("chat-prompt-{id}")
                })
                .max_w(rems(PROSE_MOST_REMS))
                .text_size(rems(0.9))
                .line_height(relative(CHAT_LINE_HEIGHT))
                .text_color(p.chat_fg2)
                .child(text.clone())
                .into_any_element(),
            ToolDetail::Json(text) => copyable(text, None),
        }
    }

    fn render_tool_output(&self, tool: &ToolView, depth: usize, p: &DeckPalette) -> AnyElement {
        let id = SharedString::from(format!("tool-{}-{depth}-out", tool.id));
        match &tool.output {
            ToolOutput::None => div().into_any_element(),
            ToolOutput::Verdict(text) => div().text_xs().text_color(p.chat_fg3).child(format!("→ {text}")).into_any_element(),
            ToolOutput::Block { text, error } => mono_box(id, text.clone(), *error, p).into_any_element(),
            ToolOutput::Live(text) => mono_box(id, text.clone(), false, p).opacity(0.9).into_any_element(),
        }
    }

    fn render_subagents(&self, row: usize, tool: &ToolView, depth: usize, p: &DeckPalette, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let mut list = div().flex().flex_col().gap(rems(0.25)).pl_3().border_l_1().border_color(p.chat_line);
        if tool.subagent_earlier > 0 {
            list = list.child(div().text_xs().text_color(p.chat_fg3).child(format!("⋮ {} earlier steps", tool.subagent_earlier)));
        }
        for step in &tool.subagents {
            list = match step {
                SubView::Tool(child) => list.child(self.render_tool(row, child, depth + 1, p, window, cx)),
                SubView::Said(text) => list.child(div().text_size(rems(0.875)).text_color(p.chat_fg2).child(text.clone())),
            };
        }
        let steps = tool.subagents.len() + tool.subagent_earlier;
        div()
            .flex()
            .flex_col()
            .gap_1()
            .child(div().text_xs().text_color(p.chat_fg3).child(format!("Subagent · {}", steps_words(steps as f64))))
            .child(list)
            .into_any_element()
    }

    fn render_roster(&self, key: ItemKey, roster: &SwarmRoster, p: &DeckPalette) -> AnyElement {
        let open_board = self.callbacks.open_swarm_board.clone();
        let words: Vec<&'static str> = roster.members.iter().map(|m| swarm_word(m, roster.ended)).collect();
        let working = words.iter().filter(|w| **w == "working").count();
        let members = roster.members.iter().zip(words.iter().copied()).enumerate().map(|(i, (m, word))| {
            let failed = m.failed && word != "stopped";
            let state_fg = if failed {
                p.chat_red
            } else if word == "working" {
                p.chat_accent
            } else {
                p.chat_fg2
            };
            let activity = (word == "working" && !m.activity.is_empty()).then(|| m.activity.clone());
            div()
                .id(SharedString::from(format!("roster-{key}-m-{i}")))
                .flex()
                .flex_col()
                .min_w_0()
                .pt_2()
                .border_t_1()
                .border_color(p.chat_line)
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_baseline()
                        .gap_x(rems(0.625))
                        .child(div().font_weight(FontWeight::SEMIBOLD).text_color(p.chat_fg).child(m.name.clone()))
                        .when(!m.role.is_empty(), |d| d.child(div().text_color(p.chat_fg3).child(m.role.clone())))
                        .child(div().text_color(state_fg).child(roster_state(word, m.failed)))
                        .child(div().text_color(p.chat_fg3).child(steps_words(m.steps))),
                )
                .when_some(activity, |d, a| {
                    let tip = a.clone();
                    d.child(div().truncate().text_color(p.chat_fg2).child(a)).tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
                })
        });
        div()
            .w_full()
            .flex()
            .flex_col()
            .gap_2()
            .px_4()
            .py_3()
            .rounded(rems(0.875))
            .bg(p.chat_raised)
            .text_size(rems(0.9))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_baseline()
                    .gap_x(rems(0.625))
                    .child(div().font_weight(FontWeight::SEMIBOLD).text_color(p.chat_fg).child("Swarm"))
                    .when(!roster.title.is_empty(), |d| d.child(div().min_w_0().text_color(p.chat_fg).child(roster.title.clone())))
                    .child(div().flex_1())
                    .child(div().whitespace_nowrap().text_color(p.chat_fg3).child(roster_count(roster.members.len(), working)))
                    .child(
                        small_button(SharedString::from(format!("roster-{key}-board")), "Open board", p)
                            .tooltip(|window, cx| Tooltip::new("Open the live swarm board (Alt+S)").build(window, cx))
                            .on_click(move |_, _, _| open_board(None)),
                    ),
            )
            .when(roster.members.is_empty(), |d| d.child(div().text_color(p.chat_fg3).child("No members yet")))
            .children(members)
            .into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
    fn render_post(&self, row: usize, key: ItemKey, post: &SwarmPost, folds: bool, gist: &str, p: &DeckPalette, cx: &mut Context<Self>) -> AnyElement {
        let open_key = format!("post:{key}");
        let open = !folds || self.is_open(&open_key, false);
        let tip = post.at_ms.map(full_time).filter(|t| !t.is_empty());
        let channels = post_channels(&post.text);
        let open_board = self.callbacks.open_swarm_board.clone();
        let agent = if post.agent.is_empty() { "unnamed".to_string() } else { post.agent.clone() };
        let fold_key = open_key.clone();
        div()
            .w_full()
            .min_w_0()
            .flex()
            .flex_col()
            .gap_1()
            .pl(rems(0.875))
            .border_l_2()
            .border_color(p.chat_edge)
            .child(
                div()
                    .id(SharedString::from(format!("post-{key}-head")))
                    .flex()
                    .items_baseline()
                    .gap_2()
                    .text_size(rems(0.875))
                    .child(div().font_weight(FontWeight::SEMIBOLD).text_color(p.chat_fg).child(agent))
                    .child(div().text_color(p.chat_fg3).child(format!("#{}", post.seq)))
                    .when_some(tip, |d, tip| d.tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))),
            )
            .when(folds, |d| {
                d.child(
                    div()
                        .id(SharedString::from(format!("post-{key}-fold")))
                        .flex()
                        .items_center()
                        .gap_2()
                        .min_w_0()
                        .cursor_pointer()
                        .child(div().text_color(p.chat_fg3).child(chevron(open)))
                        .when(!open, |d| d.child(div().min_w_0().truncate().text_color(p.chat_fg2).child(gist.to_string())))
                        .child(div().flex_none().text_size(rems(0.875)).text_color(p.chat_fg3).hover(|s| s.text_color(p.chat_fg2)).child(if open { "show less" } else { "show all" }))
                        .owns_press()
                        .on_click(cx.listener(move |this, _, _, cx| this.toggle_open(fold_key.clone(), false, row, cx))),
                )
            })
            .when(open, |d| d.child(div().min_w_0().child(self.markdown_view(Some(key), format!("post-{key}"), &post.text, p))))
            .when(!channels.is_empty(), |d| {
                d.child(div().flex().flex_wrap().gap_1().children(channels.into_iter().enumerate().map(|(i, ch)| {
                    let open_board = open_board.clone();
                    let target = ch.clone();
                    div()
                        .id(SharedString::from(format!("post-{key}-ch-{i}")))
                        .px(rems(0.5))
                        .rounded_full()
                        .bg(p.chat_tint)
                        .text_xs()
                        .text_color(p.chat_fg2)
                        .cursor_pointer()
                        .hover(|s| s.bg(p.chat_tint_strong).text_color(p.chat_fg))
                        .child(format!("#{ch}"))
                        .owns_press()
                        .on_click(move |_, _, _| open_board(Some(target.clone())))
                })))
            })
            .into_any_element()
    }
}

fn overview_asking(model: &sd_chat_core::model::ChatModel, key: ItemKey) -> bool {
    match model.item(key).map(|i| &i.body) {
        Some(sd_chat_core::model::ItemBody::ToolRun(list)) => list.iter().any(|&i| model.asks(i)),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use sd_chat_core::display::RunState;
    use sd_chat_core::model::SwarmMember;

    use super::*;

    #[test]
    fn a_rewind_is_armed_for_eight_seconds_then_the_next_click_starts_over() {
        let arm = RewindArm::arm(7, "Confirm rewind (2 files, +3 -1)", 1_000);
        assert_eq!(arm.expires_at, 1_000 + ARMED_REWIND_MS);
        assert!(arm.confirms(7, 1_000));
        assert!(arm.confirms(7, 1_000 + ARMED_REWIND_MS - 1));
        assert!(!arm.confirms(8, 2_000));
        assert!(arm.expired(1_000 + ARMED_REWIND_MS));
        assert!(!arm.confirms(7, 1_000 + ARMED_REWIND_MS));
        assert_eq!(arm.remaining(1_000 + 3_000), ARMED_REWIND_MS - 3_000);
        assert_eq!(arm.remaining(1_000 + ARMED_REWIND_MS + 5), 0);
    }

    #[test]
    fn a_post_names_its_channels_but_not_post_numbers() {
        assert_eq!(post_channels("see #42 and #design, also #ops-alerts. #design again"), vec!["design", "ops-alerts"]);
        assert!(post_channels("issue#12 a#b").is_empty());
    }

    const HINT: &str = "Run /swarm board (default shortcut alt+s) to open the live board.";

    #[test]
    fn the_open_board_hint_is_found_on_any_line_or_paragraph_of_a_reply() {
        assert!(mentions_open_board(HINT));
        assert!(mentions_open_board(&format!("Swarm started with 3 members.\n\n{HINT}\n\nI'll report back.")));
        assert!(mentions_open_board(&format!("Started.\r\n{HINT}")));
        assert!(mentions_open_board("Done.\n\nRun /swarm board (default shortcut alt+s)\nto open the live board."));
        assert!(!mentions_open_board("Run /swarm board later, maybe."));
        assert!(!mentions_open_board("Nothing to see here."));
    }

    fn message(image_count: usize, doc_count: usize, audio_count: usize) -> UserMessage {
        UserMessage {
            text: String::new(),
            images: Vec::new(),
            docs: Vec::new(),
            audios: Vec::new(),
            image_count,
            doc_count,
            audio_count,
            pending: false,
            confirmed: true,
            settled: true,
            uuid: String::new(),
            turn_id: String::new(),
            history: false,
            at_ms: None,
        }
    }

    #[test]
    fn a_user_message_says_what_it_carries_as_chat_js_does() {
        assert_eq!(attachment_words(&message(1, 1, 1), 0), vec!["1 image attached", "1 PDF attached", "1 audio attached"]);
        assert_eq!(attachment_words(&message(3, 2, 4), 0), vec!["3 images attached", "2 PDFs attached", "4 audio files attached"]);
        assert!(attachment_words(&message(0, 0, 0), 0).is_empty());
        assert!(attachment_words(&message(2, 0, 0), 2).is_empty(), "previews shown say it themselves");
        let mut named = message(0, 1, 1);
        named.docs.push("spec.pdf".into());
        named.audios.push("memo.m4a".into());
        assert!(attachment_words(&named, 0).is_empty(), "named chips say it themselves");
    }

    fn member(name: &str, state: &str, failed: bool, steps: f64, activity: &str) -> SwarmMember {
        SwarmMember { name: name.into(), role: String::new(), state: state.into(), activity: activity.into(), steps, failed }
    }

    #[test]
    fn a_roster_counts_its_members_and_who_is_at_work() {
        assert_eq!(roster_count(0, 0), "0 members");
        assert_eq!(roster_count(1, 0), "1 member");
        assert_eq!(roster_count(3, 2), "3 members, 2 working");
        assert_eq!(steps_words(1.0), "1 step");
        assert_eq!(steps_words(0.0), "0 steps");
        assert_eq!(steps_words(12.0), "12 steps");
        assert_eq!(roster_state("working", true), "working, last step failed");
        assert_eq!(roster_state("waiting", false), "waiting");
        assert_eq!(roster_state("stopped", true), "stopped", "a stopped member's last failure is not news");
        let killed = member("a", "killed", true, 1.0, "");
        assert_eq!(roster_state(swarm_word(&killed, false), killed.failed), "stopped");
        let ended = member("b", "working", true, 2.0, "reading");
        assert_eq!(roster_state(swarm_word(&ended, true), ended.failed), "stopped");
    }

    fn overview(asking: bool, running: bool, failed: usize) -> RunOverview {
        RunOverview {
            going: 0,
            words: "3 calls".into(),
            breakdown: String::new(),
            about: String::new(),
            failed,
            asking,
            running,
            state: RunState::Done,
        }
    }

    #[test]
    fn a_run_says_answer_required_then_running_then_how_many_failed() {
        assert_eq!(run_word(&overview(true, true, 1)), Some(("answer required".into(), RunWord::Asking)));
        assert_eq!(run_word(&overview(false, true, 1)), Some(("running".into(), RunWord::Running)));
        assert_eq!(run_word(&overview(false, false, 2)), Some(("2 failed".into(), RunWord::Failed)));
        assert_eq!(run_word(&overview(false, false, 0)), None);
    }

    #[test]
    fn an_edit_line_puts_a_space_after_its_sign_and_a_unified_line_keeps_its_own() {
        let add = DiffLine { kind: DiffKind::Add, text: "let x = 1;".into() };
        let del = DiffLine { kind: DiffKind::Del, text: "let x = 0;".into() };
        let same = DiffLine { kind: DiffKind::Same, text: "fn main() {".into() };
        assert_eq!(diff_line_text(&add, false), "+ let x = 1;");
        assert_eq!(diff_line_text(&del, false), "- let x = 0;");
        assert_eq!(diff_line_text(&same, false), format!("{} fn main() {{", DiffKind::Same.op()));
        let raw = DiffLine { kind: DiffKind::Add, text: "+let x = 1;".into() };
        assert_eq!(diff_line_text(&raw, true), "+let x = 1;");
    }

    #[test]
    fn a_tool_state_is_quiet_unless_it_failed_or_asks() {
        let p = DeckPalette::dark();
        assert_eq!(state_color(ToolState::Running, &p), p.chat_fg3);
        assert_eq!(state_color(ToolState::Waiting, &p), p.chat_fg3);
        assert_eq!(state_color(ToolState::Done, &p), p.chat_fg3);
        assert_eq!(state_color(ToolState::Stopped, &p), p.chat_fg3);
        assert_eq!(state_color(ToolState::Denied, &p), p.chat_red);
        assert_eq!(state_color(ToolState::Error, &p), p.chat_red);
        assert_eq!(state_color(ToolState::Asking, &p), p.chat_amber);
    }

    #[test]
    fn rich_text_takes_the_chat_palette_and_code_sits_a_step_off_its_surface() {
        let p = DeckPalette::dark();
        let flat = chat_markdown_style(&p, false);
        assert_eq!(flat.foreground(), p.chat_fg);
        assert_eq!(flat.muted_foreground(), p.chat_fg2);
        assert_eq!(flat.link(), p.chat_accent);
        assert_eq!(flat.border(), p.chat_line);
        assert_eq!(flat.code_background(), p.chat_raised);
        assert_eq!(flat.selection(), with_alpha(p.chat_accent, 0.38));
        assert!(flat.is_dark());
        assert_eq!(flat.code_block().background.clone(), Some(p.chat_raised.into()));
        assert_eq!(flat.code_block().border_widths.left, Some(px(0.).into()));
        assert_eq!(flat.code_block().padding.top, Some(rems(1.9).into()), "the language and Copy sit above line one");
        assert_eq!(flat.table().overflow.x, Some(Overflow::Scroll));
        assert_eq!(flat.table().border_widths.top, Some(px(0.).into()));
        assert_eq!(flat.table_head().background.clone(), Some(gpui_kit::transparent_black().into()));
        assert_eq!(flat.table_head().text.color, Some(p.chat_fg2));
        assert_eq!(flat.inline_code().background_color, Some(p.chat_tint));
        assert_eq!(flat.blockquote_style().border_widths.left, Some(px(3.).into()));
        assert_eq!(flat.blockquote_style().border_color, Some(p.chat_edge));
        assert_eq!(flat.heading(1).text.font_size, Some(rems(1.3).into()));
        assert_eq!(flat.heading(2).text.font_size, Some(rems(1.18).into()));
        assert_eq!(flat.heading(4).text.font_size, Some(rems(1.05).into()));
        assert_eq!(flat.heading(1).text.color, Some(p.chat_fg));

        let raised = chat_markdown_style(&p, true);
        assert_eq!(raised.code_background(), p.chat_tint);
        assert_eq!(raised.code_block().background.clone(), Some(p.chat_tint.into()));
        assert!(!chat_markdown_style(&DeckPalette::light(), false).is_dark());
    }
}
