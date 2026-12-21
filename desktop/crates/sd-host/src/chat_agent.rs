//! Pure translator trait for non-stream-json chat agents (`CodexChat`, `AcpChat`), mirroring `Host/ChatAgent.cs`.

use chrono::{DateTime, Utc};
use serde_json::{Value, json};

use crate::spec::HostRecord;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChatEffectKind {
    ToCli,
    Durable,
    Live,
    Frame,
    Reply,
    Reset,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChatSeed {
    pub session: String,
    pub title: String,
    pub path: String,
    pub lines: Vec<Vec<u8>>,
    pub earlier: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChatEffect {
    pub kind: ChatEffectKind,
    pub data: Vec<u8>,
    pub tag: String,
    pub seed: Option<ChatSeed>,
}

impl ChatEffect {
    pub fn to_cli(data: impl Into<Vec<u8>>) -> Self {
        Self { kind: ChatEffectKind::ToCli, data: data.into(), tag: String::new(), seed: None }
    }

    pub fn durable(data: impl Into<Vec<u8>>) -> Self {
        Self { kind: ChatEffectKind::Durable, data: data.into(), tag: String::new(), seed: None }
    }

    pub fn live(data: impl Into<Vec<u8>>) -> Self {
        Self { kind: ChatEffectKind::Live, data: data.into(), tag: String::new(), seed: None }
    }

    pub fn frame(data: impl Into<Vec<u8>>) -> Self {
        Self { kind: ChatEffectKind::Frame, data: data.into(), tag: String::new(), seed: None }
    }

    pub fn reply(tag: impl Into<String>, data: impl Into<Vec<u8>>) -> Self {
        Self { kind: ChatEffectKind::Reply, data: data.into(), tag: tag.into(), seed: None }
    }

    pub fn reset(seed: ChatSeed) -> Self {
        Self { kind: ChatEffectKind::Reset, data: Vec::new(), tag: String::new(), seed: Some(seed) }
    }
}

pub trait ChatAgent: Send {
    fn start(&mut self) -> Vec<ChatEffect>;
    #[allow(clippy::wrong_self_convention)]
    fn from_cli(&mut self, message: &Value, record: &mut HostRecord, now: DateTime<Utc>) -> Vec<ChatEffect>;
    #[allow(clippy::wrong_self_convention)]
    fn from_viewer(&mut self, line: &Value, record: &mut HostRecord, now: DateTime<Utc>) -> Vec<ChatEffect>;
    fn tick(&mut self, record: &mut HostRecord, now: DateTime<Utc>) -> Vec<ChatEffect>;
    fn history(&mut self, request: &str, uuid: &str, tag: &str) -> Vec<ChatEffect>;
    fn sessions(&mut self, request: &str, tag: &str) -> Vec<ChatEffect>;
    fn resume(&mut self, request: &str, session: &str, tag: &str) -> Vec<ChatEffect>;
    fn commands(&mut self, request: &str, tag: &str) -> Vec<ChatEffect>;
    fn rename(&mut self, request: &str, name: &str, tag: &str, record: &mut HostRecord) -> Vec<ChatEffect>;
    fn catalog_frame(&self) -> String;
    fn settings_frame(&self) -> String;

    fn goal_frame(&self) -> String {
        String::new()
    }

    fn state_frames(&self) -> Vec<String> {
        Vec::new()
    }

    fn mcp(&mut self, request: &str, _ask: &Value, tag: &str) -> Vec<ChatEffect> {
        let bytes = serde_json::to_vec(&json!({
            "type": "mcp",
            "request": request,
            "ok": false,
            "error": "This session does not support live MCP control."
        }))
        .unwrap_or_default();
        vec![ChatEffect::reply(tag, bytes)]
    }

    fn fork(&mut self, request: &str, _message_id: &str, _turn_id: &str, tag: &str) -> Vec<ChatEffect> {
        let bytes = serde_json::to_vec(&json!({
            "type": "forked",
            "request": request,
            "ok": false,
            "error": "This session does not support forking."
        }))
        .unwrap_or_default();
        vec![ChatEffect::reply(tag, bytes)]
    }

    fn rewind(&mut self, request: &str, _message_id: &str, _turn_id: &str, _dry_run: bool, tag: &str) -> Vec<ChatEffect> {
        let bytes = serde_json::to_vec(&json!({
            "type": "rewound",
            "request": request,
            "ok": false,
            "error": "This session does not support rewinding."
        }))
        .unwrap_or_default();
        vec![ChatEffect::reply(tag, bytes)]
    }
}
