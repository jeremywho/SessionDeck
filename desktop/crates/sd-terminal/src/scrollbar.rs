use gpui_kit::{Bounds, Pixels, Point, point, px, size};

/// deck.html widens xterm's overlay scrollbar to a 10 px strip holding a 6 px thumb 2 px from its left edge.
pub const STRIP_WIDTH: f32 = 10.0;
pub const THUMB_WIDTH: f32 = 6.0;
pub const THUMB_INSET: f32 = 2.0;
pub const MIN_THUMB_HEIGHT: f32 = 24.0;

/// xterm's slider colours as deck.html sets them, by state: at rest, under the pointer, being dragged.
pub const ALPHA_IDLE: f32 = 0.22;
pub const ALPHA_HOVER: f32 = 0.34;
pub const ALPHA_DRAG: f32 = 0.46;

/// The overlay scrollbar at the right edge of a pane, laid out for one place in history.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Scrollbar {
    left: f32,
    top: f32,
    height: f32,
    thumb_top: f32,
    thumb_height: f32,
    history: usize,
}

impl Scrollbar {
    /// `None` when there is no history to scroll through (the alternate screen has none).
    pub fn layout(
        bounds: Bounds<Pixels>,
        rows: usize,
        history: usize,
        display_offset: usize,
    ) -> Option<Self> {
        let height = f32::from(bounds.size.height);
        if history == 0 || height <= 0.0 {
            return None;
        }
        let total = (history + rows.max(1)) as f32;
        let thumb_height = (rows.max(1) as f32 / total * height)
            .max(MIN_THUMB_HEIGHT)
            .min(height);
        let mut bar = Self {
            left: f32::from(bounds.origin.x + bounds.size.width) - STRIP_WIDTH,
            top: f32::from(bounds.origin.y),
            height,
            thumb_top: 0.0,
            thumb_height,
            history,
        };
        let above = history - display_offset.min(history);
        bar.thumb_top = above as f32 / history as f32 * bar.travel();
        Some(bar)
    }

    fn travel(&self) -> f32 {
        (self.height - self.thumb_height).max(0.0)
    }

    /// The strip the pointer can hit: the full height of the pane.
    pub fn strip(&self) -> Bounds<Pixels> {
        Bounds::new(
            point(px(self.left), px(self.top)),
            size(px(STRIP_WIDTH), px(self.height)),
        )
    }

    pub fn thumb(&self) -> Bounds<Pixels> {
        Bounds::new(
            point(px(self.left + THUMB_INSET), px(self.top + self.thumb_top)),
            size(px(THUMB_WIDTH), px(self.thumb_height)),
        )
    }

    pub fn contains(&self, position: Point<Pixels>) -> bool {
        self.strip().contains(&position)
    }

    /// Whether a pointer at `y` is on the thumb (any x within the strip counts).
    pub fn on_thumb(&self, y: Pixels) -> bool {
        let y = f32::from(y) - self.top;
        (self.thumb_top..self.thumb_top + self.thumb_height).contains(&y)
    }

    /// Where a press at `y` holds the thumb, from its top: where it was hit, or its middle for a press on the
    /// track, which brings the thumb's middle to the pointer.
    pub fn grab_at(&self, y: Pixels) -> f32 {
        if self.on_thumb(y) {
            f32::from(y) - self.top - self.thumb_top
        } else {
            self.thumb_height / 2.0
        }
    }

    /// The display offset that puts the thumb, held `grab` from its top, under a pointer at `y`.
    pub fn offset_for_pointer(&self, y: Pixels, grab: f32) -> usize {
        let travel = self.travel();
        if travel <= 0.0 {
            return 0;
        }
        let fraction = ((f32::from(y) - self.top - grab) / travel).clamp(0.0, 1.0);
        let above = (fraction * self.history as f32).round() as usize;
        self.history - above.min(self.history)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pane(height: f32) -> Bounds<Pixels> {
        Bounds::new(point(px(100.0), px(50.0)), size(px(400.0), px(height)))
    }

    #[test]
    fn there_is_no_scrollbar_without_history() {
        assert_eq!(Scrollbar::layout(pane(400.0), 20, 0, 0), None);
        assert_eq!(Scrollbar::layout(pane(0.0), 20, 100, 0), None);
    }

    #[test]
    fn the_thumb_is_the_share_of_the_lines_on_screen_and_sits_by_the_offset() {
        let bar = Scrollbar::layout(pane(400.0), 20, 60, 0).unwrap();
        assert_eq!(bar.strip(), Bounds::new(point(px(490.0), px(50.0)), size(px(10.0), px(400.0))));
        assert_eq!(bar.thumb().size, size(px(6.0), px(100.0)));
        assert_eq!(bar.thumb().origin, point(px(492.0), px(350.0)), "at the bottom of history");
        let top = Scrollbar::layout(pane(400.0), 20, 60, 60).unwrap();
        assert_eq!(top.thumb().origin.y, px(50.0), "at the top of history");
        let mid = Scrollbar::layout(pane(400.0), 20, 60, 30).unwrap();
        assert_eq!(mid.thumb().origin.y, px(200.0));
        let clamped = Scrollbar::layout(pane(400.0), 20, 60, 999).unwrap();
        assert_eq!(clamped.thumb().origin.y, px(50.0));
    }

    #[test]
    fn a_long_history_keeps_a_thumb_big_enough_to_grab() {
        let bar = Scrollbar::layout(pane(400.0), 20, 20_000, 0).unwrap();
        assert_eq!(bar.thumb().size.height, px(MIN_THUMB_HEIGHT));
        assert_eq!(bar.thumb().origin.y, px(50.0 + 400.0 - MIN_THUMB_HEIGHT));
        let tiny = Scrollbar::layout(pane(10.0), 20, 5, 0).unwrap();
        assert_eq!(tiny.thumb().size.height, px(10.0), "never taller than the pane");
        assert_eq!(tiny.offset_for_pointer(px(55.0), 0.0), 0, "a thumb with nowhere to go");
    }

    #[test]
    fn the_strip_and_thumb_are_hit_by_position() {
        let bar = Scrollbar::layout(pane(400.0), 20, 60, 30).unwrap();
        assert!(bar.contains(point(px(490.0), px(50.0))));
        assert!(bar.contains(point(px(499.0), px(449.0))));
        assert!(!bar.contains(point(px(489.0), px(200.0))));
        assert!(!bar.contains(point(px(495.0), px(451.0))));
        assert!(bar.on_thumb(px(200.0)));
        assert!(bar.on_thumb(px(299.0)));
        assert!(!bar.on_thumb(px(300.0)));
        assert!(!bar.on_thumb(px(199.0)));
    }

    #[test]
    fn a_pointer_maps_back_to_an_offset_across_the_whole_of_history() {
        let bar = Scrollbar::layout(pane(400.0), 20, 60, 0).unwrap();
        assert_eq!(bar.offset_for_pointer(px(50.0), 0.0), 60);
        assert_eq!(bar.offset_for_pointer(px(350.0), 0.0), 0);
        assert_eq!(bar.offset_for_pointer(px(200.0), 0.0), 30);
        assert_eq!(bar.offset_for_pointer(px(-500.0), 0.0), 60, "above the pane is the top");
        assert_eq!(bar.offset_for_pointer(px(5000.0), 0.0), 0, "below it is the bottom");
        for offset in 0..=60 {
            let at = Scrollbar::layout(pane(400.0), 20, 60, offset).unwrap();
            let y = at.thumb().origin.y + px(10.0);
            assert_eq!(at.offset_for_pointer(y, at.grab_at(y)), offset, "holding the thumb still keeps {offset}");
        }
    }

    #[test]
    fn a_press_on_the_track_centres_the_thumb_on_the_pointer() {
        let bar = Scrollbar::layout(pane(400.0), 20, 60, 0).unwrap();
        assert_eq!(bar.grab_at(px(360.0)), 10.0, "on the thumb: held where it was hit");
        let grab = bar.grab_at(px(100.0));
        assert_eq!(grab, 50.0, "on the track: held by its middle");
        assert_eq!(bar.offset_for_pointer(px(250.0), grab), 30);
        assert_eq!(bar.offset_for_pointer(px(60.0), grab), 60);
    }
}
