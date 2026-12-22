use std::collections::{HashMap, HashSet};

use gpui_kit::component::Sizable;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::prelude::*;
use gpui_kit::{AnyElement, App, Entity, Focusable as _, FontWeight, HighlightStyle, SharedString, StyledText, Subscription, Window, div, px, rems};
use sd_chat_core::display::{AlwaysOffer, Interaction, ToolView};
use sd_chat_core::model::{ChatModel, Decision, Guardian, ItemBody, ReqIdx, ToolIdx};
use sd_chat_core::wire::{Wire, claude_modes};
use serde_json::{Map, Value, json};

use super::{ChatView, OwnsPress as _};
use super::blocks::{plain_button, primary_button, small_button};
use crate::theme::DeckPalette;

const KEEP_PLANNING: &str = "The user wants to keep planning. Ask what to change, or revise the plan.";

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Pick {
    pub options: Vec<usize>,
    pub other: String,
}

/// What the person has picked on cards still waiting for an answer, kept across redraws.
#[derive(Default)]
pub(super) struct AskState {
    pub picks: HashMap<String, Vec<Pick>>,
    pub others: HashMap<(String, usize), Entity<InputState>>,
    pub plan_modes: HashMap<String, String>,
    /// Requests (and guardian reviews) answered from here, whose buttons are spent.
    pub sent: HashSet<String>,
    pub subs: Vec<Subscription>,
}

/// A question card's questions: the request's when it has them, else the call's.
pub(super) fn questions_of(model: &ChatModel, idx: ToolIdx) -> Vec<Value> {
    let from = |v: &Value| v.get("questions").and_then(Value::as_array).filter(|q| !q.is_empty()).cloned();
    model.request_of(idx).and_then(|r| from(&r.input)).or_else(|| from(&model.tool(idx).input)).unwrap_or_default()
}

fn text_at<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
}

fn is_multi(q: &Value) -> bool {
    q.get("multiSelect").and_then(Value::as_bool).unwrap_or(false)
}

fn allows_other(q: &Value) -> bool {
    q.get("allowOther").and_then(Value::as_bool) != Some(false)
}

fn options_of(q: &Value) -> Vec<Value> {
    q.get("options").and_then(Value::as_array).cloned().unwrap_or_default()
}

/// Every question has an option picked or words typed.
pub(super) fn answers_ready(questions: &[Value], picks: &[Pick]) -> bool {
    !questions.is_empty() && (0..questions.len()).all(|i| picks.get(i).is_some_and(|p| !p.options.is_empty() || !p.other.is_empty()))
}

/// `chat.js` `questionCard` `send`: what the CLI is told was answered, and the exact picks an elicitation form gets.
pub(super) fn build_answers(questions: &[Value], picks: &[Pick]) -> (Value, Option<Value>) {
    let structured = questions.iter().any(|q| !text_at(q, "key").is_empty() || !text_at(q, "otherKey").is_empty());
    let mut answers = Map::new();
    let mut elicit = structured.then(Map::new);
    for (qi, q) in questions.iter().enumerate() {
        let empty = Pick::default();
        let p = picks.get(qi).unwrap_or(&empty);
        let options = options_of(q);
        let chosen: Vec<&Value> = p.options.iter().filter_map(|&i| options.get(i)).collect();
        let mut words: Vec<String> = chosen.iter().map(|o| text_at(o, "label").to_string()).collect();
        if !p.other.is_empty() {
            words.push(p.other.clone());
        }
        answers.insert(text_at(q, "question").to_string(), Value::String(words.join(", ")));
        if let Some(e) = elicit.as_mut() {
            let (key, other_key) = (text_at(q, "key"), text_at(q, "otherKey"));
            let id_of = |o: &Value| {
                let id = text_at(o, "id");
                Value::String(if id.is_empty() { text_at(o, "label").to_string() } else { id.to_string() })
            };
            if !key.is_empty() && !chosen.is_empty() {
                let value = if is_multi(q) { Value::Array(chosen.iter().map(|o| id_of(o)).collect()) } else { id_of(chosen[0]) };
                e.insert(key.to_string(), value);
            }
            if !other_key.is_empty() && !p.other.is_empty() {
                e.insert(other_key.to_string(), Value::String(p.other.clone()));
            } else if other_key.is_empty() && !key.is_empty() && !p.other.is_empty() && chosen.is_empty() {
                e.insert(key.to_string(), Value::String(p.other.clone()));
            }
        }
    }
    (Value::Object(answers), elicit.map(Value::Object))
}

/// A click on option `option` of question `qi`: a multi-select toggles it, a single-select takes it alone.
pub(super) fn pick_option(picks: &mut Vec<Pick>, qi: usize, option: usize, multi: bool) {
    if picks.len() <= qi {
        picks.resize(qi + 1, Pick::default());
    }
    let p = &mut picks[qi];
    if multi {
        match p.options.iter().position(|&o| o == option) {
            Some(at) => {
                p.options.remove(at);
            }
            None => p.options.push(option),
        }
    } else {
        p.options = vec![option];
        p.other.clear();
    }
}

fn mode_label(model: &ChatModel, mode: &str) -> String {
    model
        .catalog
        .modes
        .iter()
        .chain(claude_modes().iter())
        .find(|m| m.value == mode)
        .map_or_else(|| mode.to_string(), |m| m.label.clone())
}

impl ChatView {
    /// Makes the free-text boxes and persistent markdown states a row needs before it is drawn.
    pub(super) fn prepare_row(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.prepare_markdown_row(ix, cx);
        let Some(&ItemBody::Tool(idx)) = self.model.items().get(ix).map(|i| &i.body) else { return };
        let tool = self.model.tool(idx);
        if tool.name != "AskUserQuestion" || !self.model.request_of(idx).is_some_and(|r| r.open) {
            return;
        }
        let tool_id = tool.id.clone();
        for (qi, q) in questions_of(&self.model, idx).iter().enumerate() {
            if !allows_other(q) || self.asks.others.contains_key(&(tool_id.clone(), qi)) {
                continue;
            }
            let placeholder = if options_of(q).is_empty() { "Type your answer…" } else { "Something else…" };
            let multi = is_multi(q);
            let input = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder));
            let id = tool_id.clone();
            let sub = cx.subscribe_in(&input, window, move |this: &mut ChatView, state, event: &InputEvent, _window, cx| match event {
                InputEvent::Change => {
                    let text = state.read(cx).value().trim().to_string();
                    let picks = this.asks.picks.entry(id.clone()).or_default();
                    if picks.len() <= qi {
                        picks.resize(qi + 1, Pick::default());
                    }
                    if !text.is_empty() && !multi {
                        picks[qi].options.clear();
                    }
                    picks[qi].other = text;
                    cx.notify();
                }
                InputEvent::PressEnter { .. } => this.send_answers(&id, cx),
                _ => {}
            });
            self.asks.others.insert((tool_id.clone(), qi), input);
            self.asks.subs.push(sub);
        }
    }

    /// Only a card still waiting for its answer counts: a spent card's box is no longer drawn.
    pub(super) fn question_box_focused(&self, window: &Window, cx: &App) -> bool {
        self.asks.others.iter().any(|((tool_id, _), input)| {
            let waiting = self
                .model
                .tool_index(tool_id)
                .and_then(|idx| self.model.request_of(idx))
                .is_some_and(|r| r.open && !self.asks.sent.contains(&r.id));
            waiting && input.read(cx).focus_handle(cx).is_focused(window)
        })
    }

    fn send_answers(&mut self, tool_id: &str, cx: &mut Context<Self>) {
        let Some(idx) = self.model.tool_index(tool_id) else { return };
        let Some(req) = self.model.request_of(idx).filter(|r| r.open && !self.asks.sent.contains(&r.id)).cloned() else { return };
        let questions = questions_of(&self.model, idx);
        let picks = self.asks.picks.get(tool_id).cloned().unwrap_or_default();
        if !answers_ready(&questions, &picks) {
            return;
        }
        let (answers, elicit) = build_answers(&questions, &picks);
        if self.send_line(Wire::allow(&req, Some(&answers), &[], elicit.as_ref())) {
            self.asks.sent.insert(req.id);
            cx.notify();
        }
    }

    /// Answers by id, not index: a click runs against the frame last drawn, which can predate a snapshot that
    /// started the conversation over and emptied or refilled the request list.
    pub(super) fn answer_request(&mut self, request_id: &str, line: impl FnOnce(&sd_chat_core::model::Request) -> String, cx: &mut Context<Self>) {
        let Some(req) = self.model.request_by_id(request_id).cloned() else { return };
        if !req.open || self.asks.sent.contains(&req.id) {
            return;
        }
        if self.send_line(line(&req)) {
            self.asks.sent.insert(req.id);
            cx.notify();
        }
    }

    pub(super) fn render_permission(&self, request: ReqIdx, always: Option<&AlwaysOffer>, p: &DeckPalette, cx: &mut Context<Self>) -> AnyElement {
        let req = self.model.request(request);
        let spent = self.asks.sent.contains(&req.id);
        let id = req.id.clone();
        let (allow_id, always_id, deny_id) = (id.clone(), id.clone(), id.clone());
        let mut row = div().flex().flex_wrap().gap_2();
        row = row.child(
            primary_button(SharedString::from(format!("perm-{id}-allow")), "Allow", p)
                .when(spent, |d| d.opacity(0.45))
                .on_click(cx.listener(move |this, _, _, cx| this.answer_request(&allow_id, |r| Wire::allow(r, None, &[], None), cx))),
        );
        if let Some(offer) = always {
            row = row.child(
                plain_button(SharedString::from(format!("perm-{id}-always")), offer.label.clone(), p)
                    .when(spent, |d| d.opacity(0.45))
                    .on_click(cx.listener(move |this, _, _, cx| this.answer_request(&always_id, |r| Wire::allow(r, None, &r.suggestions, None), cx))),
            );
        }
        row = row.child(
            plain_button(SharedString::from(format!("perm-{id}-deny")), "Deny", p)
                .when(spent, |d| d.opacity(0.45))
                .on_click(cx.listener(move |this, _, _, cx| this.answer_request(&deny_id, |r| Wire::deny(r, None), cx))),
        );
        card_shell(p, CardEdge::Edge)
            .debug_selector(move || format!("chat-perm-{id}"))
            .child(div().font_weight(FontWeight::SEMIBOLD).child("Permission required"))
            .when(!req.description.is_empty(), |d| d.child(div().min_w_0().text_color(p.chat_fg2).child(req.description.clone())))
            .when_some(always.filter(|a| !a.detail.is_empty()), |d, a| {
                d.child(
                    div()
                        .flex()
                        .flex_col()
                        .min_w_0()
                        .gap_1()
                        .text_size(rems(0.9))
                        .text_color(p.chat_fg2)
                        .child(format!("{} covers", a.label))
                        .child(div().min_w_0().font_family(crate::theme::chat_mono_font()).text_color(p.chat_fg).child(a.detail.clone())),
                )
            })
            .child(row)
            .into_any_element()
    }

    pub(super) fn render_guardian(&self, tool_id: &str, g: &Guardian, p: &DeckPalette, cx: &mut Context<Self>) -> AnyElement {
        let head = if g.approved {
            "Guardian override approved".to_string()
        } else {
            let status = if g.status.is_empty() { "denied" } else { g.status.as_str() };
            let risk = if g.risk_level.is_empty() { String::new() } else { format!(" ({} risk)", g.risk_level) };
            format!("Guardian {status}{risk}")
        };
        let spent_key = format!("guardian:{}", g.review_id);
        let spent = self.asks.sent.contains(&spent_key);
        let review = g.review_id.clone();
        card_shell(p, CardEdge::Guardian)
            .debug_selector({
                let tool_id = tool_id.to_string();
                move || format!("chat-guardian-{tool_id}")
            })
            .child(div().font_weight(FontWeight::SEMIBOLD).text_color(p.chat_amber).child(head))
            .when(!g.rationale.is_empty(), |d| d.child(div().min_w_0().text_color(p.chat_fg2).child(g.rationale.clone())))
            .when(!g.approved && !g.review_id.is_empty(), |d| {
                d.child(
                    div().flex().child(
                        primary_button(SharedString::from(format!("guardian-{tool_id}")), "Approve anyway", p)
                            .when(spent, |d| d.opacity(0.45))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                let key = format!("guardian:{review}");
                                if !this.asks.sent.contains(&key) && this.send_line(Wire::approve_guardian(&review)) {
                                    this.asks.sent.insert(key);
                                    cx.notify();
                                }
                            })),
                    ),
                )
            })
            .into_any_element()
    }

    /// `AskUserQuestion`, an elicitation and `ExitPlanMode` are cards to read and answer, drawn whole.
    pub(super) fn render_card_tool(&self, row: usize, tool: &ToolView, p: &DeckPalette, _window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        match &tool.interaction {
            Interaction::Question { request, .. } => self.render_question(tool, *request, p, cx),
            Interaction::Plan { request, text, exits } => self.render_plan(row, tool, *request, text, exits, p, cx),
            _ => div().into_any_element(),
        }
    }

    fn render_question(&self, tool: &ToolView, request: Option<ReqIdx>, p: &DeckPalette, cx: &mut Context<Self>) -> AnyElement {
        let questions = questions_of(&self.model, tool.idx);
        let req = request.map(|r| self.model.request(r));
        let waiting = req.is_some_and(|r| r.open);
        let spent = req.is_some_and(|r| self.asks.sent.contains(&r.id));
        let live = waiting && !spent;
        let picks = self.asks.picks.get(&tool.id).cloned().unwrap_or_default();
        let single = questions.len() == 1;
        let mut card = card_shell(p, if waiting { CardEdge::Edge } else { CardEdge::Line })
            .debug_selector({
                let id = tool.id.clone();
                move || format!("chat-ask-{id}")
            })
            .gap_3();

        for (qi, q) in questions.iter().enumerate() {
            let multi = is_multi(q);
            let header = {
                let h = text_at(q, "header");
                if !h.is_empty() { h.to_string() } else if multi { "Select all that apply".into() } else { String::new() }
            };
            let mut block = div().flex().flex_col().min_w_0().gap(rems(0.5)).when(qi > 0, |d| d.pt_3().border_t_1().border_color(p.chat_line));
            if !header.is_empty() {
                block = block.child(div().text_size(rems(0.8125)).text_color(p.chat_fg3).child(header));
            }
            block = block.child(div().min_w_0().child(text_at(q, "question").to_string()));
            if !waiting {
                let given = req.and_then(|r| r.answers.as_ref()).and_then(|a| a.get(text_at(q, "question"))).and_then(Value::as_str);
                if let Some(given) = given.filter(|g| !g.is_empty()) {
                    const PREFIX: &str = "Answer: ";
                    let answer = StyledText::new(format!("{PREFIX}{given}")).with_highlights([(
                        PREFIX.len()..PREFIX.len() + given.len(),
                        HighlightStyle { color: Some(p.chat_fg), font_weight: Some(FontWeight::SEMIBOLD), ..Default::default() },
                    )]);
                    let selector = format!("chat-ask-answer-{}-{qi}", tool.id);
                    block = block.child(div().debug_selector(move || selector).min_w_0().text_color(p.chat_fg2).child(answer));
                }
                card = card.child(block);
                continue;
            }
            let chosen = picks.get(qi).map(|p| p.options.clone()).unwrap_or_default();
            let mut options = div().flex().flex_col().min_w_0().gap(rems(0.375));
            for (oi, o) in options_of(q).iter().enumerate() {
                let (recommended, label) = split_recommended(text_at(o, "label"));
                let description = text_at(o, "description");
                let detail = (!description.is_empty() && description != text_at(o, "label")).then(|| description.to_string());
                let picked = chosen.contains(&oi);
                let tool_id = tool.id.clone();
                let selector = format!("chat-ask-option-{}-{qi}-{oi}", tool.id);
                let label_selector = format!("chat-ask-option-label-{}-{qi}-{oi}", tool.id);
                let rec_selector = format!("chat-ask-option-rec-{}-{qi}-{oi}", tool.id);
                let option = div()
                    .id(SharedString::from(format!("ask-{}-{qi}-{oi}", tool.id)))
                    .debug_selector(move || selector)
                    .flex()
                    .items_start()
                    .gap(rems(0.375))
                    .min_w_0()
                    .px(rems(0.75))
                    .py(rems(0.5))
                    .rounded(rems(0.5))
                    .border_1()
                    .border_color(if picked { p.chat_fg } else { p.chat_edge })
                    .when(picked, |d| d.bg(p.chat_tint_strong))
                    .when(spent, |d| d.opacity(0.45))
                    .child(div().flex_none().w(rems(1.125)).child(if picked { "✓" } else { "" }))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w_0()
                            .child(
                                div()
                                    .flex()
                                    .items_start()
                                    .gap(rems(0.375))
                                    .min_w_0()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .when(recommended, |d| {
                                        d.child(
                                            div()
                                                .debug_selector(move || rec_selector)
                                                .flex_none()
                                                .mt(px(2.))
                                                .px(rems(0.375))
                                                .py(px(1.))
                                                .rounded(rems(0.3125))
                                                .bg(p.chat_tint)
                                                .text_size(rems(0.8))
                                                .text_color(p.chat_accent)
                                                .child("Recommended"),
                                        )
                                    })
                                    .child(div().debug_selector(move || label_selector).flex_1().min_w_0().child(label)),
                            )
                            .when_some(detail, |d, t| d.child(div().min_w_0().text_size(rems(0.9)).text_color(p.chat_fg2).child(t))),
                    );
                let option = if live {
                    option.cursor_pointer().hover(|s| s.bg(p.chat_over)).owns_press().on_click(cx.listener(move |this, _, window, cx| {
                        let picks = this.asks.picks.entry(tool_id.clone()).or_default();
                        pick_option(picks, qi, oi, multi);
                        if !multi {
                            if let Some(input) = this.asks.others.get(&(tool_id.clone(), qi)).cloned() {
                                input.update(cx, |s, cx| s.set_value("", window, cx));
                            }
                            if single {
                                this.send_answers(&tool_id, cx);
                            }
                        }
                        cx.notify();
                    }))
                } else {
                    option
                };
                options = options.child(option);
            }
            block = block.child(options);
            if let Some(input) = self.asks.others.get(&(tool.id.clone(), qi)) {
                let selector = format!("chat-ask-other-{}-{qi}", tool.id);
                block = block.child(div().debug_selector(move || selector).child(Input::new(input).small().disabled(spent)));
            }
            card = card.child(block);
        }

        if waiting {
            let ready = answers_ready(&questions, &picks) && live;
            let (submit_id, skip_id) = (format!("ask-{}-submit", tool.id), format!("ask-{}-skip", tool.id));
            let (id_a, id_b) = (tool.id.clone(), req.map(|r| r.id.clone()));
            card = card.child(
                div()
                    .flex()
                    .gap_2()
                    .child(
                        primary_button(SharedString::from(submit_id), "Answer", p)
                            .when(!ready, |d| d.opacity(0.45))
                            .on_click(cx.listener(move |this, _, _, cx| this.send_answers(&id_a, cx))),
                    )
                    .child(plain_button(SharedString::from(skip_id), "Skip", p).when(spent, |d| d.opacity(0.45)).on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(r) = &id_b {
                            this.answer_request(r, |r| Wire::deny(r, None), cx);
                        }
                    }))),
            );
        } else if let Some(r) = req.filter(|r| r.decision != Decision::Allow && r.decision != Decision::Pending) {
            card = card.child(div().text_size(rems(0.8125)).text_color(p.chat_fg3).child(if r.decision == Decision::Cancelled { "Not answered" } else { "Skipped" }));
        }
        card.into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
    fn render_plan(&self, row: usize, tool: &ToolView, request: Option<ReqIdx>, text: &str, exits: &[String], p: &DeckPalette, cx: &mut Context<Self>) -> AnyElement {
        let req = request.map(|r| self.model.request(r));
        let waiting = req.is_some_and(|r| r.open);
        let open = req.is_some_and(|r| r.open && !self.asks.sent.contains(&r.id));
        let verdict = if waiting {
            "approval required"
        } else if let Some(r) = req {
            match r.decision {
                Decision::Allow => "approved",
                Decision::Deny => "not approved",
                _ => "not answered",
            }
        } else {
            match &self.model.tool(tool.idx).result {
                Some(r) if r.error => "not approved",
                Some(_) => "approved",
                None => "",
            }
        };
        let picked = self.asks.plan_modes.get(&tool.id).cloned().or_else(|| exits.first().cloned()).unwrap_or_else(|| "default".into());
        let mut card = card_shell(p, if waiting { CardEdge::Edge } else { CardEdge::Line })
            .debug_selector({
                let id = tool.id.clone();
                move || format!("chat-plan-{id}")
            })
            .gap_3()
            .child(
                div()
                    .flex()
                    .items_baseline()
                    .gap_2()
                    .child(div().font_weight(FontWeight::SEMIBOLD).child("Plan"))
                    .when(!verdict.is_empty(), |d| d.child(div().text_size(rems(0.875)).text_color(if waiting { p.chat_amber } else { p.chat_fg3 }).child(verdict))),
            );
        if !text.is_empty() {
            let item_key = self.model.items().get(row).map(|i| i.key);
            card = card.child(div().min_w_0().child(self.markdown_view_on(item_key, format!("plan-{}", tool.id), text, p, true)));
        }
        if open {
            let mut modes = div().flex().flex_wrap().items_center().gap_1().child(div().text_size(rems(0.875)).text_color(p.chat_fg2).mr_1().child("After approval"));
            for (i, mode) in exits.iter().enumerate() {
                let on = *mode == picked;
                let (tool_id, value) = (tool.id.clone(), mode.clone());
                modes = modes.child(
                    small_button(SharedString::from(format!("plan-{}-mode-{i}", tool.id)), mode_label(&self.model, mode), p)
                        .when(on, |d| d.border_color(p.chat_fg).text_color(p.chat_fg).bg(p.chat_tint_strong))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.asks.plan_modes.insert(tool_id.clone(), value.clone());
                            cx.notify();
                        })),
                );
            }
            let (approve_id, keep_id) = (format!("plan-{}-approve", tool.id), format!("plan-{}-keep", tool.id));
            let request_id = req.map(|r| r.id.clone());
            let keep_request_id = request_id.clone();
            card = card.child(modes).child(
                div()
                    .flex()
                    .gap_2()
                    .child(primary_button(SharedString::from(approve_id), "Approve plan", p).on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(r) = &request_id {
                            let mode = picked.clone();
                            this.answer_request(r, move |r| Wire::allow(r, None, &[json!({ "type": "setMode", "mode": mode, "destination": "session" })], None), cx);
                        }
                    })))
                    .child(plain_button(SharedString::from(keep_id), "Keep planning", p).on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(r) = &keep_request_id {
                            this.answer_request(r, |r| Wire::deny(r, Some(KEEP_PLANNING)), cx);
                        }
                    }))),
            );
        }
        card.into_any_element()
    }
}

/// The edge a card is drawn with: a neutral one while it waits for the person, a faint one once settled, and
/// guardian's amber bar on its left alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CardEdge {
    Edge,
    Line,
    Guardian,
}

fn card_shell(p: &DeckPalette, edge: CardEdge) -> gpui_kit::Div {
    let card = div().flex().flex_col().gap_2().w_full().min_w_0().overflow_hidden().px_4().py(rems(0.875)).rounded(rems(0.875)).bg(p.chat_raised);
    match edge {
        CardEdge::Edge => card.border_1().border_color(p.chat_edge),
        CardEdge::Line => card.border_1().border_color(p.chat_line),
        CardEdge::Guardian => card.border_l(px(3.)).border_color(p.chat_amber),
    }
}

/// `chat.js`: an option whose label starts "(Recommended)", in any case, is marked and drawn without the words.
pub(super) fn split_recommended(label: &str) -> (bool, String) {
    const MARK: &str = "(recommended)";
    let head = label.get(..MARK.len());
    match head {
        Some(h) if h.eq_ignore_ascii_case(MARK) && label[MARK.len()..].starts_with(char::is_whitespace) => (true, label[MARK.len()..].trim_start().to_string()),
        _ => (false, label.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn answers_join_picks_and_typed_words_and_fill_elicitation_keys() {
        let qs = vec![
            json!({ "question": "Color?", "key": "q1", "otherKey": "q1_other", "options": [{ "label": "Red", "id": "r" }, { "label": "Blue" }] }),
            json!({ "question": "Pets?", "key": "q2", "multiSelect": true, "options": [{ "label": "Cat" }, { "label": "Dog", "id": "d" }] }),
        ];
        let mut picks = Vec::new();
        assert!(!answers_ready(&qs, &picks));
        pick_option(&mut picks, 0, 1, false);
        pick_option(&mut picks, 1, 0, true);
        pick_option(&mut picks, 1, 1, true);
        pick_option(&mut picks, 1, 0, true);
        picks[0].other = "teal".into();
        assert!(answers_ready(&qs, &picks));
        let (answers, elicit) = build_answers(&qs, &picks);
        assert_eq!(answers, json!({ "Color?": "Blue, teal", "Pets?": "Dog" }));
        assert_eq!(elicit, Some(json!({ "q1": "Blue", "q1_other": "teal", "q2": ["d"] })));
    }

    #[test]
    fn a_plain_question_has_no_elicitation_payload() {
        let qs = vec![json!({ "question": "Go?", "options": [{ "label": "(Recommended) Yes" }, { "label": "No" }] })];
        let mut picks = Vec::new();
        pick_option(&mut picks, 0, 0, false);
        let (answers, elicit) = build_answers(&qs, &picks);
        assert_eq!(answers, json!({ "Go?": "(Recommended) Yes" }));
        assert_eq!(elicit, None);
    }

    #[test]
    fn recommended_is_found_in_any_case_and_only_at_the_start() {
        assert_eq!(split_recommended("(Recommended) Yes"), (true, "Yes".to_string()));
        assert_eq!(split_recommended("(recommended)   Keep it"), (true, "Keep it".to_string()));
        assert_eq!(split_recommended("(RECOMMENDED)\tTabbed"), (true, "Tabbed".to_string()));
        assert_eq!(split_recommended("Yes (Recommended)"), (false, "Yes (Recommended)".to_string()));
        assert_eq!(split_recommended("(Recommended)Glued"), (false, "(Recommended)Glued".to_string()), "chat.js wants a space after it");
        assert_eq!(split_recommended("(Recommended)"), (false, "(Recommended)".to_string()));
        assert_eq!(split_recommended("No"), (false, "No".to_string()));
        assert_eq!(split_recommended("(Recommendé) x"), (false, "(Recommendé) x".to_string()), "a cut inside a character is no match");
    }
}
