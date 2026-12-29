//! Shared domain types and service contracts across all `sd-daemon` modules.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use sd_host::HostRecord;
use sd_protocol::Board;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum SessionProvider {
    #[default]
    Claude,
    Codex,
    Agy,
    OpenCode,
    Aeh,
}

impl SessionProvider {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Claude => "Claude",
            Self::Codex => "Codex",
            Self::Agy => "Agy",
            Self::OpenCode => "OpenCode",
            Self::Aeh => "Aeh",
        }
    }

    pub fn parse_ci(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "claude" => Some(Self::Claude),
            "codex" => Some(Self::Codex),
            "agy" => Some(Self::Agy),
            "opencode" => Some(Self::OpenCode),
            "aeh" => Some(Self::Aeh),
            _ => None,
        }
    }
}

impl std::fmt::Display for SessionProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum SessionState {
    Completed,
    Awaiting,
    #[default]
    Idle,
    Working,
    Error,
    Scheduled,
    Hibernated,
}

impl SessionState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "Completed",
            Self::Awaiting => "Awaiting",
            Self::Idle => "Idle",
            Self::Working => "Working",
            Self::Error => "Error",
            Self::Scheduled => "Scheduled",
            Self::Hibernated => "Hibernated",
        }
    }

    pub fn from_status(status: &str) -> Self {
        match status.to_ascii_lowercase().as_str() {
            "busy" => Self::Working,
            "waiting" => Self::Awaiting,
            "scheduled" => Self::Scheduled,
            "hibernated" => Self::Hibernated,
            "idle" => Self::Completed,
            "shell" => Self::Working,
            _ => Self::Idle,
        }
    }

    pub fn parse_exact(s: &str) -> Option<Self> {
        match s {
            "Completed" => Some(Self::Completed),
            "Awaiting" => Some(Self::Awaiting),
            "Idle" => Some(Self::Idle),
            "Working" => Some(Self::Working),
            "Error" => Some(Self::Error),
            "Scheduled" => Some(Self::Scheduled),
            "Hibernated" => Some(Self::Hibernated),
            _ => None,
        }
    }
}

impl std::fmt::Display for SessionState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SessionInfo {
    pub provider: SessionProvider,
    pub pid: u32,
    pub session_id: String,
    pub cwd: String,
    pub name: String,
    pub status: String,
    pub version: String,
    pub kind: String,
    pub model: String,
    pub effort: String,
    pub last_tool: String,
    pub title: String,
    pub context_tokens: i64,
    pub context_window: i64,
    pub output_tokens: i64,
    pub api_error: bool,
    pub error_text: String,
    pub subagents_active: i32,
    pub subagents_total: i32,
    pub background_tasks: i32,
    pub folded_threads: Vec<SessionInfo>,
    pub background_work: i32,
    pub background_shells: i32,
    pub started_at: Option<DateTime<Utc>>,
    pub updated_at: Option<DateTime<Utc>>,
    pub status_updated_at: Option<DateTime<Utc>>,
    pub transcript_path: String,
    pub config_dir: String,
}

impl SessionInfo {
    pub fn short_id(&self) -> &str {
        let len = self.session_id.len().min(8);
        &self.session_id[..len]
    }

    pub fn display_name(&self) -> &str {
        if !self.name.is_empty() {
            &self.name
        } else if !self.title.is_empty() {
            &self.title
        } else {
            self.short_id()
        }
    }

    pub fn idle_seconds(&self, now: DateTime<Utc>) -> i64 {
        match self.updated_at {
            Some(at) => (now - at).num_seconds().max(0),
            None => -1,
        }
    }

    pub fn context_display(&self) -> String {
        if self.context_tokens >= 1000 {
            format!("{:.1}k", self.context_tokens as f64 / 1000.0)
        } else {
            self.context_tokens.to_string()
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct ScanResult {
    pub sessions: Vec<SessionInfo>,
    pub hosts: Vec<HostRecord>,
    pub parents: HashMap<u32, u32>,
    pub unowned: Vec<SessionInfo>,
    pub claude_discovered: usize,
    pub codex_discovered: usize,
    pub elapsed_ms: u64,
}

/// Mobile-safe catalog row (camelCase JSON, never carries host port or token).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct CatalogEntry {
    pub host_id: String,
    pub session_id: String,
    pub provider: String,
    pub name: String,
    pub model_chip: String,
    pub effort: String,
    pub state: String,
    pub state_since_ms: i64,
    pub subagents: i32,
    pub group: String,
    pub group_order: i32,
    pub sort_priority: i32,
    pub cwd: String,
    pub host_exited: bool,
    pub mobile_ready: bool,
    pub read_at_ms: i64,
    pub kind: String,
    pub chat_ready: bool,
}

/// Crash-recovery session entry persisted in `active-sessions.json` (PascalCase).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct SavedSession {
    pub id: String,
    pub cwd: String,
    pub name: String,
    pub model: String,
    pub last_seen: i64,
    pub last_changed: i64,
    pub profile: String,
    pub kind: String,
    pub provider: SessionProvider,
    #[serde(flatten)]
    pub unknown: Map<String, Value>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ChatRestore {
    pub mode: String,
    pub effort: String,
    pub model: String,
}

impl ChatRestore {
    pub fn of(host: &HostRecord) -> Option<Self> {
        host.is_chat().then(|| Self {
            mode: host.permission_mode.clone(),
            effort: host.effort.clone(),
            model: host.model.clone(),
        })
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct StartRequest {
    pub provider: String,
    pub cwd: String,
    pub name: String,
    pub prompt: String,
    pub model: String,
    pub effort: String,
    pub chat: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StartPlan {
    pub session_id: String,
    pub provider: String,
    pub command: String,
    pub cwd: String,
    pub title: Option<String>,
    pub prompt: String,
    pub kind: String,
    pub restore: Option<ChatRestore>,
    pub profile: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FoldedSource {
    pub transcript_path: String,
    pub provider: SessionProvider,
    pub kind: String,
    pub cwd: String,
    pub updated_at: Option<DateTime<Utc>>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PrSessionSource {
    pub session_id: String,
    pub provider: SessionProvider,
    pub kind: String,
    pub cwd: String,
    pub updated_at: Option<DateTime<Utc>>,
    pub transcript_path: String,
    pub folded: Vec<FoldedSource>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AgentView {
    pub name: String,
    pub provider: String,
    pub state: String,
    pub clickable: bool,
}

#[derive(Clone, Debug)]
pub struct PrBoardUpdate {
    pub board: Board,
    pub full_change: bool,
    pub signature: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpkeepCandidate {
    pub host_id: String,
    pub session_id: String,
    pub provider: SessionProvider,
    pub running_version: String,
    pub host_protocol: i32,
    pub chat_revision: i32,
    pub is_chat: bool,
    pub has_exited: bool,
    pub hibernated: bool,
    pub state: SessionState,
    pub state_since: DateTime<Utc>,
    pub read_at: Option<DateTime<Utc>>,
    pub woken_at: Option<DateTime<Utc>>,
    pub env_behind: bool,
    pub can_restart: bool,
    pub can_hibernate: bool,
    pub has_active_work: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpkeepDecision {
    pub host_id: String,
    pub session_id: String,
    pub reason: String,
    pub ledger_kind: String,
    pub ledger_target: String,
}

/// On-disk record in `devices.json` (PascalCase matching `Gateway/DeviceStore.cs`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct PairedDevice {
    pub id: String,
    pub name: String,
    pub token_hash: String,
    pub paired_at_utc: DateTime<Utc>,
    pub last_seen_utc: DateTime<Utc>,
}

/// Answer to a `/desktop/*` HTTP route.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DesktopResponse {
    pub status: u16,
    pub json: Option<String>,
}

impl DesktopResponse {
    pub fn of<T: Serialize>(status: u16, value: &T) -> Self {
        Self { status, json: Some(serde_json::to_string(value).unwrap_or_else(|_| "null".into())) }
    }

    pub fn error(status: u16, message: impl Into<String>) -> Self {
        Self::of(status, &serde_json::json!({ "error": message.into() }))
    }

    pub fn no_content() -> Self {
        Self { status: 204, json: None }
    }

    pub fn not_found() -> Self {
        Self { status: 404, json: None }
    }

    pub fn method_not_allowed() -> Self {
        Self { status: 405, json: None }
    }

    pub fn bad_json() -> Self {
        Self::error(400, "The body is not the JSON object this route takes.")
    }
}

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Service boundary between `GatewayServer` and `DesktopDaemonContext` (mirrors `IDesktopApi`).
pub trait DesktopApi: Send + Sync {
    fn claim(&self);
    fn release(&self);
    fn initial_frames(&self) -> Vec<String>;
    fn sessions_frame(&self) -> String;
    fn settings_frame(&self) -> String;
    fn devices_frame(&self) -> String;
    fn handle_async<'a>(&'a self, method: &'a str, path: &'a str, body: Vec<u8>) -> BoxFuture<'a, DesktopResponse>;
}
