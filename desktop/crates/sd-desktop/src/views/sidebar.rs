use gpui_kit::prelude::*;
use gpui_kit::{Context, Entity, SharedString, Subscription, Window, div};

use crate::state::{AppActionSink, AppCommand, AppState};
use crate::theme::DeckPalette;

pub struct SidebarView {
    state: Entity<AppState>,
    sink: AppActionSink,
    _state_changed: Subscription,
}

impl SidebarView {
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

impl Render for SidebarView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = DeckPalette::get(cx);
        let state = self.state.read(cx);
        let front = state.active_host_id().map(str::to_string);
        let mut list = div()
            .id("sd-sidebar")
            .size_full()
            .flex()
            .flex_col()
            .overflow_y_scroll()
            .bg(p.sidebar_bg)
            .text_color(p.fg)
            .text_sm();
        if state.sessions.is_empty() {
            let detail = match (&state.status_message, state.daemon_connected) {
                (Some(message), _) => message.clone(),
                (None, true) => "No live sessions".to_string(),
                (None, false) => "Waiting for the Session Deck service".to_string(),
            };
            return list.child(super::placeholder("Sessions", detail, &p));
        }
        for section in state.sidebar_sections() {
            if !section.name.is_empty() {
                list = list.child(div().px_3().pt_2().pb_1().text_xs().text_color(p.fg2).child(section.name.to_string()));
            }
            if section.collapsed {
                continue;
            }
            for row in section.rows {
                let host_id = row.host_id.clone();
                let sink = self.sink.clone();
                let is_front = front.as_deref() == Some(row.host_id.as_str());
                list = list.child(
                    div()
                        .id(SharedString::from(format!("sd-row-{}", row.host_id)))
                        .flex()
                        .gap_2()
                        .px_3()
                        .py_1()
                        .when(is_front, |d| d.bg(p.row_front))
                        .hover(|s| s.bg(p.row_hover))
                        .child(div().flex_1().truncate().child(row.name.clone()))
                        .child(
                            div()
                                .text_xs()
                                .text_color(if row.is_unread { p.unread } else { p.fg2 })
                                .child(row.state.clone()),
                        )
                        .on_click(move |_, _, _| sink(AppCommand::OpenSession(host_id.clone()))),
                );
            }
        }
        list
    }
}
