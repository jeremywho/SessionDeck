use gpui_kit::prelude::*;
use gpui_kit::{Context, Entity, SharedString, Subscription, Window, div};

use crate::state::{AppActionSink, AppCommand, AppState};
use crate::theme::DeckPalette;

pub struct DeckView {
    state: Entity<AppState>,
    sink: AppActionSink,
    _state_changed: Subscription,
}

impl DeckView {
    pub fn new(state: Entity<AppState>, sink: AppActionSink, _window: &mut Window, cx: &mut Context<Self>) -> Self {
        let _state_changed = cx.observe(&state, |_, _, cx| cx.notify());
        Self { state, sink, _state_changed }
    }

    pub fn state(&self) -> &Entity<AppState> {
        &self.state
    }

    pub fn sink(&self) -> &AppActionSink {
        &self.sink
    }
}

impl Render for DeckView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = DeckPalette::get(cx);
        let state = self.state.read(cx);
        let mut row = div().size_full().flex().bg(p.window_bg).text_color(p.fg).text_sm();
        let mut columns = 0;
        for (gi, group) in state.deck.groups().iter().enumerate().filter(|(_, g)| !g.is_unpinned()) {
            columns += 1;
            let mut strip = div().id(SharedString::from(format!("sd-strip-{gi}"))).flex().overflow_x_scroll().bg(p.surface2);
            for tab in group.tabs() {
                let host_id = tab.host_id.clone();
                let sink = self.sink.clone();
                let active = group.is_active(&tab.host_id);
                strip = strip.child(
                    div()
                        .id(SharedString::from(format!("sd-tab-{}", tab.host_id)))
                        .px_3()
                        .py_1()
                        .border_b_2()
                        .border_color(if active { p.accent } else { p.surface2 })
                        .text_color(if active { p.fg } else { p.fg2 })
                        .hover(|s| s.bg(p.row_hover))
                        .child(tab.title.clone())
                        .on_click(move |_, _, _| sink(AppCommand::ActivateTab(host_id.clone()))),
                );
            }
            let body = if group.is_pr_pane() {
                super::placeholder("Pull requests", format!("{} open", state.prs.total), &p)
            } else if group.is_spacer() {
                super::placeholder("", "", &p)
            } else {
                match group.active() {
                    Some(tab) => super::placeholder(
                        tab.title.clone(),
                        if tab.is_chat() { "Chat pane" } else { "Terminal pane" },
                        &p,
                    ),
                    None => super::placeholder("Empty column", "", &p),
                }
            };
            row = row.child(
                div().flex_1().min_w_0().flex().flex_col().border_r_1().border_color(p.border).child(strip).child(body),
            );
        }
        if columns == 0 {
            row = row.child(super::placeholder("Deck", "Open a session from the list", &p));
        }
        row
    }
}
