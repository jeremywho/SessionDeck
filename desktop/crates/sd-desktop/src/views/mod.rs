
pub mod chat;
pub mod deck;
pub mod mcp_panel;
pub mod modals;
pub mod pr_pane;
pub mod settings;
pub mod sidebar;
pub mod swarm_board;

use gpui_kit::prelude::*;
use gpui_kit::{Div, FontWeight, SharedString, div};

use crate::theme::DeckPalette;

pub(crate) fn placeholder(title: impl Into<SharedString>, detail: impl Into<SharedString>, p: &DeckPalette) -> Div {
    div()
        .size_full()
        .flex()
        .flex_col()
        .gap_1()
        .p_3()
        .text_color(p.fg)
        .child(div().text_sm().font_weight(FontWeight::MEDIUM).child(title.into()))
        .child(div().text_xs().text_color(p.fg2).child(detail.into()))
}

pub(crate) fn overlay_card(p: &DeckPalette) -> Div {
    div()
        .w(gpui_kit::px(420.))
        .flex()
        .flex_col()
        .gap_3()
        .p_4()
        .rounded_md()
        .border_1()
        .border_color(p.border)
        .bg(p.chat_raised)
        .text_color(p.fg)
        .shadow_lg()
}

pub(crate) fn overlay_close(id: &'static str, p: &DeckPalette, on_close: impl Fn(&mut gpui_kit::App) + 'static) -> impl IntoElement {
    div()
        .id(id)
        .self_end()
        .px_3()
        .py_1()
        .rounded_sm()
        .border_1()
        .border_color(p.border2)
        .text_sm()
        .hover(|s| s.bg(p.row_hover))
        .child("Close")
        .on_click(move |_, _, cx| on_close(cx))
}
