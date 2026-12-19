use gpui_kit::prelude::*;
use gpui_kit::{Context, Entity, FontWeight, Subscription, Window, div};

use crate::state::{AppActionSink, AppCommand, AppState};
use crate::theme::DeckPalette;

pub struct SettingsView {
    state: Entity<AppState>,
    sink: AppActionSink,
    _state_changed: Subscription,
}

impl SettingsView {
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

impl Render for SettingsView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = DeckPalette::get(cx);
        let settings = &self.state.read(cx).settings;
        let summary = format!("Theme {} · zoom {:.0}%", settings.theme, settings.zoom * 100.0);
        let sink = self.sink.clone();
        super::overlay_card(&p)
            .child(div().text_base().font_weight(FontWeight::SEMIBOLD).child("Settings"))
            .child(div().text_sm().text_color(p.fg2).child(summary))
            .child(super::overlay_close("sd-settings-close", &p, move || sink(AppCommand::CloseOverlay)))
    }
}
