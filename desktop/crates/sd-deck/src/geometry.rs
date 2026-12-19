//! Pixel geometry of the pinned columns, as `deck.html` lays them out. Every index here is an index
//! into the pinned columns (`DeckModel::pinned`), not into all groups.

/// Where a tab or spacer dropped on a column goes: a new column on that side, or into the column.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DropSide {
    Left,
    Center,
    Right,
}

/// A drop's column (pinned index), side, and the span the drop highlight covers, in pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DropTarget {
    pub group: usize,
    pub side: DropSide,
    pub left: f64,
    pub right: f64,
}

/// What the drop geometry needs to know of a pinned column.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DropColumn {
    pub fraction: f64,
    pub is_pr_pane: bool,
}

/// The sum of the fractions, or 1 when they sum to nothing (`|| 1` in `deck.html`).
pub fn fraction_total(fractions: &[f64]) -> f64 {
    let total: f64 = fractions.iter().sum();
    if total == 0.0 || total.is_nan() { 1.0 } else { total }
}

/// Each pinned column's width in pixels: its share of the fraction total. Panes, strips and drop
/// targets all use this, so a strip always sits over its pane.
pub fn tab_strip_widths(fractions: &[f64], width: f64) -> Vec<f64> {
    let total = fraction_total(fractions);
    fractions.iter().map(|f| f / total * width).collect()
}

/// The side a drop `offset` pixels into a column `column_width` wide lands on. The outer quarter of
/// each side, at most 160 px, splits; the middle moves into the column. The PR column takes no tab,
/// so it splits at its middle.
pub fn drop_zone_side(offset: f64, column_width: f64, is_pr_pane: bool) -> DropSide {
    zone(offset, 0.0, column_width, is_pr_pane).0
}

fn zone(x: f64, left: f64, w: f64, is_pr_pane: bool) -> (DropSide, f64, f64) {
    if is_pr_pane {
        let mid = left + w / 2.0;
        return if x < mid { (DropSide::Left, left, mid) } else { (DropSide::Right, mid, left + w) };
    }
    let edge = (w * 0.25).min(160.0);
    if x < left + edge {
        (DropSide::Left, left, left + edge)
    } else if x > left + w - edge {
        (DropSide::Right, left + w - edge, left + w)
    } else {
        (DropSide::Center, left, left + w)
    }
}

/// The drop target under `x` across the pinned columns of a deck `width` pixels wide (the edge
/// dock excluded). Past the last column counts as the last column.
pub fn drop_target(columns: &[DropColumn], x: f64, width: f64) -> DropTarget {
    let width = width.max(1.0);
    if columns.is_empty() {
        return DropTarget { group: 0, side: DropSide::Center, left: 0.0, right: width };
    }
    let fractions: Vec<f64> = columns.iter().map(|c| c.fraction).collect();
    let total = fraction_total(&fractions);
    let mut left = 0.0;
    for (i, column) in columns.iter().enumerate() {
        let w = column.fraction / total * width;
        if x <= left + w || i == columns.len() - 1 {
            let (side, l, r) = zone(x, left, w, column.is_pr_pane);
            return DropTarget { group: i, side, left: l, right: r };
        }
        left += w;
    }
    unreachable!("the last column always matches")
}

/// A divider drag between pinned columns `left` and `left + 1`, captured when the drag starts the
/// way `deck.html` does: the pointer then sets the boundary absolutely, so overshooting the clamp
/// and coming back resumes at the pointer.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DividerDrag {
    left: usize,
    total: f64,
    left_start: f64,
    left_share: f64,
    pair: f64,
}

impl DividerDrag {
    /// None when there is no column to the right of `left`.
    pub fn begin(fractions: &[f64], left: usize) -> Option<Self> {
        if left + 1 >= fractions.len() {
            return None;
        }
        let total = fraction_total(fractions);
        let left_start = fractions[..left].iter().sum::<f64>() / total;
        Some(Self {
            left,
            total,
            left_start,
            left_share: fractions[left] / total,
            pair: (fractions[left] + fractions[left + 1]) / total,
        })
    }

    pub fn left(&self) -> usize {
        self.left
    }

    /// Where the divider sat when the drag began, as a share of the deck's width.
    pub fn boundary(&self) -> f64 {
        self.left_start + self.left_share
    }

    /// The pair's new fractions for a pointer at `pointer` (a share of the deck's width). The left
    /// column keeps 15% to 85% of the pair, and the pair's sum is unchanged.
    pub fn fractions_at(&self, pointer: f64) -> (f64, f64) {
        let a = (pointer - self.left_start).min(0.85 * self.pair).max(0.15 * self.pair);
        (a * self.total, (self.pair - a) * self.total)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cols(fracs: &[f64]) -> Vec<DropColumn> {
        fracs.iter().map(|&fraction| DropColumn { fraction, is_pr_pane: false }).collect()
    }

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-9
    }

    #[test]
    fn widths_are_shares_of_the_total() {
        assert_eq!(tab_strip_widths(&[0.5, 0.3, 0.2], 1000.0), vec![500.0, 300.0, 200.0]);
        assert_eq!(tab_strip_widths(&[1.0, 1.0], 800.0), vec![400.0, 400.0]);
        assert_eq!(tab_strip_widths(&[0.0, 0.0], 800.0), vec![0.0, 0.0]);
        assert!(tab_strip_widths(&[], 800.0).is_empty());
    }

    #[test]
    fn the_outer_quarter_splits_and_the_middle_moves() {
        assert_eq!(drop_zone_side(10.0, 400.0, false), DropSide::Left);
        assert_eq!(drop_zone_side(99.9, 400.0, false), DropSide::Left);
        assert_eq!(drop_zone_side(100.0, 400.0, false), DropSide::Center);
        assert_eq!(drop_zone_side(300.0, 400.0, false), DropSide::Center);
        assert_eq!(drop_zone_side(300.1, 400.0, false), DropSide::Right);
    }

    #[test]
    fn the_split_zone_is_capped_at_160_px() {
        assert_eq!(drop_zone_side(159.0, 2000.0, false), DropSide::Left);
        assert_eq!(drop_zone_side(170.0, 2000.0, false), DropSide::Center);
        assert_eq!(drop_zone_side(1830.0, 2000.0, false), DropSide::Center);
        assert_eq!(drop_zone_side(1841.0, 2000.0, false), DropSide::Right);
    }

    #[test]
    fn the_pr_column_splits_at_its_middle_and_never_takes_the_tab() {
        assert_eq!(drop_zone_side(199.0, 400.0, true), DropSide::Left);
        assert_eq!(drop_zone_side(200.0, 400.0, true), DropSide::Right);
        assert_eq!(drop_zone_side(200.0, 400.0, false), DropSide::Center);
    }

    #[test]
    fn a_drop_finds_its_column_and_highlight_span() {
        let c = cols(&[0.5, 0.25, 0.25]);
        assert_eq!(drop_target(&c, 100.0, 1000.0), DropTarget { group: 0, side: DropSide::Left, left: 0.0, right: 125.0 });
        assert_eq!(drop_target(&c, 125.0, 1000.0), DropTarget { group: 0, side: DropSide::Center, left: 0.0, right: 500.0 });
        assert_eq!(drop_target(&c, 450.0, 1000.0), DropTarget { group: 0, side: DropSide::Right, left: 375.0, right: 500.0 });
        assert_eq!(drop_target(&c, 500.0, 1000.0).group, 0);
        assert_eq!(drop_target(&c, 510.0, 1000.0), DropTarget { group: 1, side: DropSide::Left, left: 500.0, right: 562.5 });
        assert_eq!(drop_target(&c, 650.0, 1000.0).side, DropSide::Center);
        assert_eq!(drop_target(&c, 990.0, 1000.0), DropTarget { group: 2, side: DropSide::Right, left: 937.5, right: 1000.0 });
    }

    #[test]
    fn a_drop_past_the_end_lands_on_the_last_column() {
        let c = cols(&[0.5, 0.5]);
        let t = drop_target(&c, 5000.0, 1000.0);
        assert_eq!((t.group, t.side), (1, DropSide::Right));
    }

    #[test]
    fn a_drop_on_an_empty_deck_moves_into_column_zero() {
        assert_eq!(drop_target(&[], 40.0, 600.0), DropTarget { group: 0, side: DropSide::Center, left: 0.0, right: 600.0 });
        assert_eq!(drop_target(&[], 40.0, 0.0).right, 1.0);
    }

    #[test]
    fn a_drop_on_the_pr_column_splits_at_its_middle() {
        let c = vec![DropColumn { fraction: 0.5, is_pr_pane: false }, DropColumn { fraction: 0.5, is_pr_pane: true }];
        assert_eq!(drop_target(&c, 700.0, 1000.0), DropTarget { group: 1, side: DropSide::Left, left: 500.0, right: 750.0 });
        assert_eq!(drop_target(&c, 760.0, 1000.0), DropTarget { group: 1, side: DropSide::Right, left: 750.0, right: 1000.0 });
    }

    #[test]
    fn a_divider_keeps_each_side_between_15_and_85_percent_of_the_pair() {
        let d = DividerDrag::begin(&[0.5, 0.3, 0.2], 0).unwrap();
        assert!(close(d.boundary(), 0.5));
        let (a, b) = d.fractions_at(0.6);
        assert!(close(a, 0.6) && close(b, 0.2));
        let (a, b) = d.fractions_at(1.0);
        assert!(close(a, 0.68) && close(b, 0.12));
        let (a, b) = d.fractions_at(-1.0);
        assert!(close(a, 0.12) && close(b, 0.68));
        let (a, b) = d.fractions_at(0.6);
        assert!(close(a, 0.6) && close(b, 0.2), "back inside the clamp the pointer rules again");
    }

    #[test]
    fn a_divider_works_in_shares_when_fractions_do_not_sum_to_one() {
        let d = DividerDrag::begin(&[1.0, 1.0, 2.0], 1).unwrap();
        assert!(close(d.boundary(), 0.5));
        let (a, b) = d.fractions_at(0.4);
        assert!(close(a, 0.6) && close(b, 2.4));
        let (a, b) = d.fractions_at(0.9);
        assert!(close(a, 2.55) && close(b, 0.45));
    }

    #[test]
    fn the_last_column_has_no_divider() {
        assert!(DividerDrag::begin(&[0.5, 0.5], 1).is_none());
        assert!(DividerDrag::begin(&[], 0).is_none());
    }
}
