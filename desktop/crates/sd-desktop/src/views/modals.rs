use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{Disableable as _, Sizable as _};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyView, App, Context, Div, ElementId, Entity, FocusHandle, FontWeight, Hsla, KeyDownEvent, MouseButton,
    SharedString, Subscription, Window, div, px,
};
use sd_protocol::{DesktopSessionEntry, SessionGroup};

use crate::state::{ActiveOverlay, AppActionSink, AppCommand, AppState, GroupPrompt};
use crate::theme::DeckPalette;
use crate::views::sidebar::move_to_group;

pub(crate) fn is_escape(ev: &KeyDownEvent) -> bool {
    ev.keystroke.key == "escape"
}

pub(crate) fn tip(text: impl Into<SharedString>) -> impl Fn(&mut Window, &mut App) -> AnyView + 'static {
    let text: SharedString = text.into();
    move |window, cx| Tooltip::new(text.clone()).build(window, cx)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Tone {
    Plain,
    Primary,
    Danger,
    Ghost,
}

pub(crate) fn button(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    tone: Tone,
    enabled: bool,
    on_click: impl Fn(&mut Window, &mut App) + 'static,
) -> Button {
    let b = Button::new(id).label(label).small().disabled(!enabled).on_click(move |_, window, cx| on_click(window, cx));
    match tone {
        Tone::Plain => b.outline(),
        Tone::Primary => b.primary(),
        Tone::Danger => b.danger(),
        Tone::Ghost => b.ghost(),
    }
}

pub(crate) fn pill(text: impl Into<SharedString>, fg: Hsla, bg: Hsla) -> Div {
    div().flex_none().px(px(7.)).rounded_full().bg(bg).text_color(fg).text_xs().whitespace_nowrap().child(text.into())
}

pub(crate) fn dot(color: Hsla, size: f32) -> Div {
    div().flex_none().size(px(size)).rounded_full().bg(color)
}

pub(crate) fn section_title(text: impl Into<SharedString>, p: &DeckPalette) -> Div {
    div().pt_3().text_sm().font_weight(FontWeight::SEMIBOLD).text_color(p.fg).child(text.into())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GroupPromptError {
    Empty,
    Duplicate(String),
    Missing(String),
}

impl GroupPromptError {
    pub fn message(&self) -> String {
        match self {
            Self::Empty => "Type a name for the group.".into(),
            Self::Duplicate(name) => format!("A group named \"{name}\" already exists."),
            Self::Missing(name) => format!("The group \"{name}\" no longer exists."),
        }
    }
}

/// The groups after the prompt is accepted: a new empty group last, or the named one renamed in place
/// (its members and collapsed state kept). Names compare exactly, as the WPF prompt does.
pub fn commit_group(
    groups: &[SessionGroup],
    prompt: &GroupPrompt,
    typed: &str,
) -> Result<Vec<SessionGroup>, GroupPromptError> {
    let name = typed.trim();
    if name.is_empty() {
        return Err(GroupPromptError::Empty);
    }
    let mut next = groups.to_vec();
    match prompt {
        GroupPrompt::New { .. } => {
            if next.iter().any(|g| g.name == name) {
                return Err(GroupPromptError::Duplicate(name.into()));
            }
            next.push(SessionGroup { name: name.into(), ..SessionGroup::default() });
        }
        GroupPrompt::Rename { current } => {
            if next.iter().any(|g| g.name == name && g.name != *current) {
                return Err(GroupPromptError::Duplicate(name.into()));
            }
            let Some(group) = next.iter_mut().find(|g| g.name == *current) else {
                return Err(GroupPromptError::Missing(current.clone()));
            };
            group.name = name.into();
        }
    }
    Ok(next)
}

/// [`commit_group`], then a new group asked for from a session's row takes that session out of its old group
/// and into the new one. A row that has gone since the prompt opened leaves the group empty.
pub fn commit_prompt(
    groups: &[SessionGroup],
    sessions: &[DesktopSessionEntry],
    prompt: &GroupPrompt,
    typed: &str,
) -> Result<Vec<SessionGroup>, GroupPromptError> {
    let next = commit_group(groups, prompt, typed)?;
    let GroupPrompt::New { initial_member: Some(host_id) } = prompt else { return Ok(next) };
    let Some(row) = sessions.iter().find(|s| s.host_id == *host_id) else { return Ok(next) };
    Ok(move_to_group(&next, row, Some(typed.trim())).unwrap_or(next))
}

pub struct ModalsView {
    state: Entity<AppState>,
    sink: AppActionSink,
    input: Entity<InputState>,
    focus: FocusHandle,
    shown: Option<GroupPrompt>,
    error: Option<String>,
    _subscriptions: Vec<Subscription>,
}

impl ModalsView {
    pub fn new(state: Entity<AppState>, sink: AppActionSink, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("Group name"));
        let observe = cx.observe_in(&state, window, |this, state, window, cx| {
            let overlay = state.read(cx).overlay.clone();
            match overlay {
                ActiveOverlay::GroupPrompt(prompt) => {
                    if this.shown.as_ref() != Some(&prompt) {
                        this.open(prompt, window, cx);
                    }
                }
                _ => this.shown = None,
            }
            cx.notify();
        });
        let typed = cx.subscribe_in(&input, window, |this, _, ev: &InputEvent, _, cx| match ev {
            InputEvent::PressEnter { .. } => this.commit(cx),
            InputEvent::Change if this.error.take().is_some() => cx.notify(),
            _ => {}
        });
        Self { state, sink, input, focus: cx.focus_handle(), shown: None, error: None, _subscriptions: vec![observe, typed] }
    }

    pub fn state(&self) -> &Entity<AppState> {
        &self.state
    }

    pub fn sink(&self) -> &AppActionSink {
        &self.sink
    }

    fn open(&mut self, prompt: GroupPrompt, window: &mut Window, cx: &mut Context<Self>) {
        let initial = match &prompt {
            GroupPrompt::New { .. } => String::new(),
            GroupPrompt::Rename { current } => current.clone(),
        };
        self.input.update(cx, |input, cx| {
            input.set_value(initial, window, cx);
            input.focus(window, cx);
            input.select_all(window, cx);
        });
        self.error = None;
        self.shown = Some(prompt);
    }

    fn commit(&mut self, cx: &mut Context<Self>) {
        let Some(prompt) = self.shown.clone() else { return };
        let typed = self.input.read(cx).value().to_string();
        let state = self.state.read(cx);
        match commit_prompt(&state.groups, &state.sessions, &prompt, &typed) {
            Ok(groups) => (self.sink)(AppCommand::UpdateGroups(groups)),
            Err(err) => self.error = Some(err.message()),
        }
        cx.notify();
    }
}

impl Render for ModalsView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = DeckPalette::get(cx);
        let title = match &self.shown {
            Some(GroupPrompt::Rename { .. }) => "Rename group",
            _ => "New group",
        };
        let ok_label = match &self.shown {
            Some(GroupPrompt::Rename { .. }) => "Rename",
            _ => "Create",
        };
        let close = self.sink.clone();
        let cancel = self.sink.clone();
        let backdrop = self.sink.clone();
        div()
            .id("sd-modal-root")
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .track_focus(&self.focus)
            .capture_key_down(move |ev: &KeyDownEvent, _, cx| {
                if is_escape(ev) {
                    close(AppCommand::CloseOverlay);
                    cx.stop_propagation();
                }
            })
            .on_mouse_down(MouseButton::Left, move |_, _, _| backdrop(AppCommand::CloseOverlay))
            .child(
                super::overlay_card(&p)
                    .w(px(380.))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(div().text_base().font_weight(FontWeight::SEMIBOLD).child(title))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(div().text_xs().font_weight(FontWeight::SEMIBOLD).text_color(p.fg2).child("Group name"))
                            .child(Input::new(&self.input)),
                    )
                    .when_some(self.error.clone(), |card, error| card.child(div().text_xs().text_color(p.red).child(error)))
                    .child(
                        div()
                            .flex()
                            .justify_end()
                            .gap_2()
                            .child(button("sd-modal-cancel", "Cancel", Tone::Plain, true, move |_, _| {
                                cancel(AppCommand::CloseOverlay)
                            }))
                            .child(button("sd-modal-ok", ok_label, Tone::Primary, true, {
                                let this = cx.entity().downgrade();
                                move |_, cx| {
                                    if let Some(this) = this.upgrade() {
                                        this.update(cx, |this, cx| this.commit(cx));
                                    }
                                }
                            })),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NEW: GroupPrompt = GroupPrompt::New { initial_member: None };

    fn group(name: &str, members: &[&str], collapsed: bool) -> SessionGroup {
        SessionGroup {
            name: name.into(),
            collapsed,
            members: members.iter().map(|m| m.to_string()).collect(),
            ..SessionGroup::default()
        }
    }

    #[test]
    fn a_new_group_is_trimmed_and_added_last() {
        let groups = vec![group("Work", &["s1"], false)];
        let next = commit_group(&groups, &NEW, "  Home  ").unwrap();
        assert_eq!(next.len(), 2);
        assert_eq!(next[1], SessionGroup { name: "Home".into(), ..SessionGroup::default() });
        assert_eq!(next[0], groups[0]);
    }

    #[test]
    fn an_empty_or_blank_name_is_refused() {
        assert_eq!(commit_group(&[], &NEW, ""), Err(GroupPromptError::Empty));
        assert_eq!(commit_group(&[], &NEW, "   \t"), Err(GroupPromptError::Empty));
        let rename = GroupPrompt::Rename { current: "Work".into() };
        assert_eq!(commit_group(&[group("Work", &[], false)], &rename, " "), Err(GroupPromptError::Empty));
    }

    #[test]
    fn a_duplicate_name_is_refused_exactly_as_typed() {
        let groups = vec![group("Work", &[], false), group("Home", &[], false)];
        assert_eq!(commit_group(&groups, &NEW, "Work"), Err(GroupPromptError::Duplicate("Work".into())));
        assert!(commit_group(&groups, &NEW, "work").is_ok(), "names compare exactly, as in WPF");
        let rename = GroupPrompt::Rename { current: "Home".into() };
        assert_eq!(commit_group(&groups, &rename, "Work"), Err(GroupPromptError::Duplicate("Work".into())));
    }

    #[test]
    fn a_rename_keeps_members_collapse_and_place() {
        let groups = vec![group("Work", &["s1", "s2"], true), group("Home", &["s3"], false)];
        let rename = GroupPrompt::Rename { current: "Work".into() };
        let next = commit_group(&groups, &rename, "Office").unwrap();
        assert_eq!(next[0], group("Office", &["s1", "s2"], true));
        assert_eq!(next[1], groups[1]);
        assert_eq!(commit_group(&groups, &rename, "Work").unwrap(), groups, "renaming to itself changes nothing");
    }

    #[test]
    fn renaming_a_group_that_is_gone_says_so() {
        let rename = GroupPrompt::Rename { current: "Gone".into() };
        assert_eq!(commit_group(&[], &rename, "New"), Err(GroupPromptError::Missing("Gone".into())));
        assert!(GroupPromptError::Missing("Gone".into()).message().contains("Gone"));
    }

    #[test]
    fn a_new_group_from_a_row_takes_that_session_out_of_its_old_group() {
        let row = DesktopSessionEntry { host_id: "h1".into(), session_id: "s1".into(), group: "Work".into(), ..Default::default() };
        let groups = vec![group("Work", &["s1", "s2"], false)];
        let prompt = GroupPrompt::New { initial_member: Some("h1".into()) };
        let next = commit_prompt(&groups, std::slice::from_ref(&row), &prompt, " Focus ").unwrap();
        assert_eq!(next, vec![group("Work", &["s2"], false), group("Focus", &["s1"], false)]);

        let gone = commit_prompt(&groups, &[], &prompt, "Focus").unwrap();
        assert_eq!(gone, vec![groups[0].clone(), group("Focus", &[], false)], "a row that has gone leaves the group empty");
        assert_eq!(commit_prompt(&groups, &[row], &prompt, "Work"), Err(GroupPromptError::Duplicate("Work".into())));
        assert_eq!(commit_prompt(&groups, &[], &NEW, "Home").unwrap(), commit_group(&groups, &NEW, "Home").unwrap());
    }

    mod window {
        use super::*;
        use gpui_kit::Focusable as _;
        use gpui_test::{TestAppContext, VisualTestContext};
        use std::sync::{Arc, Mutex};

        fn frame(cx: &mut VisualTestContext) {
            cx.run_until_parked();
            cx.update(|window, cx| {
                let _ = window.draw(cx);
            });
        }

        type Sent = Arc<Mutex<Vec<AppCommand>>>;

        fn prompt_window(app: &mut TestAppContext) -> (Entity<ModalsView>, Sent, &mut VisualTestContext) {
            app.update(gpui_kit::init);
            let sent: Sent = Arc::default();
            let into = sent.clone();
            let sink: AppActionSink = Arc::new(move |cmd| into.lock().unwrap().push(cmd));
            let (view, cx) = app.add_window_view(move |window, cx| {
                let state = cx.new(|_| AppState { groups: vec![group("Work", &["s1"], false)], ..AppState::default() });
                ModalsView::new(state, sink, window, cx)
            });
            frame(cx);
            (view, sent, cx)
        }

        fn show(view: &Entity<ModalsView>, prompt: GroupPrompt, cx: &mut VisualTestContext) -> (String, std::ops::Range<usize>, bool) {
            let state = view.read_with(cx, |v, _| v.state().clone());
            state.update(cx, |s, cx| {
                s.overlay = ActiveOverlay::GroupPrompt(prompt);
                cx.notify();
            });
            frame(cx);
            let input = view.read_with(cx, |v, _| v.input.clone());
            let focused = cx.update(|window, cx| input.read(cx).focus_handle(cx).is_focused(window));
            input.read_with(cx, |i, _| (i.value().to_string(), i.selected_range(), focused))
        }

        #[test]
        fn renaming_selects_the_whole_name_so_typing_replaces_it() {
            let mut app = TestAppContext::single();
            let (view, sent, cx) = prompt_window(&mut app);
            let (text, selected, focused) = show(&view, GroupPrompt::Rename { current: "Work".into() }, cx);
            assert_eq!(text, "Work");
            assert!(focused, "the box has the keyboard");
            assert_eq!(selected, 0..4, "the whole name is selected, as TextPromptWindow's SelectAll did");

            cx.simulate_input("Office");
            frame(cx);
            cx.simulate_keystrokes("enter");
            frame(cx);
            assert_eq!(*sent.lock().unwrap(), vec![AppCommand::UpdateGroups(vec![group("Office", &["s1"], false)])]);
        }

        #[test]
        fn a_new_group_starts_empty() {
            let mut app = TestAppContext::single();
            let (view, _sent, cx) = prompt_window(&mut app);
            let (text, selected, focused) = show(&view, NEW, cx);
            assert_eq!((text.as_str(), selected, focused), ("", 0..0, true));
        }
    }
}
