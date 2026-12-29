//! Wire and on-disk records shared between `sd-host`, `sd-daemon`, and C# SessionDeck hosts.
//!
//! Field casing is intentionally `PascalCase` to remain 100% compatible with existing `hosts/<id>.json`
//! records written by `.NET` hosts during coexistence and cutover.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::chat_frames::CHAT_KIND;

fn default_provider() -> String {
    "Claude".to_string()
}

fn default_cols() -> i16 {
    120
}

fn default_rows() -> i16 {
    30
}

fn default_ring_bytes() -> usize {
    4 * 1024 * 1024
}

/// JSON specification delivered on stdin when launching `SessionDeck.exe --host`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "PascalCase", default)]
pub struct HostSpec {
    pub id: String,
    pub session_id: String,
    #[serde(default = "default_provider")]
    pub provider: String,
    pub command_line: String,
    pub cwd: String,
    #[serde(default = "default_cols")]
    pub cols: i16,
    #[serde(default = "default_rows")]
    pub rows: i16,
    pub hosts_dir: String,
    #[serde(default = "default_ring_bytes")]
    pub ring_bytes: usize,
    pub initial_prompt: String,
    pub title: String,
    pub profile: String,
    pub kind: String,
    pub history_path: String,
    pub restore_mode: String,
    pub restore_effort: String,
    pub restore_model: String,
    pub chat_resume_command: String,
    pub claude_sessions_dir: String,
    pub chat_model_fixed: bool,
    pub agy_brain: String,
}

impl Default for HostSpec {
    fn default() -> Self {
        Self {
            id: String::new(),
            session_id: String::new(),
            provider: default_provider(),
            command_line: String::new(),
            cwd: String::new(),
            cols: default_cols(),
            rows: default_rows(),
            hosts_dir: String::new(),
            ring_bytes: default_ring_bytes(),
            initial_prompt: String::new(),
            title: String::new(),
            profile: String::new(),
            kind: String::new(),
            history_path: String::new(),
            restore_mode: String::new(),
            restore_effort: String::new(),
            restore_model: String::new(),
            chat_resume_command: String::new(),
            claude_sessions_dir: String::new(),
            chat_model_fixed: false,
            agy_brain: String::new(),
        }
    }
}

/// Public host record persisted to `hosts/<id>.json`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "PascalCase", default)]
pub struct HostRecord {
    pub id: String,
    pub session_id: String,
    #[serde(default = "default_provider")]
    pub provider: String,
    pub command_line: String,
    pub cwd: String,
    pub host_pid: u32,
    pub host_start_ticks: i64,
    pub child_pid: u32,
    pub port: u16,
    pub token: String,
    pub title: String,
    pub started_at: DateTime<Utc>,
    pub exit_code: Option<u32>,
    pub exited_at: Option<DateTime<Utc>>,
    pub agent_status: String,
    pub last_event: String,
    pub last_tool: String,
    pub status_at: Option<DateTime<Utc>>,
    pub transcript_path: String,
    pub model: String,
    pub child_conversations: Vec<String>,
    #[serde(skip)]
    pub hook_events: u32,
    pub host_bin: String,
    pub profile: String,
    pub pending: bool,
    pub kind: String,
    pub chat_revision: i32,
    pub routing_env: Option<String>,
    pub permission_mode: String,
    pub effort: String,
    pub context_tokens: i64,
    pub context_window: i64,
    pub protocol: i32,
    pub hibernated: bool,
    pub hibernated_at: Option<DateTime<Utc>>,
}

impl Default for HostRecord {
    fn default() -> Self {
        Self {
            id: String::new(),
            session_id: String::new(),
            provider: default_provider(),
            command_line: String::new(),
            cwd: String::new(),
            host_pid: 0,
            host_start_ticks: 0,
            child_pid: 0,
            port: 0,
            token: String::new(),
            title: String::new(),
            started_at: DateTime::<Utc>::UNIX_EPOCH,
            exit_code: None,
            exited_at: None,
            agent_status: String::new(),
            last_event: String::new(),
            last_tool: String::new(),
            status_at: None,
            transcript_path: String::new(),
            model: String::new(),
            child_conversations: Vec::new(),
            hook_events: 0,
            host_bin: String::new(),
            profile: String::new(),
            pending: false,
            kind: String::new(),
            chat_revision: 0,
            routing_env: None,
            permission_mode: String::new(),
            effort: String::new(),
            context_tokens: 0,
            context_window: 0,
            protocol: 0,
            hibernated: false,
            hibernated_at: None,
        }
    }
}

impl HostRecord {
    pub const CURRENT_PROTOCOL: i32 = 4;

    pub fn is_chat(&self) -> bool {
        self.kind == CHAT_KIND
    }

    pub fn has_exited(&self) -> bool {
        self.exit_code.is_some()
    }

    pub fn is_hibernated(&self) -> bool {
        self.hibernated
    }

    pub fn was_killed(&self) -> bool {
        matches!(self.exit_code, Some(0x4001_0004 | 0xC000_013A | 0xC000_013B))
    }
}
