
pub mod chat;
pub mod deck;
pub mod mcp_panel;
pub mod modals;
pub mod pr_pane;
pub mod settings;
pub mod sidebar;
pub mod swarm_board;

use std::cell::Cell;
use std::panic::Location;
use std::rc::Rc;

use gpui_kit::prelude::*;
use gpui_kit::{
    App, Bounds, Div, Element, ElementId, FontWeight, GlobalElementId, Hitbox, HitboxBehavior, InspectorElementId, LayoutId, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, Point, SharedString, Window, div,
};

use crate::theme::DeckPalette;

/// Matches `transcript::CLICK_SLOP` and Windows `SM_CXDRAG`: pointer drift within this radius of a single
/// left press stays a click rather than becoming a 1 px `TextSelectionLayer` drag that swallows link clicks.
const SELECT_CLICK_SLOP: f32 = 4.0;

#[derive(Clone, Copy)]
struct PressTrack {
    origin: Point<Pixels>,
    dragged: bool,
}

#[derive(Clone, Default)]
pub(crate) struct ClickSlop(Rc<Cell<Option<PressTrack>>>);

impl ClickSlop {
    pub(crate) fn wrap<E: IntoElement>(&self, child: E) -> SelectClickSlop<E::Element> {
        SelectClickSlop { slop: self.clone(), child: child.into_element() }
    }
}

pub(crate) struct SelectClickSlop<E: Element> {
    slop: ClickSlop,
    child: E,
}

impl<E: Element> IntoElement for SelectClickSlop<E> {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl<E: Element> Element for SelectClickSlop<E> {
    type RequestLayoutState = E::RequestLayoutState;
    type PrepaintState = (E::PrepaintState, Hitbox);

    fn id(&self) -> Option<ElementId> {
        self.child.id()
    }

    fn source_location(&self) -> Option<&'static Location<'static>> {
        self.child.source_location()
    }

    fn request_layout(
        &mut self,
        id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        self.child.request_layout(id, inspector_id, window, cx)
    }

    fn prepaint(
        &mut self,
        id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let child_state = self.child.prepaint(id, inspector_id, bounds, request_layout, window, cx);
        let hitbox = window.insert_hitbox(bounds, HitboxBehavior::Normal);
        (child_state, hitbox)
    }

    fn paint(
        &mut self,
        id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        request_layout: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let (child_state, hitbox) = prepaint;
        // Register ahead of `child.paint` so in bubble phase `Inline` runs first, this guard runs next, and
        // `TextSelectionLayer` (mounted earlier on `Root`) runs last.
        let up_slop = self.slop.0.clone();
        window.on_mouse_event(move |event: &MouseUpEvent, phase, _, _| {
            if phase.capture() && event.button == MouseButton::Left {
                up_slop.set(None);
            }
        });
        let move_slop = self.slop.0.clone();
        window.on_mouse_event(move |event: &MouseMoveEvent, phase, _, cx| {
            if !phase.bubble() {
                return;
            }
            if event.pressed_button != Some(MouseButton::Left) {
                move_slop.set(None);
                return;
            }
            if let Some(track) = move_slop.get()
                && !track.dragged
            {
                let d = event.position - track.origin;
                if f32::from(d.x).hypot(f32::from(d.y)) <= SELECT_CLICK_SLOP {
                    cx.stop_propagation();
                } else {
                    move_slop.set(Some(PressTrack { dragged: true, ..track }));
                }
            }
        });
        let down_slop = self.slop.0.clone();
        let down_hitbox = hitbox.clone();
        window.on_mouse_event(move |event: &MouseDownEvent, phase, window, _| {
            if !phase.bubble() || event.button != MouseButton::Left || !down_hitbox.is_hovered(window) {
                return;
            }
            if event.click_count == 1 && !event.modifiers.shift {
                down_slop.set(Some(PressTrack { origin: event.position, dragged: false }));
            } else {
                down_slop.set(None);
            }
        });
        self.child.paint(id, inspector_id, bounds, request_layout, child_state, window, cx);
    }
}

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
