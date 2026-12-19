//! The chat host's WebSocket protocol (ChatStream revision 11): text frames from the host, binary JSONL
//! scrollback, and what a viewer sends back.
//!
//! Frames are read as leniently as `chat.js` reads them: a missing or mistyped field takes its default, and a
//! frame type this build does not know is [`HostFrame::Unknown`].

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value, json};

use crate::js::{base36, is_obj, is_true, js_string, js_text, num_of, str_of, string_of, truthy};
use crate::model::{Request, RequestKind};
use crate::slash::{SessionEntry, SlashCommand};

/// The newest host revision this crate was written against (`ChatStream.Revision`).
pub const HOST_REVISION: u32 = 11;
/// From this revision a host tells a viewer that attaches what is being said, whole.
pub const HOST_REPLAYS: u32 = 7;
/// Request ids of setting changes start with this, so a refusal can be told from other errors.
pub const SET_PREFIX: &str = "sd-set-";

#[derive(Debug, thiserror::Error)]
pub enum WireError {
    #[error("frame is not JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error("frame has no type")]
    Untyped,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Snapshot {
    pub start: u64,
    pub end: u64,
    pub title: String,
    pub cols: u32,
    pub rows: u32,
    pub kind: String,
    /// The host's chat revision; 0 for a host from before revisions.
    pub chat: u32,
    pub session: String,
    pub earlier: bool,
    pub epoch: u64,
    /// Whether the scrollback begins mid-line. Absent from older hosts, where `start > 0` means it might.
    pub cut: Option<bool>,
}

impl Snapshot {
    pub fn starts_mid_line(&self) -> bool {
        self.cut.unwrap_or(self.start > 0)
    }
}

/// Whether a snapshot means "drop what is shown".
pub fn starts_over(seq: u64, epoch: u64, snapshot: &Snapshot) -> bool {
    snapshot.start != seq || snapshot.epoch != epoch
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct ModelEntry {
    pub value: String,
    pub resolved: String,
    pub name: String,
    pub description: String,
    pub efforts: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModeEntry {
    pub value: String,
    pub label: String,
    /// The one-word label a narrow screen has room for.
    pub short: String,
}

/// Claude's permission modes, which every agent that does not name its own is taken to have.
pub fn claude_modes() -> Vec<ModeEntry> {
    [
        ("default", "Ask permissions", "Ask"),
        ("acceptEdits", "Accept edits", "Edits"),
        ("plan", "Plan mode", "Plan"),
        ("bypassPermissions", "Bypass permissions", "Bypass"),
    ]
    .iter()
    .map(|(v, l, s)| ModeEntry { value: (*v).into(), label: (*l).into(), short: (*s).into() })
    .collect()
}

pub const EFFORTS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];

/// What the agent offers and what the host can do for it.
#[derive(Debug, Clone, PartialEq)]
pub struct Catalog {
    pub models: Vec<ModelEntry>,
    pub commands: Vec<SlashCommand>,
    pub modes: Vec<ModeEntry>,
    pub agent: String,
    pub reload: bool,
    pub audio: bool,
    pub mcp: bool,
    pub fork: bool,
    pub rewind: bool,
    pub bg_tasks: bool,
    pub cd: bool,
    pub btw: bool,
}

impl Default for Catalog {
    fn default() -> Self {
        Self {
            models: Vec::new(),
            commands: Vec::new(),
            modes: claude_modes(),
            agent: "Claude".into(),
            reload: false,
            audio: false,
            mcp: false,
            fork: false,
            rewind: false,
            bg_tasks: false,
            cd: false,
            btw: false,
        }
    }
}

impl Catalog {
    pub fn from_frame(frame: &Value) -> Self {
        let list = |key: &str| frame.get(key).and_then(Value::as_array).cloned().unwrap_or_default();
        let models = list("models")
            .iter()
            .filter(|m| m.is_object())
            .map(|m| ModelEntry {
                value: string_of(m, "value"),
                resolved: string_of(m, "resolved"),
                name: string_of(m, "name"),
                description: string_of(m, "description"),
                efforts: m.get("efforts").and_then(Value::as_array).map(|e| e.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default(),
            })
            .collect();
        let commands = list("commands")
            .iter()
            .filter(|c| str_of(c, "name").is_some())
            .map(|c| SlashCommand { name: string_of(c, "name"), description: string_of(c, "description"), hint: string_of(c, "hint"), bare: is_true(c, "bare") })
            .collect();
        let raw_modes = frame.get("modes").and_then(Value::as_array);
        let modes = match raw_modes {
            Some(ms) if ms.iter().all(|m| m.as_array().is_some_and(|p| p.len() >= 2)) => ms
                .iter()
                .filter_map(Value::as_array)
                .map(|p| {
                    let label = js_string(&p[1]);
                    ModeEntry { value: js_string(&p[0]), short: p.get(2).map(js_string).unwrap_or_else(|| label.clone()), label }
                })
                .collect(),
            _ => claude_modes(),
        };
        Self {
            models,
            commands,
            modes,
            agent: str_of(frame, "agent").filter(|a| !a.is_empty()).unwrap_or("Claude").to_string(),
            reload: is_true(frame, "reload"),
            audio: is_true(frame, "audio"),
            mcp: is_true(frame, "mcp"),
            fork: is_true(frame, "fork"),
            rewind: is_true(frame, "rewind"),
            bg_tasks: is_true(frame, "bgTasks"),
            cd: is_true(frame, "cd"),
            btw: is_true(frame, "btw"),
        }
    }

    /// Which entry of the model list is the one in force: the one picked here, else a named alias over "default".
    pub fn model_in_force(&self, model: &str, picked: &str) -> Option<&ModelEntry> {
        model_in_force(&self.models, model, picked)
    }
}

pub fn model_in_force<'a>(models: &'a [ModelEntry], model: &str, picked: &str) -> Option<&'a ModelEntry> {
    let same: Vec<&ModelEntry> = models.iter().filter(|m| m.value == model || m.resolved == model).collect();
    same.iter()
        .find(|m| m.value == picked)
        .or_else(|| same.iter().find(|m| m.value == model))
        .or_else(|| same.iter().find(|m| m.value != "default"))
        .or_else(|| same.first())
        .copied()
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Settings {
    pub mode: String,
    pub model: String,
    pub effort: String,
    /// The mode the session was in before plan mode: what approving a plan goes back to by default.
    pub resume: String,
}

impl Settings {
    pub fn from_frame(frame: &Value) -> Self {
        Self {
            mode: js_text(frame.get("mode")),
            model: js_text(frame.get("model")),
            effort: js_text(frame.get("effort")),
            resume: js_text(frame.get("resume")),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Goal {
    pub objective: String,
    pub status: String,
    pub token_budget: Option<f64>,
    pub tokens_used: f64,
    pub time_used_seconds: f64,
    pub created_at: f64,
    pub updated_at: f64,
}

impl Goal {
    pub fn from_frame(frame: &Value) -> Option<Self> {
        let g = frame.get("goal").filter(|g| g.is_object())?;
        if !truthy(g.get("objective")) && !truthy(g.get("status")) {
            return None;
        }
        let at_least = |key: &str, min: f64| num_of(g, key).filter(|n| *n >= min).unwrap_or(0.0);
        Some(Self {
            objective: js_text(g.get("objective")),
            status: js_text(g.get("status")),
            token_budget: num_of(g, "tokenBudget").filter(|n| *n > 0.0),
            tokens_used: at_least("tokensUsed", 0.0),
            time_used_seconds: at_least("timeUsedSeconds", 0.0),
            created_at: num_of(g, "createdAt").unwrap_or(0.0),
            updated_at: num_of(g, "updatedAt").unwrap_or(0.0),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Usage {
    pub context_tokens: f64,
    pub context_window: f64,
    pub total_tokens: f64,
    pub input_tokens: f64,
    pub cached_input_tokens: f64,
    pub output_tokens: f64,
    pub reasoning_output_tokens: f64,
}

impl Usage {
    pub fn from_frame(frame: &Value) -> Option<Self> {
        if !frame.is_object() {
            return None;
        }
        let pos = |key: &str| num_of(frame, key).filter(|n| *n > 0.0).unwrap_or(0.0);
        let any = |key: &str| num_of(frame, key).unwrap_or(0.0);
        let u = Self {
            context_tokens: pos("contextTokens"),
            context_window: pos("contextWindow"),
            total_tokens: pos("totalTokens"),
            input_tokens: any("inputTokens"),
            cached_input_tokens: any("cachedInputTokens"),
            output_tokens: any("outputTokens"),
            reasoning_output_tokens: any("reasoningOutputTokens"),
        };
        (u.context_tokens > 0.0 || u.context_window > 0.0 || u.total_tokens > 0.0).then_some(u)
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct RateWindow {
    pub used_percent: Option<f64>,
    pub window_duration_mins: f64,
    /// Seconds since the epoch; 0 when unknown.
    pub resets_at: f64,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct RateLimits {
    pub limit_id: String,
    pub limit_name: String,
    pub primary: Option<RateWindow>,
    pub secondary: Option<RateWindow>,
    pub credits: Option<Value>,
}

impl RateLimits {
    pub fn from_frame(frame: &Value) -> Option<Self> {
        if !frame.is_object() || !(truthy(frame.get("primary")) || truthy(frame.get("secondary")) || truthy(frame.get("credits"))) {
            return None;
        }
        let window = |key: &str| {
            frame.get(key).filter(|w| w.is_object()).map(|w| RateWindow {
                used_percent: num_of(w, "usedPercent"),
                window_duration_mins: num_of(w, "windowDurationMins").unwrap_or(0.0),
                resets_at: num_of(w, "resetsAt").unwrap_or(0.0),
            })
        };
        Some(Self {
            limit_id: js_text(frame.get("limitId")),
            limit_name: js_text(frame.get("limitName")),
            primary: window("primary"),
            secondary: window("secondary"),
            credits: frame.get("credits").filter(|c| c.is_object()).cloned(),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BgTask {
    pub id: String,
    pub kind: String,
    pub subagent: String,
    pub description: String,
    pub can_output: bool,
}

pub fn bg_tasks_from_frame(frame: &Value) -> Vec<BgTask> {
    frame
        .get("tasks")
        .and_then(Value::as_array)
        .map(|list| {
            list.iter()
                .filter(|t| str_of(t, "id").is_some_and(|id| !id.is_empty()))
                .map(|t| BgTask {
                    id: string_of(t, "id"),
                    kind: js_text(t.get("type")),
                    subagent: js_text(t.get("subagent")),
                    description: js_text(t.get("description")),
                    can_output: is_true(t, "canOutput"),
                })
                .collect()
        })
        .unwrap_or_default()
}

fn strings(v: Option<&Value>) -> Vec<String> {
    v.and_then(Value::as_array).map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default()
}

/// A text frame from the host.
#[derive(Debug, Clone, PartialEq)]
pub enum HostFrame {
    Snapshot(Snapshot),
    /// A line only viewers attached at the time get (token deltas, turn bookkeeping).
    Live(Value),
    Catalog(Catalog),
    Settings(Settings),
    History { request: String, lines: Vec<Value>, next: Option<i64> },
    Sessions { request: String, current: String, sessions: Vec<SessionEntry> },
    Resumed { request: String, ok: bool, error: String },
    Renamed { request: String, ok: bool, name: String, error: String },
    Commands { request: String, ok: bool, count: u64, added: Vec<String>, removed: Vec<String>, changed: Vec<String>, error: String },
    /// The MCP answer is passed through whole: its shape is the MCP manager's business.
    Mcp { request: String, ok: bool, error: String, payload: Value },
    Forked { request: String, ok: bool, session: String, error: String },
    Rewound { request: String, ok: bool, dry_run: bool, can_rewind: bool, files_changed: Vec<String>, insertions: u64, deletions: u64, error: String },
    BgTasks(Vec<BgTask>),
    TaskResult { request: String, ok: bool, action: String, task_id: String, output: String, error: String },
    CwdChanged { request: String, ok: bool, cwd: String, error: String },
    BtwAnswer { request: String, ok: bool, question: String, response: String, error: String },
    Goal(Option<Goal>),
    Usage(Option<Usage>),
    RateLimits(Option<RateLimits>),
    TurnDiff(String),
    Queue(u32),
    Title(String),
    Exit(Option<i64>),
    Size { cols: u32, rows: u32 },
    Unknown(Value),
}

fn uint(v: &Value, key: &str) -> u64 {
    num_of(v, key).filter(|n| *n > 0.0).map_or(0, |n| n as u64)
}

impl HostFrame {
    pub fn decode(text: &str) -> Result<Self, WireError> {
        Self::from_value(serde_json::from_str(text)?)
    }

    pub fn from_value(v: Value) -> Result<Self, WireError> {
        let ty = str_of(&v, "type").ok_or(WireError::Untyped)?.to_string();
        let s = |key: &str| string_of(&v, key);
        let ok = is_true(&v, "ok");
        let err = js_text(v.get("error"));
        Ok(match ty.as_str() {
            "snapshot" => HostFrame::Snapshot(Snapshot {
                start: uint(&v, "start"),
                end: uint(&v, "end"),
                title: s("title"),
                cols: uint(&v, "cols") as u32,
                rows: uint(&v, "rows") as u32,
                kind: s("kind"),
                chat: uint(&v, "chat") as u32,
                session: s("session"),
                earlier: truthy(v.get("earlier")),
                epoch: uint(&v, "epoch"),
                cut: v.get("cut").and_then(Value::as_bool),
            }),
            "live" => HostFrame::Live(v.get("line").cloned().unwrap_or(Value::Null)),
            "catalog" => HostFrame::Catalog(Catalog::from_frame(&v)),
            "settings" => HostFrame::Settings(Settings::from_frame(&v)),
            "history" => HostFrame::History {
                request: s("request"),
                lines: v.get("lines").and_then(Value::as_array).cloned().unwrap_or_default(),
                next: num_of(&v, "next").map(|n| n as i64),
            },
            "sessions" => HostFrame::Sessions {
                request: s("request"),
                current: s("current"),
                sessions: v
                    .get("sessions")
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter(|e| e.is_object())
                            .map(|e| SessionEntry { id: string_of(e, "id"), title: string_of(e, "title"), at: num_of(e, "at").unwrap_or(0.0) as i64, live: is_true(e, "live") })
                            .collect()
                    })
                    .unwrap_or_default(),
            },
            "resumed" => HostFrame::Resumed { request: s("request"), ok, error: err },
            "renamed" => HostFrame::Renamed { request: s("request"), ok, name: s("name"), error: err },
            "commands" => HostFrame::Commands {
                request: s("request"),
                ok,
                count: uint(&v, "count"),
                added: strings(v.get("added")),
                removed: strings(v.get("removed")),
                changed: strings(v.get("changed")),
                error: err,
            },
            "mcp" => HostFrame::Mcp { request: s("request"), ok, error: err, payload: v.clone() },
            "forked" => HostFrame::Forked { request: s("request"), ok, session: s("session"), error: err },
            "rewound" => HostFrame::Rewound {
                request: s("request"),
                ok,
                dry_run: truthy(v.get("dryRun")),
                can_rewind: truthy(v.get("canRewind")),
                files_changed: v.get("filesChanged").and_then(Value::as_array).map(|a| a.iter().map(js_string).collect()).unwrap_or_default(),
                insertions: uint(&v, "insertions"),
                deletions: uint(&v, "deletions"),
                error: err,
            },
            "bg_tasks" => HostFrame::BgTasks(bg_tasks_from_frame(&v)),
            "task_result" => HostFrame::TaskResult {
                request: s("request"),
                ok,
                action: js_text(v.get("action")),
                task_id: js_text(v.get("taskId")),
                output: js_text(v.get("output")),
                error: err,
            },
            "cwd_changed" => HostFrame::CwdChanged { request: s("request"), ok, cwd: js_text(v.get("cwd")), error: err },
            "btw_answer" => HostFrame::BtwAnswer {
                request: s("request"),
                ok,
                question: js_text(v.get("question")),
                response: js_text(v.get("response")),
                error: err,
            },
            "goal" => HostFrame::Goal(Goal::from_frame(&v)),
            "usage" => HostFrame::Usage(Usage::from_frame(&v)),
            "rate_limits" => HostFrame::RateLimits(RateLimits::from_frame(&v)),
            "turn_diff" => HostFrame::TurnDiff(s("diff")),
            "queue" => HostFrame::Queue(num_of(&v, "count").filter(|n| *n > 0.0).map_or(0, |n| n.floor() as u32)),
            "title" => HostFrame::Title(s("title")),
            "exit" => HostFrame::Exit(num_of(&v, "code").map(|n| n as i64)),
            "size" => HostFrame::Size { cols: uint(&v, "cols") as u32, rows: uint(&v, "rows") as u32 },
            _ => HostFrame::Unknown(v),
        })
    }
}

/// Splits the host's binary scrollback into JSON lines. Bytes are held until their line ends, so a character cut
/// across two frames comes out whole. A scrollback that starts mid-line drops that fragment.
#[derive(Debug, Clone, Default)]
pub struct LineBuffer {
    rest: Vec<u8>,
    skip: bool,
}

impl LineBuffer {
    pub fn new(skip_first: bool) -> Self {
        Self { rest: Vec::new(), skip: skip_first }
    }

    pub fn push(&mut self, bytes: &[u8]) -> Vec<Value> {
        self.rest.extend_from_slice(bytes);
        let mut out = Vec::new();
        let mut from = 0;
        while let Some(off) = self.rest[from..].iter().position(|&b| b == b'\n') {
            let line = &self.rest[from..from + off];
            from += off + 1;
            if std::mem::take(&mut self.skip) {
                continue;
            }
            let text = String::from_utf8_lossy(line);
            if text.trim().is_empty() {
                continue;
            }
            if let Ok(v) = serde_json::from_str::<Value>(&text) {
                out.push(v);
            }
        }
        self.rest.drain(..from);
        out
    }

    /// Bytes held for a line that has not ended yet.
    pub fn pending(&self) -> usize {
        self.rest.len()
    }
}

static NONCE: AtomicU64 = AtomicU64::new(0);

fn nonce() -> String {
    let ms = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64);
    format!("{}{}", base36(ms), base36(NONCE.fetch_add(1, Ordering::Relaxed) + 1))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttachmentKind {
    Image,
    Document,
    Audio,
}

/// Something attached to a message, base64-encoded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attachment {
    pub kind: Option<AttachmentKind>,
    pub media_type: String,
    pub data: String,
    pub name: String,
}

impl Attachment {
    /// What the CLI is sent it as: a PDF as a document, audio as audio, anything else as an image.
    pub fn sent_as(&self) -> AttachmentKind {
        if self.kind == Some(AttachmentKind::Document) || self.media_type == "application/pdf" {
            AttachmentKind::Document
        } else if self.kind == Some(AttachmentKind::Audio) || self.media_type.starts_with("audio/") {
            AttachmentKind::Audio
        } else {
            AttachmentKind::Image
        }
    }
}

/// Stream-json lines a viewer sends the CLI (each goes to the host inside an [`ClientMessage::Input`]).
pub struct Wire;

impl Wire {
    /// The text, or text and image/document/audio blocks when something was attached.
    pub fn content(text: &str, attachments: &[Attachment]) -> Value {
        if attachments.is_empty() {
            return Value::String(text.into());
        }
        let mut blocks = Vec::new();
        if !text.is_empty() {
            blocks.push(json!({ "type": "text", "text": text }));
        }
        for a in attachments {
            let block = match a.sent_as() {
                AttachmentKind::Document => {
                    let media = if a.media_type.is_empty() { "application/pdf" } else { &a.media_type };
                    titled(json!({ "type": "document", "source": { "type": "base64", "media_type": media, "data": a.data } }), &a.name)
                }
                AttachmentKind::Audio => {
                    let media = if a.media_type.is_empty() { "audio/mpeg" } else { &a.media_type };
                    titled(json!({ "type": "audio", "source": { "type": "base64", "media_type": media, "data": a.data } }), &a.name)
                }
                AttachmentKind::Image => json!({ "type": "image", "source": { "type": "base64", "media_type": a.media_type, "data": a.data } }),
            };
            blocks.push(block);
        }
        Value::Array(blocks)
    }

    pub fn user(content: Value) -> String {
        json!({ "type": "user", "message": { "role": "user", "content": content }, "parent_tool_use_id": null, "session_id": "" }).to_string()
    }

    /// A change to the running session, under an id the host can tell as one.
    pub fn set(subtype: &str, fields: Map<String, Value>) -> String {
        let mut request = Map::new();
        request.insert("subtype".into(), subtype.into());
        request.extend(fields);
        json!({ "type": "control_request", "request_id": format!("{SET_PREFIX}{}", nonce()), "request": request }).to_string()
    }

    pub fn set_model(model: &str) -> String {
        Self::set("set_model", fields([("model", model.into())]))
    }

    pub fn set_permission_mode(mode: &str) -> String {
        Self::set("set_permission_mode", fields([("mode", mode.into())]))
    }

    pub fn set_effort(level: &str) -> String {
        Self::set("apply_flag_settings", fields([("settings", json!({ "effortLevel": level }))]))
    }

    pub fn approve_guardian(review_id: &str) -> String {
        Self::set("approve_guardian", fields([("reviewId", review_id.into())]))
    }

    /// A goal's status (`active`, `paused`, …); an objective only when it changes.
    pub fn set_goal(status: &str, objective: Option<&str>) -> String {
        let mut f = fields([("status", status.into())]);
        if let Some(o) = objective {
            f.insert("objective".into(), o.into());
        }
        Self::set("set_goal", f)
    }

    pub fn clear_goal() -> String {
        Self::set("clear_goal", Map::new())
    }

    pub fn interrupt() -> String {
        json!({ "type": "control_request", "request_id": format!("interrupt-{}", nonce()), "request": { "subtype": "interrupt" } }).to_string()
    }

    /// The answer to a permission request or an elicitation. `permissions` go with an allow (a mode to go on in, or
    /// a rule); `elicit` carries exact per-field picks for an elicitation form.
    pub fn allow(request: &Request, answers: Option<&Value>, permissions: &[Value], elicit: Option<&Value>) -> String {
        let response = if request.kind == RequestKind::Elicitation {
            json!({ "action": "accept", "content": elicit.or(answers).cloned().unwrap_or_else(|| json!({})) })
        } else {
            let updated = match answers {
                Some(a) => {
                    let mut input = request.input.as_object().cloned().unwrap_or_default();
                    input.insert("answers".into(), a.clone());
                    if let Some(e) = elicit {
                        input.insert("elicit".into(), e.clone());
                    }
                    Value::Object(input)
                }
                None => request.input.clone(),
            };
            let mut r = json!({ "behavior": "allow", "updatedInput": updated });
            if !permissions.is_empty() {
                r["updatedPermissions"] = Value::Array(permissions.to_vec());
            }
            r
        };
        json!({ "type": "control_response", "response": { "subtype": "success", "request_id": request.id, "response": response } }).to_string()
    }

    pub fn deny(request: &Request, message: Option<&str>) -> String {
        let response = if request.kind == RequestKind::Elicitation {
            json!({ "action": "decline" })
        } else {
            json!({ "behavior": "deny", "message": message.filter(|m| !m.is_empty()).unwrap_or("The user declined this.") })
        };
        json!({ "type": "control_response", "response": { "subtype": "success", "request_id": request.id, "response": response } }).to_string()
    }
}

fn titled(mut block: Value, name: &str) -> Value {
    if !name.is_empty() {
        block["title"] = name.into();
    }
    block
}

fn fields<const N: usize>(pairs: [(&str, Value); N]) -> Map<String, Value> {
    pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect()
}

/// Where to ask the host for the conversation before what is shown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryAsk {
    pub before: Option<i64>,
    pub uuid: Option<String>,
}

/// A side question and its answer, as `/btw` sends earlier ones along.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BtwTurn {
    pub question: String,
    pub response: String,
}

/// A text frame a viewer sends the host.
#[derive(Debug, Clone, PartialEq)]
pub enum ClientMessage {
    /// One stream-json line for the CLI (a [`Wire`] line); the newline is added here.
    Input { line: String },
    History { request: String, ask: HistoryAsk },
    Sessions { request: String },
    Resume { request: String, session: String },
    Rename { request: String, name: String },
    Commands { request: String },
    /// `payload` is merged into the frame (`action`, `name`, …).
    Mcp { request: String, payload: Map<String, Value> },
    Fork { request: String, message_id: String, turn_id: String },
    Rewind { request: String, message_id: String, turn_id: String, dry_run: bool },
    TaskAction { request: String, action: String, task_id: String },
    SetCwd { request: String, path: String },
    Btw { request: String, question: String, history: Vec<BtwTurn> },
    Resize { cols: u32, rows: u32 },
    Kill,
}

impl ClientMessage {
    pub fn input(line: impl Into<String>) -> Self {
        ClientMessage::Input { line: line.into() }
    }

    pub fn to_value(&self) -> Value {
        match self {
            ClientMessage::Input { line } => json!({ "type": "input", "data": format!("{line}\n") }),
            ClientMessage::History { request, ask } => {
                let mut v = json!({ "type": "history", "request": request });
                if let Some(b) = ask.before {
                    v["before"] = b.into();
                }
                if let Some(u) = &ask.uuid {
                    v["uuid"] = u.as_str().into();
                }
                v
            }
            ClientMessage::Sessions { request } => json!({ "type": "sessions", "request": request }),
            ClientMessage::Resume { request, session } => json!({ "type": "resume", "request": request, "session": session }),
            ClientMessage::Rename { request, name } => json!({ "type": "rename", "request": request, "name": name }),
            ClientMessage::Commands { request } => json!({ "type": "commands", "request": request }),
            ClientMessage::Mcp { request, payload } => {
                let mut m = Map::new();
                m.insert("type".into(), "mcp".into());
                m.insert("request".into(), request.as_str().into());
                for (k, v) in payload {
                    m.insert(k.clone(), v.clone());
                }
                Value::Object(m)
            }
            ClientMessage::Fork { request, message_id, turn_id } => json!({ "type": "fork", "request": request, "messageId": message_id, "turnId": turn_id }),
            ClientMessage::Rewind { request, message_id, turn_id, dry_run } => {
                json!({ "type": "rewind", "request": request, "messageId": message_id, "turnId": turn_id, "dryRun": dry_run })
            }
            ClientMessage::TaskAction { request, action, task_id } => json!({ "type": "task_action", "request": request, "action": action, "taskId": task_id }),
            ClientMessage::SetCwd { request, path } => json!({ "type": "set_cwd", "request": request, "path": path }),
            ClientMessage::Btw { request, question, history } => json!({
                "type": "btw", "request": request, "question": question,
                "history": history.iter().map(|t| json!({ "question": t.question, "response": t.response })).collect::<Vec<_>>(),
            }),
            ClientMessage::Resize { cols, rows } => json!({ "type": "resize", "cols": cols, "rows": rows }),
            ClientMessage::Kill => json!({ "type": "kill" }),
        }
    }

    pub fn encode(&self) -> String {
        self.to_value().to_string()
    }
}

pub(crate) fn object_or_empty(v: Option<&Value>) -> Value {
    if is_obj(v) { v.cloned().unwrap_or_default() } else { json!({}) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(line: &str) -> Value {
        serde_json::from_str(line).unwrap()
    }

    #[test]
    fn lines_split_anywhere_even_inside_a_character_come_out_whole() {
        let text = format!("{}\n{}\nnot json\n{}", json!({ "type": "assistant", "text": "héllo → wörld" }), json!({ "n": 2 }), json!({ "n": 3 }));
        let bytes = text.as_bytes();
        let mut r = LineBuffer::new(false);
        let mut out = Vec::new();
        for chunk in bytes.chunks(7) {
            out.extend(r.push(chunk));
        }
        assert_eq!(out, vec![json!({ "type": "assistant", "text": "héllo → wörld" }), json!({ "n": 2 })]);
        assert!(r.pending() > 0);
        assert_eq!(r.push(b"\n"), vec![json!({ "n": 3 })]);
        assert_eq!(r.pending(), 0);
        let mut bytewise = LineBuffer::new(false);
        let mut one = Vec::new();
        for b in bytes {
            one.extend(bytewise.push(std::slice::from_ref(b)));
        }
        assert_eq!(one.len(), 2);
    }

    #[test]
    fn scrollback_that_starts_mid_line_drops_the_fragment() {
        let mut r = LineBuffer::new(true);
        assert_eq!(r.push(b"lf of a line\"}\n{\"n\":1}\n\n   \n"), vec![json!({ "n": 1 })]);
    }

    #[test]
    fn what_a_viewer_sends_is_what_the_cli_reads() {
        assert_eq!(
            parsed(&Wire::user("hello".into())),
            json!({ "type": "user", "message": { "role": "user", "content": "hello" }, "parent_tool_use_id": null, "session_id": "" })
        );
        let stop = parsed(&Wire::interrupt());
        assert_eq!(stop["type"], "control_request");
        assert_eq!(stop["request"]["subtype"], "interrupt");
        assert!(stop["request_id"].as_str().unwrap().starts_with("interrupt-"));
        let req = Request::permission("r1", json!({}));
        let deny = parsed(&Wire::deny(&req, None));
        assert_eq!(deny["response"]["request_id"], "r1");
        assert_eq!(deny["response"]["response"]["behavior"], "deny");
        assert_eq!(deny["response"]["response"]["message"], "The user declined this.");
        assert_eq!(parsed(&Wire::deny(&req, Some("keep planning")))["response"]["response"], json!({ "behavior": "deny", "message": "keep planning" }));
    }

    #[test]
    fn attachments_go_as_blocks_and_a_setting_change_is_named_for_the_host() {
        let image = Attachment { kind: None, media_type: "image/png".into(), data: "QUJD".into(), name: String::new() };
        assert_eq!(Wire::content("just words", &[]), json!("just words"));
        assert_eq!(
            Wire::content("look", std::slice::from_ref(&image)),
            json!([{ "type": "text", "text": "look" }, { "type": "image", "source": { "type": "base64", "media_type": "image/png", "data": "QUJD" } }])
        );
        assert_eq!(Wire::content("", std::slice::from_ref(&image)).as_array().unwrap().len(), 1);
        let pdf = Attachment { kind: Some(AttachmentKind::Document), media_type: "application/pdf".into(), data: "JVBERi0=".into(), name: "invoice.pdf".into() };
        assert_eq!(
            Wire::content("review this", &[pdf]),
            json!([{ "type": "text", "text": "review this" }, { "type": "document", "title": "invoice.pdf", "source": { "type": "base64", "media_type": "application/pdf", "data": "JVBERi0=" } }])
        );
        let audio = Attachment { kind: Some(AttachmentKind::Audio), media_type: "audio/wav".into(), data: "UklGRg==".into(), name: "note.wav".into() };
        assert_eq!(
            Wire::content("listen to this", &[audio]),
            json!([{ "type": "text", "text": "listen to this" }, { "type": "audio", "title": "note.wav", "source": { "type": "base64", "media_type": "audio/wav", "data": "UklGRg==" } }])
        );
        let by_type = Attachment { kind: None, media_type: "audio/mpeg".into(), data: "x".into(), name: String::new() };
        assert_eq!(by_type.sent_as(), AttachmentKind::Audio);

        let set = parsed(&Wire::set_model("sonnet"));
        assert!(set["request_id"].as_str().unwrap().starts_with(SET_PREFIX));
        assert_eq!(set["request"], json!({ "subtype": "set_model", "model": "sonnet" }));
        assert_eq!(parsed(&Wire::set_effort("low"))["request"], json!({ "subtype": "apply_flag_settings", "settings": { "effortLevel": "low" } }));
        assert_ne!(parsed(&Wire::set_permission_mode("plan"))["request_id"], set["request_id"]);
        assert_eq!(parsed(&Wire::approve_guardian("rev-1"))["request"], json!({ "subtype": "approve_guardian", "reviewId": "rev-1" }));
        assert_eq!(parsed(&Wire::set_goal("paused", None))["request"], json!({ "subtype": "set_goal", "status": "paused" }));
        assert_eq!(parsed(&Wire::clear_goal())["request"], json!({ "subtype": "clear_goal" }));
    }

    #[test]
    fn every_host_frame_decodes_leniently() {
        let snap = HostFrame::decode(r#"{"type":"snapshot","start":10,"end":20,"title":"T","kind":"chat","chat":11,"session":"s","earlier":true,"epoch":2}"#).unwrap();
        let HostFrame::Snapshot(s) = snap else { panic!() };
        assert_eq!((s.start, s.chat, s.epoch, s.earlier, s.cut, s.starts_mid_line()), (10, 11, 2, true, None, true));
        assert!(starts_over(500, 0, &Snapshot { start: 900, ..Default::default() }));
        assert!(!starts_over(500, 0, &Snapshot { start: 500, ..Default::default() }));
        assert!(starts_over(500, 0, &Snapshot { start: 500, epoch: 1, ..Default::default() }));
        assert!(!starts_over(500, 1, &Snapshot { start: 500, epoch: 1, ..Default::default() }));
        assert!(starts_over(0, 0, &Snapshot { start: 0, epoch: 3, ..Default::default() }));

        type FrameCheck = fn(&HostFrame) -> bool;
        let cases: Vec<(&str, FrameCheck)> = vec![
            (r#"{"type":"live","line":{"type":"system"}}"#, |f| matches!(f, HostFrame::Live(_))),
            (r#"{"type":"history","request":"h1","next":null,"lines":[{"a":1}]}"#, |f| matches!(f, HostFrame::History { next: None, lines, .. } if lines.len() == 1)),
            (r#"{"type":"sessions","request":"s","current":"c","sessions":[{"id":"a","title":"t","at":5,"live":true}]}"#, |f| matches!(f, HostFrame::Sessions { sessions, .. } if sessions[0].live)),
            (r#"{"type":"resumed","request":"r","ok":false,"error":"no"}"#, |f| matches!(f, HostFrame::Resumed { ok: false, error, .. } if error == "no")),
            (r#"{"type":"renamed","request":"n","ok":true,"name":"x"}"#, |f| matches!(f, HostFrame::Renamed { ok: true, name, .. } if name == "x")),
            (r#"{"type":"commands","request":"c","ok":true,"count":3,"added":["a"],"removed":null}"#, |f| matches!(f, HostFrame::Commands { count: 3, added, removed, .. } if added.len() == 1 && removed.is_empty())),
            (r#"{"type":"mcp","request":"m","ok":true,"servers":[]}"#, |f| matches!(f, HostFrame::Mcp { ok: true, payload, .. } if payload["servers"].is_array())),
            (r#"{"type":"forked","request":"f","ok":true,"session":"abc"}"#, |f| matches!(f, HostFrame::Forked { session, .. } if session == "abc")),
            (r#"{"type":"rewound","request":"rw","ok":true,"dryRun":true,"filesChanged":["a","b"],"insertions":3}"#, |f| matches!(f, HostFrame::Rewound { dry_run: true, files_changed, insertions: 3, .. } if files_changed.len() == 2)),
            (r#"{"type":"bg_tasks","tasks":[{"id":"t1","type":"local_bash","canOutput":true},{"id":""}]}"#, |f| matches!(f, HostFrame::BgTasks(t) if t.len() == 1 && t[0].can_output)),
            (r#"{"type":"task_result","request":"ta","ok":true,"action":"stop","taskId":"t1"}"#, |f| matches!(f, HostFrame::TaskResult { action, .. } if action == "stop")),
            (r#"{"type":"cwd_changed","request":"cd","ok":true,"cwd":"C:\\x"}"#, |f| matches!(f, HostFrame::CwdChanged { cwd, .. } if cwd == "C:\\x")),
            (r#"{"type":"btw_answer","request":"b","ok":true,"question":"q","response":"r"}"#, |f| matches!(f, HostFrame::BtwAnswer { response, .. } if response == "r")),
            (r#"{"type":"goal","goal":null}"#, |f| matches!(f, HostFrame::Goal(None))),
            (r#"{"type":"usage","contextTokens":0,"contextWindow":0}"#, |f| matches!(f, HostFrame::Usage(None))),
            (r#"{"type":"rate_limits","primary":{"usedPercent":5}}"#, |f| matches!(f, HostFrame::RateLimits(Some(r)) if r.primary.as_ref().unwrap().used_percent == Some(5.0))),
            (r#"{"type":"turn_diff","diff":"+x"}"#, |f| matches!(f, HostFrame::TurnDiff(d) if d == "+x")),
            (r#"{"type":"queue","count":2.7}"#, |f| matches!(f, HostFrame::Queue(2))),
            (r#"{"type":"queue","count":"lots"}"#, |f| matches!(f, HostFrame::Queue(0))),
            (r#"{"type":"title","title":"Named"}"#, |f| matches!(f, HostFrame::Title(t) if t == "Named")),
            (r#"{"type":"exit","code":3}"#, |f| matches!(f, HostFrame::Exit(Some(3)))),
            (r#"{"type":"size","cols":80,"rows":24}"#, |f| matches!(f, HostFrame::Size { cols: 80, rows: 24 })),
            (r#"{"type":"something_new","x":1}"#, |f| matches!(f, HostFrame::Unknown(_))),
            (r#"{"type":"settings","mode":"plan","model":"m","effort":"low"}"#, |f| matches!(f, HostFrame::Settings(s) if s.mode == "plan" && s.resume.is_empty())),
        ];
        for (text, check) in cases {
            let frame = HostFrame::decode(text).unwrap();
            assert!(check(&frame), "{text} decoded as {frame:?}");
        }
        assert!(matches!(HostFrame::decode("{}"), Err(WireError::Untyped)));
        assert!(matches!(HostFrame::decode("nope"), Err(WireError::Json(_))));
    }

    #[test]
    fn an_agent_other_than_claude_says_its_own_name_and_modes() {
        let c = Catalog::default();
        assert_eq!(c.agent, "Claude");
        assert_eq!(c.modes.iter().map(|m| m.value.as_str()).collect::<Vec<_>>(), ["default", "acceptEdits", "plan", "bypassPermissions"]);
        let codex = Catalog::from_frame(&json!({ "models": [{ "value": "gpt-x", "name": "GPT X", "efforts": ["low", "ultra"] }], "commands": [], "agent": "Codex", "modes": [["default", "Ask before acting", "Ask"], ["bypassPermissions", "Full access", "Full"]] }));
        assert_eq!(codex.agent, "Codex");
        assert_eq!(codex.modes.iter().map(|m| m.label.as_str()).collect::<Vec<_>>(), ["Ask before acting", "Full access"]);
        assert_eq!(codex.models[0].efforts, ["low", "ultra"]);
        let odd = Catalog::from_frame(&json!({ "models": [], "commands": [], "modes": ["nonsense"] }));
        assert_eq!((odd.agent.as_str(), odd.modes.len()), ("Claude", 4));
        let flags = Catalog::from_frame(&json!({ "reload": true, "audio": true, "mcp": true, "fork": true, "rewind": true, "bgTasks": true, "cd": true, "btw": "yes" }));
        assert!(flags.reload && flags.audio && flags.mcp && flags.fork && flags.rewind && flags.bg_tasks && flags.cd && !flags.btw);
    }

    #[test]
    fn the_model_in_force_is_found_among_aliases() {
        let m = |v: &str, r: &str| ModelEntry { value: v.into(), resolved: r.into(), ..Default::default() };
        let models = vec![m("default", "claude-opus-5-5"), m("opus", "claude-opus-5-5"), m("claude-fable-5-2", "claude-fable-5-2"), m("haiku", "claude-haiku-5-5")];
        let v = |model: &str, picked: &str| model_in_force(&models, model, picked).map(|e| e.value.clone());
        assert_eq!(v("claude-opus-5-5", "").as_deref(), Some("opus"));
        assert_eq!(v("claude-opus-5-5", "default").as_deref(), Some("default"));
        assert_eq!(v("claude-opus-5-5", "haiku").as_deref(), Some("opus"));
        assert_eq!(v("claude-fable-5-2", "").as_deref(), Some("claude-fable-5-2"));
        assert_eq!(v("claude-haiku-5-5", "").as_deref(), Some("haiku"));
        assert_eq!(v("something-else", ""), None);
        assert_eq!(model_in_force(&[m("default", "x")], "x", "").map(|e| e.value.as_str()), Some("default"));
    }

    #[test]
    fn client_messages_encode_as_the_host_reads_them() {
        let enc = |m: ClientMessage| parsed(&m.encode());
        assert_eq!(enc(ClientMessage::input("{\"a\":1}")), json!({ "type": "input", "data": "{\"a\":1}\n" }));
        assert_eq!(enc(ClientMessage::History { request: "h1".into(), ask: HistoryAsk { before: Some(4200), uuid: Some("u".into()) } }), json!({ "type": "history", "request": "h1", "before": 4200, "uuid": "u" }));
        assert_eq!(enc(ClientMessage::History { request: "h2".into(), ask: HistoryAsk { before: None, uuid: Some("u".into()) } }), json!({ "type": "history", "request": "h2", "uuid": "u" }));
        assert_eq!(enc(ClientMessage::Sessions { request: "s".into() }), json!({ "type": "sessions", "request": "s" }));
        assert_eq!(enc(ClientMessage::Resume { request: "r".into(), session: "id".into() }), json!({ "type": "resume", "request": "r", "session": "id" }));
        assert_eq!(enc(ClientMessage::Rename { request: "n".into(), name: "x".into() }), json!({ "type": "rename", "request": "n", "name": "x" }));
        assert_eq!(enc(ClientMessage::Commands { request: "c".into() }), json!({ "type": "commands", "request": "c" }));
        let payload = fields([("action", "toggle".into()), ("name", "suno".into())]);
        assert_eq!(enc(ClientMessage::Mcp { request: "m".into(), payload }), json!({ "type": "mcp", "request": "m", "action": "toggle", "name": "suno" }));
        assert_eq!(enc(ClientMessage::Fork { request: "f".into(), message_id: "u".into(), turn_id: "t".into() }), json!({ "type": "fork", "request": "f", "messageId": "u", "turnId": "t" }));
        assert_eq!(
            enc(ClientMessage::Rewind { request: "rw".into(), message_id: "u".into(), turn_id: "".into(), dry_run: true }),
            json!({ "type": "rewind", "request": "rw", "messageId": "u", "turnId": "", "dryRun": true })
        );
        assert_eq!(enc(ClientMessage::TaskAction { request: "ta".into(), action: "stop".into(), task_id: "t1".into() }), json!({ "type": "task_action", "request": "ta", "action": "stop", "taskId": "t1" }));
        assert_eq!(enc(ClientMessage::SetCwd { request: "cd".into(), path: "C:/x".into() }), json!({ "type": "set_cwd", "request": "cd", "path": "C:/x" }));
        assert_eq!(
            enc(ClientMessage::Btw { request: "b".into(), question: "q".into(), history: vec![BtwTurn { question: "a".into(), response: "b".into() }] }),
            json!({ "type": "btw", "request": "b", "question": "q", "history": [{ "question": "a", "response": "b" }] })
        );
        assert_eq!(enc(ClientMessage::Resize { cols: 80, rows: 24 }), json!({ "type": "resize", "cols": 80, "rows": 24 }));
        assert_eq!(enc(ClientMessage::Kill), json!({ "type": "kill" }));
    }
}
