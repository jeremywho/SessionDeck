//! Embedded alacritty_terminal + GPUI cell-grid terminal pane with parity to deck.html's xterm.js panes.

pub mod grid;
pub mod keys;
pub mod links;
pub mod palette;
mod scrollbar;
pub mod view;

pub use grid::{CursorShape, LinkHit, LinkSpan, RenderSnapshot, SelectionType, Side, TerminalEmulator};
pub use keys::{KeyInput, KeyModes, TerminalKeyAction, encode_key, encode_paste};
pub use links::link_at_cell;
pub use palette::{TerminalPalette, TerminalScheme, resolve_cell, resolve_color};
pub use view::{KEY_CONTEXT, PasteContent, TerminalCallbacks, TerminalLook, TerminalView};
