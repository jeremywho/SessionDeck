use std::panic::Location;
use std::rc::Rc;

use gpui_kit::{
    AnyElement, App, Bounds, DispatchPhase, Element, ElementId, GlobalElementId, Hitbox, HitboxBehavior, InspectorElementId,
    IntoElement, LayoutId, Pixels, ScrollEvent, Window, px,
};

use crate::state::{clamp_chat_zoom, wheel_step};

/// Called with the wheel's vertical travel (positive is the wheel turned up) while Ctrl is held over the pane.
pub(super) type OnCtrlWheel = Rc<dyn Fn(f32, &mut Window, &mut App)>;

pub fn chat_wheel_zoom(zoom: f32, delta_y: f32) -> Option<f32> {
    wheel_step(zoom, delta_y, clamp_chat_zoom)
}

/// Lays its child out at `zoom` times the window's rem, which is how Chromium's page zoom scaled the old pane: every
/// rem-sized gap and font grows together. Sizes given in pixels do not follow and have to be multiplied by hand.
pub(super) struct Zoomed {
    zoom: f32,
    child: AnyElement,
    on_ctrl_wheel: OnCtrlWheel,
}

impl Zoomed {
    pub fn new(zoom: f32, child: impl IntoElement, on_ctrl_wheel: OnCtrlWheel) -> Self {
        Self { zoom, child: child.into_any_element(), on_ctrl_wheel }
    }

    fn rem(&self, window: &Window) -> Pixels {
        window.rem_size() * self.zoom
    }
}

impl IntoElement for Zoomed {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for Zoomed {
    type RequestLayoutState = ();
    type PrepaintState = Hitbox;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let rem = self.rem(window);
        (window.with_rem_size(Some(rem), |window| self.child.request_layout(window, cx)), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let rem = self.rem(window);
        window.with_rem_size(Some(rem), |window| self.child.prepaint(window, cx));
        // Inserted over the pane's own hitboxes so it is hovered anywhere in the pane; `Normal` blocks none of them.
        window.insert_hitbox(bounds, HitboxBehavior::Normal)
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        hitbox: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let (hitbox, on_ctrl_wheel) = (hitbox.clone(), self.on_ctrl_wheel.clone());
        // Capture phase, ahead of the transcript and the message box, which scroll in the bubble phase.
        window.on_mouse_event(move |e: &ScrollEvent, phase, window, cx| {
            if phase != DispatchPhase::Capture || !e.modifiers.control || !hitbox.is_hovered(window) {
                return;
            }
            on_ctrl_wheel(f32::from(e.delta.pixel_delta(px(1.)).y), window, cx);
            cx.stop_propagation();
        });
        let rem = self.rem(window);
        window.with_rem_size(Some(rem), |window| self.child.paint(window, cx));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ctrl_wheel_steps_the_chat_by_a_tenth_within_its_own_bounds() {
        use crate::state::{MAX_CHAT_ZOOM, MIN_CHAT_ZOOM};
        assert_eq!(chat_wheel_zoom(1.0, 3.0), Some(1.1));
        assert_eq!(chat_wheel_zoom(1.0, -3.0), Some(0.9));
        assert_eq!(chat_wheel_zoom(1.0, 0.0), None);
        assert_eq!(chat_wheel_zoom(MAX_CHAT_ZOOM, 1.0), None);
        assert_eq!(chat_wheel_zoom(MIN_CHAT_ZOOM, -1.0), None);
        assert_eq!(chat_wheel_zoom(0.7, -1.0), Some(MIN_CHAT_ZOOM));
    }
}
