use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::Arc;

use gpui_kit::component::text::{MarkdownExtensions, TextView};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::prelude::*;
use gpui_kit::{AnyElement, Div, FontWeight, Hsla, Image, ImageSource, ObjectFit, SharedString, Stateful, Window, div, img, px, relative};
use sd_chat_core::diff::{DiffKind, DiffLine};
use sd_chat_core::display::{DisplayBlock, Interaction, RunOverview, RunState, SubView, ToolDetail, ToolOutput, ToolState, ToolView};
use sd_chat_core::model::{ARMED_REWIND_MS, ItemKey, Note, NoteKind, SwarmPost, SwarmRoster, TextBlock, Tone, UserMessage, swarm_word};
use sd_chat_core::slash::is_open_board_hint;

use super::transcript::CODE_LINE_HEIGHT;
use super::{ChatView, copy_text, now_ms, was_copied};
use crate::state::AppCommand;
use crate::theme::{DeckPalette, mono_font};

const BOX_MOST: f32 = 340.0;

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

pub(super) fn small_button(id: impl Into<SharedString>, label: impl Into<SharedString>, p: &DeckPalette) -> Stateful<Div> {
    div()
        .id(id.into())
        .px_2()
        .py(px(2.))
        .rounded_sm()
        .border_1()
        .border_color(p.chat_line)
        .text_xs()
        .text_color(p.chat_fg2)
        .cursor_pointer()
        .hover(|s| s.bg(p.chat_over).text_color(p.chat_fg))
        .child(label.into())
}

pub(super) fn primary_button(id: impl Into<SharedString>, label: impl Into<SharedString>, p: &DeckPalette) -> Stateful<Div> {
    div()
        .id(id.into())
        .px_3()
        .py_1()
        .rounded_md()
        .bg(p.chat_accent)
        .text_sm()
        .text_color(p.chat_onaccent)
        .font_weight(FontWeight::MEDIUM)
        .cursor_pointer()
        .hover(|s| s.opacity(0.9))
        .child(label.into())
}

pub(super) fn plain_button(id: impl Into<SharedString>, label: impl Into<SharedString>, p: &DeckPalette) -> Stateful<Div> {
    div()
        .id(id.into())
        .px_3()
        .py_1()
        .rounded_md()
        .border_1()
        .border_color(p.chat_edge)
        .text_sm()
        .text_color(p.chat_fg)
        .cursor_pointer()
        .hover(|s| s.bg(p.chat_over))
        .child(label.into())
}

pub(super) fn copy_button(id: impl Into<SharedString>, key: String, text: String, p: &DeckPalette) -> Stateful<Div> {
    let label = if was_copied(&key) { "Copied" } else { "Copy" };
    small_button(id, label, p).on_click(move |_, _, cx| copy_text(key.clone(), text.clone(), cx))
}

fn mono_box(id: impl Into<SharedString>, text: String, error: bool, p: &DeckPalette) -> Stateful<Div> {
    div()
        .id(id.into())
        .w_full()
        .max_h(px(BOX_MOST))
        .overflow_scroll()
        .rounded_md()
        .border_1()
        .border_color(if error { p.chat_red } else { p.chat_line })
        .bg(p.chat_raised)
        .px_2()
        .py_1()
        .font_family(mono_font())
        .text_sm()
        .line_height(relative(CODE_LINE_HEIGHT))
        .text_color(if error { p.chat_red } else { p.chat_fg2 })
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
        let text = if raw { l.text.clone() } else { format!("{}{}", l.kind.op(), l.text) };
        div().px_2().whitespace_nowrap().text_color(fg).when_some(bg, |d, bg| d.bg(bg)).child(text)
    });
    div()
        .flex()
        .flex_col()
        .w_full()
        .child(
            div()
                .id(id.into())
                .w_full()
                .max_h(px(BOX_MOST))
                .overflow_scroll()
                .rounded_md()
                .border_1()
                .border_color(p.chat_line)
                .bg(p.chat_raised)
                .py_1()
                .font_family(mono_font())
                .text_sm()
                .line_height(relative(CODE_LINE_HEIGHT))
                .child(div().flex().flex_col().min_w_full().children(rows)),
        )
        .when(truncated > 0, |d| d.child(div().text_xs().text_color(p.chat_fg3).child(format!("… {truncated} more lines not shown"))))
}

fn state_color(state: ToolState, p: &DeckPalette) -> Hsla {
    match state {
        ToolState::Asking | ToolState::Denied => p.chat_amber,
        ToolState::Running | ToolState::Waiting => p.chat_accent,
        ToolState::Error => p.chat_red,
        ToolState::Stopped | ToolState::Done => p.chat_fg3,
    }
}

fn chevron(open: bool) -> &'static str {
    if open { "▾" } else { "▸" }
}

impl ChatView {
    pub(super) fn markdown_view(&self, id: String, text: &str, p: &DeckPalette) -> TextView {
        let sink = self.sink.clone();
        let palette = *p;
        TextView::markdown(SharedString::from(id), SharedString::from(text.to_string()))
            .selectable(true)
            .markdown_extensions(MarkdownExtensions::default().raw_html(false))
            .image_source(|_| ImageSource::from(Arc::new(Image::empty())))
            .on_link_click(move |url, _, _, _| sink(AppCommand::OpenLink(url.to_string())))
            .code_block_actions(move |block, _, _| {
                let code = block.code().to_string();
                let key = hash_key("code", &code);
                let lang = block.lang().filter(|l| !l.is_empty());
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .when_some(lang, |d, lang| d.child(div().text_xs().text_color(palette.chat_fg3).child(lang)))
                    .child(copy_button(SharedString::from(format!("{key}-btn")), key, code, &palette))
            })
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
        let group = SharedString::from(format!("user-{key}"));
        let armed = armed.filter(|_| self.rewind.as_ref().is_some_and(|r| r.confirms(key, now_ms()))).map(str::to_string);
        let chip = |text: String| {
            div().px_2().py(px(1.)).rounded_full().border_1().border_color(p.chat_line).text_xs().text_color(p.chat_fg2).child(text)
        };
        let plural = |n: usize, one: &str| if n == 1 { format!("1 {one}") } else { format!("{n} {one}s") };

        let mut chips: Vec<AnyElement> = Vec::new();
        for name in &message.docs {
            chips.push(chip(format!("PDF · {name}")).into_any_element());
        }
        for name in &message.audios {
            chips.push(chip(format!("AUDIO · {name}")).into_any_element());
        }
        let shown_images = message.images.iter().filter(|id| self.previews.contains_key(*id)).count();
        if shown_images == 0 && message.image_count > 0 {
            chips.push(chip(format!("{} attached", plural(message.image_count, "image"))).into_any_element());
        }
        if message.docs.is_empty() && message.doc_count > 0 {
            chips.push(chip(format!("{} attached", plural(message.doc_count, "document"))).into_any_element());
        }
        if message.audios.is_empty() && message.audio_count > 0 {
            chips.push(chip(format!("{} attached", plural(message.audio_count, "audio file"))).into_any_element());
        }

        let images = message.images.iter().filter_map(|id| self.previews.get(id)).enumerate().map(|(i, image)| {
            img(image.clone())
                .id(SharedString::from(format!("user-{key}-img-{i}")))
                .max_h(px(160.))
                .max_w(px(240.))
                .rounded_md()
                .object_fit(ObjectFit::Contain)
        });

        let text = message.text.clone();
        let mut actions = div()
            .flex()
            .gap_1()
            .opacity(if armed.is_some() { 1.0 } else { 0.0 })
            .group_hover(group.clone(), |s| s.opacity(1.0))
            .child(copy_button(SharedString::from(format!("user-{key}-copy")), format!("msg:{key}"), text.clone(), p));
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

        div()
            .w_full()
            .flex()
            .justify_end()
            .child(
                div()
                    .group(group)
                    .max_w(relative(0.80))
                    .flex()
                    .flex_col()
                    .items_end()
                    .gap_1()
                    .when(shown_images > 0, |d| d.child(div().flex().flex_wrap().justify_end().gap_1().children(images)))
                    .when(!text.is_empty(), |d| {
                        d.child(
                            div()
                                .px(px(16. * self.zoom))
                                .py(px(10. * self.zoom))
                                .rounded(px(14. * self.zoom))
                                .border_1()
                                .when(message.pending, |d| d.border_dashed().border_color(p.chat_edge).text_color(p.chat_fg2))
                                .when(!message.pending, |d| d.bg(p.chat_raised).border_color(gpui_kit::transparent_black()).text_color(p.chat_fg))
                                .child(text),
                        )
                    })
                    .when(!chips.is_empty(), |d| d.child(div().flex().flex_wrap().justify_end().gap_1().children(chips)))
                    .child(actions),
            )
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
        let group = SharedString::from(format!("asst-{key}"));
        let hint = is_open_board_hint(&block.text) && self.can_swarm_board();
        let open_board = self.callbacks.open_swarm_board.clone();
        div()
            .group(group.clone())
            .w_full()
            .flex()
            .flex_col()
            .gap_1()
            .text_color(p.chat_fg)
            .child(self.markdown_view(format!("md-{key}"), &block.text, p))
            .when(hint, |d| {
                d.child(div().flex().child(small_button(SharedString::from(format!("asst-{key}-board")), "Open board", p).on_click(move |_, _, _| open_board(None))))
            })
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .opacity(0.0)
                    .group_hover(group, |s| s.opacity(1.0))
                    .child(copy_button(SharedString::from(format!("asst-{key}-copy")), format!("msg:{key}"), block.text.clone(), p))
                    .when(block.partial, |d| {
                        d.opacity(1.0).child(div().px_2().rounded_full().bg(p.chat_over).text_xs().text_color(p.chat_fg3).child("partial"))
                    }),
            )
            .into_any_element()
    }

    fn render_thinking(&self, row: usize, key: ItemKey, block: &TextBlock, gist: &str, p: &DeckPalette, cx: &mut Context<Self>) -> AnyElement {
        let open_key = format!("think:{key}");
        let open = self.is_open(&open_key, false);
        div()
            .w_full()
            .flex()
            .flex_col()
            .gap_1()
            .child(
                div()
                    .id(SharedString::from(format!("think-{key}")))
                    .flex()
                    .items_center()
                    .gap_2()
                    .text_sm()
                    .text_color(p.chat_fg3)
                    .cursor_pointer()
                    .hover(|s| s.text_color(p.chat_fg2))
                    .child(chevron(open))
                    .child(div().font_weight(FontWeight::MEDIUM).child("Thinking"))
                    .when(!open && !gist.is_empty(), |d| d.child(div().min_w_0().flex_1().truncate().child(gist.to_string())))
                    .on_click(cx.listener(move |this, _, _, cx| this.toggle_open(open_key.clone(), false, row, cx))),
            )
            .when(open, |d| {
                d.child(
                    div()
                        .pl_4()
                        .border_l_1()
                        .border_color(p.chat_line)
                        .font_family(mono_font())
                        .text_sm()
                        .line_height(relative(CODE_LINE_HEIGHT))
                        .text_color(p.chat_fg2)
                        .child(block.text.clone()),
                )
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
            .px_2()
            .py_1()
            .rounded_md()
            .text_sm()
            .when(error, |d| d.bg(p.chat_red.opacity(0.1)).border_1().border_color(p.chat_red.opacity(0.4)).text_color(p.chat_red))
            .when(!error, |d| d.text_color(p.chat_fg3))
            .when(boundary, |d| d.border_t_1().border_color(p.chat_line))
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
        let accent = match overview.state {
            RunState::Asking => Some(p.chat_amber),
            RunState::Failed => Some(p.chat_red),
            RunState::Running => Some(p.chat_accent),
            RunState::Done => None,
        };
        let going = tools.iter().find(|t| t.idx == overview.going);
        let summary = if overview.running || overview.asking {
            going.map(|t| format!("{} {}", t.name, t.brief)).unwrap_or_default()
        } else if !overview.about.is_empty() {
            overview.about.clone()
        } else {
            overview.breakdown.clone()
        };
        let failed = (overview.failed > 0).then(|| format!("{} failed", overview.failed));
        let mut body = div().flex().flex_col().gap_1().pl_4().border_l_1().border_color(p.chat_line);
        if open {
            for tool in tools {
                body = body.child(self.render_tool(row, tool, 0, p, window, cx));
            }
        }
        div()
            .w_full()
            .flex()
            .flex_col()
            .gap_1()
            .child(
                div()
                    .id(SharedString::from(format!("run-{key}")))
                    .flex()
                    .items_center()
                    .gap_2()
                    .text_sm()
                    .text_color(p.chat_fg2)
                    .cursor_pointer()
                    .hover(|s| s.text_color(p.chat_fg))
                    .child(chevron(open))
                    .when_some(accent, |d, c| d.child(div().size(px(6.)).rounded_full().bg(c)))
                    .child(div().font_weight(FontWeight::MEDIUM).child(overview.words.clone()))
                    .child(div().min_w_0().flex_1().truncate().text_color(p.chat_fg3).child(summary))
                    .when_some(failed, |d, f| d.child(div().text_color(p.chat_red).child(f)))
                    .when(overview.asking, |d| d.child(div().text_color(p.chat_amber).child("answer required")))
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
            || tool.guardian.is_some()
            || !tool.live_step.is_empty();
        let name = if tool.is_server_tool && tool.name == "advisor" { "Advisor".to_string() } else { tool.name.clone() };
        let tool_id = tool.id.clone();
        let header = div()
            .id(SharedString::from(format!("tool-{}-{depth}", tool.id)))
            .flex()
            .items_center()
            .gap_2()
            .text_sm()
            .text_color(p.chat_fg2)
            .when(has_body, |d| d.cursor_pointer().hover(|s| s.text_color(p.chat_fg)))
            .child(div().w(px(10.)).child(if has_body { chevron(open) } else { "·" }))
            .child(div().font_weight(FontWeight::MEDIUM).font_family(mono_font()).child(name))
            .child(
                div()
                    .min_w_0()
                    .flex_1()
                    .truncate()
                    .text_color(if tool.brief_is_prose { p.chat_fg2 } else { p.chat_fg3 })
                    .when(!tool.brief_is_prose, |d| d.font_family(mono_font()))
                    .child(tool.brief.clone()),
            )
            .when_some(word, |d, w| d.child(div().text_color(color).child(w)))
            .when(has_body, |d| {
                d.on_click(cx.listener(move |this, _, _, cx| {
                    let auto = this.model.tool_index(&tool_id).is_some_and(|i| this.model.asks(i));
                    this.toggle_open(format!("tool:{tool_id}"), auto, row, cx);
                }))
            });

        let mut body = div().flex().flex_col().gap_1().pl_4();
        if open && has_body {
            body = body.child(self.render_tool_detail(tool, depth, p));
            if let Interaction::Permission { request, always } = &tool.interaction {
                body = body.child(self.render_permission(*request, always.as_ref(), p, cx));
            }
            if let Some(g) = &tool.guardian {
                body = body.child(self.render_guardian(&tool.id, g, p, cx));
            }
            body = body.child(self.render_tool_output(tool, depth, p));
            if !tool.live_step.is_empty() {
                body = body.child(div().text_xs().italic().text_color(p.chat_fg3).child(tool.live_step.clone()));
            }
            if !tool.subagents.is_empty() {
                body = body.child(self.render_subagents(row, tool, depth, p, window, cx));
            }
        }
        div().w_full().flex().flex_col().gap_1().child(header).when(open && has_body, |d| d.child(body)).into_any_element()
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
            ToolDetail::SubagentPrompt(text) => copyable(text, Some("Prompt")),
            ToolDetail::Json(text) => copyable(text, None),
        }
    }

    fn render_tool_output(&self, tool: &ToolView, depth: usize, p: &DeckPalette) -> AnyElement {
        let id = SharedString::from(format!("tool-{}-{depth}-out", tool.id));
        match &tool.output {
            ToolOutput::None => div().into_any_element(),
            ToolOutput::Verdict(text) => div().text_xs().text_color(p.chat_fg3).child(format!("→ {text}")).into_any_element(),
            ToolOutput::Block { text, error } => mono_box(id, text.clone(), *error, p).into_any_element(),
            ToolOutput::Live(text) => mono_box(id, text.clone(), false, p).into_any_element(),
        }
    }

    fn render_subagents(&self, row: usize, tool: &ToolView, depth: usize, p: &DeckPalette, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let mut list = div().flex().flex_col().gap_1().pl_3().border_l_2().border_color(p.chat_line);
        if tool.subagent_earlier > 0 {
            list = list.child(div().text_xs().text_color(p.chat_fg3).child(format!("⋮ {} earlier steps", tool.subagent_earlier)));
        }
        for step in &tool.subagents {
            list = match step {
                SubView::Tool(child) => list.child(self.render_tool(row, child, depth + 1, p, window, cx)),
                SubView::Said(text) => list.child(div().text_xs().text_color(p.chat_fg2).child(text.clone())),
            };
        }
        div()
            .flex()
            .flex_col()
            .gap_1()
            .child(div().text_xs().text_color(p.chat_fg3).child(format!("Subagent · {} steps", tool.subagents.len() + tool.subagent_earlier)))
            .child(list)
            .into_any_element()
    }

    fn render_roster(&self, key: ItemKey, roster: &SwarmRoster, p: &DeckPalette) -> AnyElement {
        let open_board = self.callbacks.open_swarm_board.clone();
        let members = roster.members.iter().map(|m| {
            let word = swarm_word(m, roster.ended);
            let color = match word {
                "working" => p.chat_accent,
                "waiting" => p.chat_fg2,
                _ => p.chat_fg3,
            };
            div()
                .flex()
                .items_center()
                .gap_2()
                .text_xs()
                .child(div().size(px(6.)).rounded_full().bg(if m.failed { p.chat_red } else { color }))
                .child(div().font_weight(FontWeight::MEDIUM).text_color(p.chat_fg).child(m.name.clone()))
                .child(div().text_color(p.chat_fg3).child(m.role.clone()))
                .child(div().min_w_0().flex_1().truncate().text_color(p.chat_fg2).child(m.activity.clone()))
                .child(div().text_color(color).child(word))
                .child(div().text_color(p.chat_fg3).child(format!("{} steps", m.steps)))
        });
        div()
            .w_full()
            .flex()
            .flex_col()
            .gap_1()
            .p_3()
            .rounded_lg()
            .bg(p.chat_raised)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(div().text_sm().font_weight(FontWeight::MEDIUM).child(if roster.title.is_empty() { "Swarm".to_string() } else { roster.title.clone() }))
                    .child(div().flex_1())
                    .child(small_button(SharedString::from(format!("roster-{key}-board")), "Open board", p).on_click(move |_, _, _| open_board(None))),
            )
            .children(members)
            .into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
    fn render_post(&self, row: usize, key: ItemKey, post: &SwarmPost, folds: bool, gist: &str, p: &DeckPalette, cx: &mut Context<Self>) -> AnyElement {
        let open_key = format!("post:{key}");
        let open = !folds || self.is_open(&open_key, false);
        let when = post.at_ms.map(|at| super::transcript::time_label(at, now_ms(), true)).unwrap_or_default();
        let channels = post_channels(&post.text);
        let open_board = self.callbacks.open_swarm_board.clone();
        div()
            .w_full()
            .flex()
            .flex_col()
            .gap_1()
            .p_2()
            .rounded_md()
            .border_l_2()
            .border_color(p.chat_accent)
            .bg(p.chat_raised)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .text_xs()
                    .child(div().font_weight(FontWeight::MEDIUM).text_color(p.chat_fg).child(post.agent.clone()))
                    .child(div().text_color(p.chat_fg3).child(format!("#{}", post.seq)))
                    .child(div().text_color(p.chat_fg3).child(when)),
            )
            .child(if open {
                div().text_sm().child(self.markdown_view(format!("post-{key}"), &post.text, p)).into_any_element()
            } else {
                div().text_sm().text_color(p.chat_fg2).child(gist.to_string()).into_any_element()
            })
            .when(folds, |d| {
                d.child(
                    div()
                        .id(SharedString::from(format!("post-{key}-fold")))
                        .text_xs()
                        .text_color(p.chat_fg3)
                        .cursor_pointer()
                        .hover(|s| s.text_color(p.chat_fg2))
                        .child(if open { "Show less" } else { "Show more" })
                        .on_click(cx.listener(move |this, _, _, cx| this.toggle_open(open_key.clone(), false, row, cx))),
                )
            })
            .when(!channels.is_empty(), |d| {
                d.child(div().flex().flex_wrap().gap_1().children(channels.into_iter().enumerate().map(|(i, ch)| {
                    let open_board = open_board.clone();
                    let target = ch.clone();
                    small_button(SharedString::from(format!("post-{key}-ch-{i}")), format!("#{ch}"), p).on_click(move |_, _, _| open_board(Some(target.clone())))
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
}
