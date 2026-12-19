//! Typed wire protocol schemas for SessionDeck daemon, host, PR board, swarm, and MCP APIs.

pub mod events;
pub mod gateway;
pub mod mcp;
pub mod pr_board;
pub mod session;
pub mod settings;
pub mod swarm;
pub mod usage;

#[cfg(test)]
pub(crate) mod test_util;

pub use events::*;
pub use gateway::*;
pub use mcp::*;
pub use pr_board::*;
pub use session::*;
pub use settings::*;
pub use swarm::*;
pub use usage::*;

#[derive(Debug, thiserror::Error)]
pub enum ProtocolError {
    #[error("invalid JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error("event has no string \"type\" field")]
    MissingType,
}
