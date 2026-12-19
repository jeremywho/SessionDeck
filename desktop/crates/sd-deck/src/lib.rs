//! Pure multi-column deck layout model (columns, tabs, splits, spacers, PR pane, unpinned flyouts),
//! ported from `DeckModel.cs`, with the pinned-column geometry `deck.html` uses.

pub mod geometry;
pub mod layout;
pub mod model;

pub use geometry::{drop_target, drop_zone_side, tab_strip_widths, DividerDrag, DropColumn, DropSide, DropTarget};
pub use layout::{DeckColumn, DeckHost, DeckLayout, DeckTab, HostRef, PR_PANEL};
pub use model::{DeckGroup, DeckModel, GroupId};
