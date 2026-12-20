//! Pure Rust ChatStream rev 11 state machine, diff engine, thought gist, slash commands, and prompt recall.

pub mod bars;
pub mod diff;
pub mod display;
pub mod gist;
pub mod js;
pub mod markdown;
pub mod model;
pub mod recall;
pub mod slash;
pub mod wire;

pub use diff::{line_diff, parse_unified_diff, DiffKind, DiffLine, DiffResult};
pub use display::{DisplayBlock, ToolState, ToolView};
pub use gist::{short_model, step_window, thought_gist};
pub use model::{ChatItem, ChatModel, ItemBody, ItemKey};
pub use recall::Recall;
pub use slash::{match_commands, offered_commands, SlashCommand};
pub use wire::{ClientMessage, HostFrame, LineBuffer, Wire};
