use gpui_kit::prelude::*;
use gpui_kit::{Context, Entity, Subscription, Window};

use crate::state::{AppActionSink, AppState};
use crate::theme::DeckPalette;

pub struct ChatView {
    state: Entity<AppState>,
    sink: AppActionSink,
    _state_changed: Subscription,
}

impl ChatView {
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

impl Render for ChatView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = DeckPalette::get(cx);
        let detail = self.state.read(cx).active_host_id().unwrap_or("No chat open").to_string();
        super::placeholder("Chat", detail, &p)
    }
}
