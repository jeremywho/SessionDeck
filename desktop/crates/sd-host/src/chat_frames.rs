//! Shared chat frame builders, constants, and DTOs used by `chat_stream`, `codex_chat`, `acp_chat`, and `host_program`.

use serde::{Deserialize, Serialize};
use serde_json::json;
use uuid::Uuid;

pub const CHAT_KIND: &str = "chat";
pub const CHAT_REVISION: i32 = 11;
pub const SESSION_PLACEHOLDER: &str = "{SD_CHAT_SESSION}";
const TITLE_LENGTH: usize = 140;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionEntry {
    pub id: String,
    pub title: String,
    pub at: i64,
    pub live: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HistoryPage {
    pub lines: Vec<Vec<u8>>,
    pub next: i64,
}

impl HistoryPage {
    pub fn empty() -> Self {
        Self { lines: Vec::new(), next: -1 }
    }
}

pub fn is_session_id(id: &str) -> bool {
    id.len() == 36 && Uuid::try_parse(id).is_ok() && id.as_bytes()[8] == b'-'
}

pub fn one_line(text: &str) -> String {
    let mut out = String::with_capacity(text.len().min(TITLE_LENGTH));
    let mut utf16_len = 0usize;
    let mut space = false;
    for c in text.chars() {
        if c.is_whitespace() || c.is_control() {
            space = utf16_len > 0;
            continue;
        }
        if space {
            out.push(' ');
            utf16_len += 1;
            space = false;
        }
        out.push(c);
        utf16_len += c.len_utf16();
        if utf16_len >= TITLE_LENGTH {
            out.push('…');
            break;
        }
    }
    out
}

pub fn live_frame(line: &[u8]) -> Vec<u8> {
    let head = br#"{"type":"live","line":"#;
    let mut frame = Vec::with_capacity(head.len() + line.len() + 1);
    frame.extend_from_slice(head);
    frame.extend_from_slice(line);
    frame.push(b'}');
    frame
}

pub fn host_line(subtype: &str, text: &str) -> Vec<u8> {
    serde_json::to_vec(&json!({
        "type": "host",
        "subtype": subtype,
        "text": text,
    }))
    .unwrap_or_default()
}

pub fn history_frame(page: &HistoryPage, request: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(128 + page.lines.iter().map(|l| l.len() + 1).sum::<usize>());
    out.extend_from_slice(br#"{"type":"history","request":"#);
    out.extend_from_slice(&serde_json::to_vec(request).unwrap_or_else(|_| b"\"\"".to_vec()));
    out.extend_from_slice(br#","next":"#);
    if page.next >= 0 {
        out.extend_from_slice(page.next.to_string().as_bytes());
    } else {
        out.extend_from_slice(b"null");
    }
    out.extend_from_slice(br#","lines":["#);
    for (i, line) in page.lines.iter().enumerate() {
        if i > 0 {
            out.push(b',');
        }
        out.extend_from_slice(line);
    }
    out.extend_from_slice(b"]}");
    out
}

pub fn list_frame(request: &str, current: &str, entries: &[SessionEntry]) -> Vec<u8> {
    serde_json::to_vec(&json!({
        "type": "sessions",
        "request": request,
        "current": current,
        "sessions": entries,
    }))
    .unwrap_or_default()
}

pub fn refused_frame(request: &str, error: &str) -> Vec<u8> {
    serde_json::to_vec(&json!({
        "type": "resumed",
        "request": request,
        "ok": false,
        "error": error,
    }))
    .unwrap_or_default()
}

pub fn renamed_frame(request: &str, name: &str) -> Vec<u8> {
    serde_json::to_vec(&json!({
        "type": "renamed",
        "request": request,
        "ok": true,
        "name": name,
    }))
    .unwrap_or_default()
}

pub fn not_renamed_frame(request: &str, error: &str) -> Vec<u8> {
    serde_json::to_vec(&json!({
        "type": "renamed",
        "request": request,
        "ok": false,
        "error": error,
    }))
    .unwrap_or_default()
}

pub fn commands_frame(
    request: &str,
    count: usize,
    added: &[String],
    removed: &[String],
    changed: &[String],
) -> Vec<u8> {
    serde_json::to_vec(&json!({
        "type": "commands",
        "request": request,
        "ok": true,
        "count": count,
        "added": added,
        "removed": removed,
        "changed": changed,
    }))
    .unwrap_or_default()
}

pub fn no_commands_frame(request: &str, error: &str) -> Vec<u8> {
    serde_json::to_vec(&json!({
        "type": "commands",
        "request": request,
        "ok": false,
        "error": error,
    }))
    .unwrap_or_default()
}
