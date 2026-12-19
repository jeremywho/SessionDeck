use gpui_kit::prelude::*;
use gpui_kit::{Context, Entity, FontWeight, Subscription, Window, div};

use crate::state::{ActiveOverlay, AppActionSink, AppCommand, AppState, GroupPrompt};
use crate::theme::DeckPalette;

pub struct ModalsView {
    state: Entity<AppState>,
    sink: AppActionSink,
    _state_changed: Subscription,
}

impl ModalsView {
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

impl Render for ModalsView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = DeckPalette::get(cx);
        let title = match &self.state.read(cx).overlay {
            ActiveOverlay::GroupPrompt(GroupPrompt::New) => "New group".to_string(),
            ActiveOverlay::GroupPrompt(GroupPrompt::Rename { current }) => format!("Rename {current}"),
            _ => String::new(),
        };
        let sink = self.sink.clone();
        super::overlay_card(&p)
            .child(div().text_base().font_weight(FontWeight::SEMIBOLD).child(title))
            .child(super::overlay_close("sd-modal-close", &p, move || sink(AppCommand::CloseOverlay)))
    }
}
