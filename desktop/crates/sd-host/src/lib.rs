//! Pure-Rust SessionDeck `--host` runtime: ConPTY terminal host, stream-json / Codex app-server /
//! ACP chat host, hooks, ring scrollback, and loopback WebSocket/HTTP server.
//!
//! Zero UI or graphics dependencies so each background `--host` process stays tiny (~3-6 MB WS).

pub mod chat_agent;
pub mod chat_attachments;
pub mod chat_frames;
pub mod chat_lines;
pub mod chat_names;
pub mod spec;

// Wave 3A-1 (p3a-host-core)
pub mod child_job;
pub mod conpty;
pub mod hooks;
pub mod liveness;
pub mod pipe_child;
pub mod record_gate;
pub mod ring;
pub mod tcp_peer;
pub mod title_marks;

// Wave 3A-2 (p3a-chat-stream)
pub mod chat_live;
pub mod chat_sessions;
pub mod chat_stream;
pub mod chat_transcript;

// Wave 3A-3 (p3a-codex-chat)
pub mod codex_chat;

// Wave 3A-4 (p3a-acp-agy)
pub mod acp_chat;
pub mod agy_disk;
pub mod agy_mcp;
pub mod agy_swarm;
pub mod agy_swarm_board;
pub mod agy_times;
pub mod agy_watch;

// Wave 3A-5 (p3a-host-server)
pub mod host_program;

pub use chat_agent::{ChatAgent, ChatEffect, ChatEffectKind, ChatSeed};
pub use spec::{HostRecord, HostSpec};
