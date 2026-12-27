//! Codex chat translator: `codex app-server` spoken to in JSON-RPC on plain pipes, mirroring `Host/CodexChat.cs`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;

use chrono::{DateTime, Utc};
use serde_json::{Map, Value, json};

use crate::chat_agent::{ChatAgent, ChatEffect, ChatSeed};
use crate::chat_attachments::{extract_references, format_reference, save_pdf};
use crate::chat_frames::{
    HistoryPage, SessionEntry, commands_frame, history_frame, is_session_id, list_frame, no_commands_frame,
    not_renamed_frame, one_line, refused_frame, renamed_frame,
};
use crate::chat_lines::stamped;
use crate::spec::HostRecord;

pub const ASK: &str = "default";
pub const FULL: &str = "bypassPermissions";
pub const PLAN: &str = "plan";
pub const DEFAULT_SEED_BYTES: usize = 2 * 1024 * 1024;

const REQUEST_PREFIX: &str = "cx-";
const SEED_TURNS: i64 = 30;
const PAGE_TURNS: i64 = 30;
const GOAL_STATUSES: [&str; 6] = ["active", "paused", "blocked", "usageLimited", "budgetLimited", "complete"];
const MAX_UNIX_MS: i64 = 253_402_300_799_999;
const INTERRUPTED: &str = "[Request interrupted by user]";

static NULL: Value = Value::Null;

#[derive(Clone, Debug, Default)]
struct Pending {
    what: &'static str,
    request: String,
    tag: String,
    uuid: String,
    session: String,
    name: String,
    viewer_id: String,
    before: Option<BTreeMap<String, String>>,
}

impl Pending {
    fn new(what: &'static str) -> Self {
        Self { what, ..Self::default() }
    }

    fn asked(what: &'static str, request: &str, tag: &str) -> Self {
        Self { what, request: request.to_string(), tag: tag.to_string(), ..Self::default() }
    }

    fn session(mut self, session: impl Into<String>) -> Self {
        self.session = session.into();
        self
    }

    fn name(mut self, name: impl Into<String>) -> Self {
        self.name = name.into();
        self
    }

    fn viewer(mut self, viewer_id: impl Into<String>) -> Self {
        self.viewer_id = viewer_id.into();
        self
    }

    fn uuid(mut self, uuid: impl Into<String>) -> Self {
        self.uuid = uuid.into();
        self
    }

    fn before(mut self, before: BTreeMap<String, String>) -> Self {
        self.before = Some(before);
        self
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct GoalState {
    objective: String,
    status: String,
    token_budget: Option<i64>,
    tokens_used: i64,
    time_used_seconds: i64,
    created_at: i64,
    updated_at: i64,
}

#[derive(Clone, Debug)]
struct OpenRequest {
    id: Value,
    elicit: bool,
}

pub struct CodexChat {
    cwd: String,
    attachments_dir: Option<PathBuf>,
    budget: usize,
    pending: BTreeMap<i64, Pending>,
    open: Vec<(String, OpenRequest)>,
    tools_shown: HashSet<String>,
    page_before: HashMap<String, Option<String>>,
    waiting: Vec<Value>,
    models: Vec<Value>,
    skills: BTreeMap<String, String>,
    next: i64,
    thread: String,
    resume: String,
    turn: String,
    model: String,
    effort: String,
    mode: String,
    catalog: String,
    goal_frame: String,
    usage_frame: String,
    rate_limits_frame: String,
    diff_frame: String,
    queue_frame: String,
    goal: Option<GoalState>,
    turn_starting: bool,
    titled: bool,
    initial_title: String,
    skills_requested: bool,
}

impl CodexChat {
    pub fn new(
        cwd: impl Into<String>,
        session_id: impl Into<String>,
        restore_model: impl Into<String>,
        restore_effort: impl Into<String>,
        restore_mode: impl Into<String>,
        seed_bytes: usize,
    ) -> Self {
        let mode = restore_mode.into();
        let mode = if mode == ASK || mode == PLAN { mode } else { FULL.to_string() };
        Self {
            cwd: cwd.into(),
            attachments_dir: None,
            budget: seed_bytes,
            pending: BTreeMap::new(),
            open: Vec::new(),
            tools_shown: HashSet::new(),
            page_before: HashMap::new(),
            waiting: Vec::new(),
            models: Vec::new(),
            skills: BTreeMap::new(),
            next: 1,
            thread: String::new(),
            resume: session_id.into(),
            turn: String::new(),
            model: restore_model.into(),
            effort: restore_effort.into(),
            mode,
            catalog: String::new(),
            goal_frame: String::new(),
            usage_frame: String::new(),
            rate_limits_frame: String::new(),
            diff_frame: String::new(),
            queue_frame: String::new(),
            goal: None,
            turn_starting: false,
            titled: false,
            initial_title: String::new(),
            skills_requested: false,
        }
    }

    pub fn with_attachments_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.attachments_dir = Some(dir.into());
        self
    }

    pub fn with_initial_title(mut self, title: impl Into<String>) -> Self {
        if self.resume.is_empty() {
            self.initial_title = crate::chat_names::clean(&title.into());
        }
        self
    }

    pub fn thread(&self) -> &str {
        &self.thread
    }

    fn approval_policy(&self) -> &'static str {
        if self.mode == ASK || self.mode == PLAN { "untrusted" } else { "never" }
    }

    fn call(&mut self, method: &str, params: Value, pending: Pending) -> ChatEffect {
        let id = self.next;
        self.next += 1;
        self.pending.insert(id, pending);
        ChatEffect::to_cli(bytes(&json!({ "id": id, "method": method, "params": params })))
    }

    fn open_thread(&mut self) -> ChatEffect {
        let policy = self.approval_policy();
        if !self.resume.is_empty() {
            let params = clean([
                ("threadId", json!(self.resume)),
                ("excludeTurns", json!(true)),
                ("approvalPolicy", json!(policy)),
                ("sandbox", json!("danger-full-access")),
                ("model", blank(&self.model)),
            ]);
            let session = self.resume.clone();
            return self.call("thread/resume", params, Pending::new("thread").session(session));
        }
        let params = clean([
            ("cwd", json!(self.cwd)),
            ("approvalPolicy", json!(policy)),
            ("sandbox", json!("danger-full-access")),
            ("model", blank(&self.model)),
        ]);
        self.call("thread/start", params, Pending::new("thread"))
    }

    fn start_turn(&mut self, input: Value) -> ChatEffect {
        self.turn_starting = true;
        let collaboration_mode = if self.mode == PLAN {
            json!({
                "mode": "plan",
                "settings": clean([("model", blank(&self.model)), ("reasoning_effort", blank(&self.effort))]),
            })
        } else {
            Value::Null
        };
        let params = clean([
            ("threadId", json!(self.thread)),
            ("input", input),
            ("approvalPolicy", json!(self.approval_policy())),
            ("sandboxPolicy", json!({ "type": "dangerFullAccess" })),
            ("model", blank(&self.model)),
            ("effort", blank(&self.effort)),
            ("collaborationMode", collaboration_mode),
        ]);
        self.call("turn/start", params, Pending::new("turn"))
    }

    fn steer(&mut self, input: Value) -> ChatEffect {
        let params = json!({ "threadId": self.thread, "expectedTurnId": self.turn, "input": input });
        self.call("turn/steer", params, Pending::new("steer"))
    }

    fn turns(&mut self, cursor: Option<String>, pending: Pending) -> ChatEffect {
        let limit = if pending.what == "seed" { SEED_TURNS } else { PAGE_TURNS };
        let params = clean([
            ("threadId", json!(self.thread)),
            ("limit", json!(limit)),
            ("sortDirection", json!("desc")),
            ("itemsView", json!("full")),
            ("cursor", cursor.map_or(Value::Null, Value::String)),
        ]);
        self.call("thread/turns/list", params, pending)
    }

    fn changing(&self, also: &[&str]) -> bool {
        self.pending.values().any(|p| p.what == "switch" || p.what == "seed" || also.contains(&p.what))
    }

    fn set_open(&mut self, key: String, request: OpenRequest) {
        if let Some(slot) = self.open.iter_mut().find(|(k, _)| *k == key) {
            slot.1 = request;
        } else {
            self.open.push((key, request));
        }
    }

    fn take_open(&mut self, key: &str) -> Option<OpenRequest> {
        let pos = self.open.iter().position(|(k, _)| k == key)?;
        Some(self.open.remove(pos).1)
    }

    fn input(&self, content: &Value) -> Value {
        let mut parts = Vec::new();
        match content {
            Value::String(text) => {
                if !text.is_empty() {
                    parts.push(text_part(text));
                }
            }
            Value::Array(blocks) => {
                for block in blocks {
                    match text_of(block, "type") {
                        "text" if !text_of(block, "text").is_empty() => parts.push(text_part(text_of(block, "text"))),
                        "image" => {
                            let source = get(block, "source").unwrap_or(&NULL);
                            let data = text_of(source, "data");
                            if !data.is_empty() {
                                let url = format!("data:{};base64,{}", text_of(source, "media_type"), data);
                                parts.push(json!({ "type": "image", "url": url }));
                            }
                        }
                        "document" => {
                            let source = get(block, "source").unwrap_or(&NULL);
                            let data = text_of(source, "data");
                            if !data.is_empty()
                                && let Some(saved) =
                                    save_pdf(Some(text_of(block, "title")), data, self.attachments_dir.as_deref())
                            {
                                parts.push(text_part(&format_reference(&saved.name, &saved.path)));
                            }
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
        Value::Array(parts)
    }

    fn try_slash_command(&mut self, content: &Value, record: &mut HostRecord, now: DateTime<Utc>, effects: &mut Vec<ChatEffect>) -> bool {
        let Some(raw) = content.as_str() else {
            return false;
        };
        let raw = raw.trim();
        if !raw.starts_with('/') {
            return false;
        }
        let space = raw.find([' ', '\t', '\r', '\n']);
        let cmd = match space {
            Some(sp) => &raw[1..sp],
            None => &raw[1..],
        }
        .to_lowercase();
        let rest = space.map_or("", |sp| raw[sp + 1..].trim());
        let busy = self.thread.is_empty() || !self.turn.is_empty() || self.turn_starting;
        match cmd.as_str() {
            "compact" => {
                if busy {
                    effects.push(stderr("Stop the current turn before compacting."));
                    return true;
                }
                set_status(record, "busy", now);
                let params = json!({ "threadId": self.thread });
                effects.push(self.call("thread/compact/start", params, Pending::new("compact")));
                true
            }
            "review" => {
                if busy {
                    effects.push(stderr("Stop the current turn before starting a review."));
                    return true;
                }
                let target = parse_review_target(rest);
                self.turn_starting = true;
                set_status(record, "busy", now);
                let params = json!({ "threadId": self.thread, "target": target });
                effects.push(self.call("review/start", params, Pending::new("review")));
                true
            }
            _ => false,
        }
    }

    fn viewer_response(&mut self, line: &Value, record: &mut HostRecord, now: DateTime<Utc>, effects: &mut Vec<ChatEffect>) {
        let Some(response) = get(line, "response") else {
            return;
        };
        let Some(asked) = self.take_open(text_of(response, "request_id")) else {
            return;
        };
        let answer = get(response, "response").filter(|a| a.is_object());
        let (allow, always) = match answer {
            Some(a) => (
                text_of(a, "behavior") == "allow" || text_of(a, "action") == "accept",
                get(a, "updatedPermissions").and_then(Value::as_array).is_some_and(|kept| !kept.is_empty()),
            ),
            None => (false, false),
        };
        let cli_result = if asked.elicit {
            if allow {
                json!({ "action": "accept", "content": extract_elicit_content(answer) })
            } else {
                json!({ "action": "decline" })
            }
        } else {
            let decision = match (allow, always) {
                (true, true) => "acceptForSession",
                (true, false) => "accept",
                _ => "decline",
            };
            json!({ "decision": decision })
        };
        effects.push(ChatEffect::to_cli(bytes(&json!({ "id": asked.id, "result": cli_result }))));
        effects.push(ChatEffect::durable(bytes(line)));
        if self.open.is_empty() {
            set_status(record, "busy", now);
        }
    }

    fn viewer_request(&mut self, line: &Value, record: &mut HostRecord, effects: &mut Vec<ChatEffect>) {
        let id = text_of(line, "request_id").to_string();
        let Some(request) = get(line, "request") else {
            return;
        };
        let subtype = text_of(request, "subtype");
        match subtype {
            "set_goal" => {
                let status = text_of(request, "status");
                let given = text_of(request, "objective");
                let objective = if given.is_empty() {
                    self.goal.as_ref().map(|g| g.objective.clone()).unwrap_or_default()
                } else {
                    given.to_string()
                };
                let budget = get(request, "tokenBudget")
                    .and_then(Value::as_i64)
                    .or_else(|| self.goal.as_ref().and_then(|g| g.token_budget));
                if self.thread.is_empty() || objective.is_empty() || !GOAL_STATUSES.contains(&status) {
                    effects.push(live(&control_error(&id, "There is no goal to update.")));
                    return;
                }
                let params = clean([
                    ("threadId", json!(self.thread)),
                    ("objective", json!(objective)),
                    ("status", json!(status)),
                    ("tokenBudget", budget.map_or(Value::Null, |b| json!(b))),
                    ("origin", json!("user")),
                ]);
                effects.push(self.call("thread/goal/set", params, Pending::new("goal_set").viewer(id)));
            }
            "clear_goal" => {
                if self.thread.is_empty() {
                    effects.push(live(&control_error(&id, "There is no goal to clear.")));
                    return;
                }
                let params = json!({ "threadId": self.thread, "origin": "user" });
                effects.push(self.call("thread/goal/clear", params, Pending::new("goal_clear").viewer(id)));
            }
            "approve_guardian" => {
                let review_id = text_of(request, "reviewId");
                if self.thread.is_empty() || review_id.is_empty() {
                    effects.push(live(&control_error(&id, "There is no Guardian review to approve.")));
                    return;
                }
                let params = json!({ "threadId": self.thread, "reviewId": review_id });
                let pending = Pending::new("guardian_approve").viewer(id).name(review_id);
                effects.push(self.call("thread/approveGuardianDeniedAction", params, pending));
            }
            _ => {
                let done = match subtype {
                    "interrupt" => {
                        if !self.turn.is_empty() {
                            let params = json!({ "threadId": self.thread, "turnId": self.turn });
                            effects.push(self.call("turn/interrupt", params, Pending::new("interrupt")));
                        }
                        true
                    }
                    "set_model" if !text_of(request, "model").is_empty() => {
                        self.model = text_of(request, "model").to_string();
                        record.model = self.model.clone();
                        true
                    }
                    "set_permission_mode" if matches!(text_of(request, "mode"), ASK | FULL | PLAN) => {
                        self.mode = text_of(request, "mode").to_string();
                        record.permission_mode = self.mode.clone();
                        true
                    }
                    "apply_flag_settings"
                        if !text_of(get(request, "settings").unwrap_or(&NULL), "effortLevel").is_empty() =>
                    {
                        self.effort = text_of(get(request, "settings").unwrap_or(&NULL), "effortLevel").to_string();
                        record.effort = self.effort.clone();
                        true
                    }
                    _ => false,
                };
                effects.push(live(&if done {
                    control_success(&id, json!({ "mode": self.mode }))
                } else {
                    control_error(&id, &format!("Codex has no {subtype} setting"))
                }));
                if done && subtype != "interrupt" {
                    effects.push(frame(&self.settings_json()));
                }
            }
        }
    }

    fn settings_json(&self) -> String {
        to_string(&json!({
            "type": "settings",
            "mode": self.mode,
            "model": self.model,
            "effort": self.effort,
            "resume": "",
        }))
    }

    fn flush(&mut self, effects: &mut Vec<ChatEffect>) {
        if self.thread.is_empty() || self.turn_starting || self.waiting.is_empty() {
            return;
        }
        if !self.turn.is_empty() {
            for input in std::mem::take(&mut self.waiting) {
                let steer = self.steer(input);
                effects.push(steer);
            }
            return;
        }
        let first = self.waiting.remove(0);
        let start = self.start_turn(first);
        effects.push(start);
    }

    fn notification(&mut self, method: &str, p: &Value, record: &mut HostRecord, now: DateTime<Utc>, effects: &mut Vec<ChatEffect>) {
        match method {
            "turn/started" => {
                if let Some(started) = get(p, "turn") {
                    self.turn = text_of(started, "id").to_string();
                }
                self.turn_starting = false;
                if !self.diff_frame.is_empty() {
                    self.diff_frame.clear();
                    effects.push(frame(&empty_diff()));
                }
                effects.push(live(&json!({
                    "type": "system",
                    "subtype": "init",
                    "session_id": self.thread,
                    "model": self.model,
                    "permissionMode": self.mode,
                })));
                set_status(record, "busy", now);
                self.flush(effects);
            }
            "item/started" => {
                if let Some(began) = get(p, "item") {
                    self.item_started(began, record, effects);
                }
            }
            "item/agentMessage/delta" | "item/plan/delta" => {
                effects.push(live(&stream_delta(json!({ "type": "text_delta", "text": text_of(p, "delta") }))));
            }
            "item/reasoning/summaryTextDelta" | "item/reasoning/textDelta" => {
                effects.push(live(&stream_delta(json!({ "type": "thinking_delta", "thinking": text_of(p, "delta") }))));
            }
            "item/commandExecution/outputDelta" | "item/fileChange/outputDelta" => {
                let (item_id, delta) = (text_of(p, "itemId"), text_of(p, "delta"));
                if !item_id.is_empty() && !delta.is_empty() {
                    effects.push(live(&json!({
                        "type": "system",
                        "subtype": "tool_output_delta",
                        "tool_use_id": item_id,
                        "delta": delta,
                    })));
                }
            }
            "item/mcpToolCall/progress" => {
                let (item_id, message) = (text_of(p, "itemId"), text_of(p, "message"));
                if !item_id.is_empty() && !message.is_empty() {
                    effects.push(live(&tool_progress(item_id, message)));
                }
            }
            "turn/diff/updated" => {
                let diff = text_of(p, "diff");
                self.diff_frame = if diff.is_empty() {
                    String::new()
                } else {
                    to_string(&json!({ "type": "turn_diff", "diff": diff }))
                };
                effects.push(frame(&if self.diff_frame.is_empty() { empty_diff() } else { self.diff_frame.clone() }));
            }
            "thread/tokenUsage/updated" => {
                if let Some(usage) = get(p, "tokenUsage") {
                    self.update_usage(usage, record, effects);
                }
            }
            "account/rateLimits/updated" => {
                if let Some(limits) = get(p, "rateLimits") {
                    self.set_rate_limits(limits, effects);
                }
            }
            "item/completed" => {
                if let Some(ended) = get(p, "item") {
                    let given = text_of(p, "turnId");
                    let item_turn = if given.is_empty() { self.turn.clone() } else { given.to_string() };
                    let shown = self.tools_shown.remove(text_of(ended, "id"));
                    for line in Self::lines(ended, false, shown, &item_turn) {
                        effects.push(ChatEffect::durable(line));
                    }
                    if !self.titled && text_of(ended, "type") == "userMessage" {
                        let first = first_text(ended);
                        if !first.is_empty() {
                            self.titled = true;
                            retitle(&short(&first), record, effects);
                        }
                    }
                }
            }
            "turn/completed" => {
                let turn = get(p, "turn");
                let status = turn.map_or("", |t| text_of(t, "status"));
                let why = turn
                    .filter(|t| t.is_object())
                    .and_then(|t| get(t, "error"))
                    .map_or("", |e| text_of(e, "message"));
                self.turn.clear();
                self.turn_starting = false;
                for (key, _) in std::mem::take(&mut self.open) {
                    effects.push(durable(&json!({ "type": "control_cancel_request", "request_id": key })));
                }
                if status == "interrupted" {
                    effects.push(durable(&json!({
                        "type": "user",
                        "message": { "role": "user", "content": INTERRUPTED },
                        "parent_tool_use_id": null,
                    })));
                }
                let subtype = match status {
                    "failed" => "error",
                    "interrupted" => "error_during_execution",
                    _ => "success",
                };
                effects.push(durable(&json!({
                    "type": "result",
                    "subtype": subtype,
                    "is_error": status == "failed",
                    "result": why,
                })));
                record.last_event = "Stop".to_string();
                set_status(record, "idle", now);
                self.flush(effects);
            }
            "serverRequest/resolved" => {
                let settled = format!("{REQUEST_PREFIX}{}", get(p, "requestId").map(raw_id).unwrap_or_default());
                if self.take_open(&settled).is_some() {
                    effects.push(durable(&json!({ "type": "control_cancel_request", "request_id": settled })));
                    if self.open.is_empty() && !self.turn.is_empty() {
                        set_status(record, "busy", now);
                    }
                }
            }
            "thread/name/updated" => {
                let named = text_of(p, "threadName");
                if !named.is_empty() {
                    self.titled = true;
                    retitle(named, record, effects);
                }
            }
            "thread/goal/updated" => {
                if let Some(goal) = get(p, "goal") {
                    self.set_goal(parse_goal(goal), effects);
                }
            }
            "thread/goal/cleared" => self.set_goal(None, effects),
            "turn/plan/updated" => emit_plan_steps(p, effects),
            "thread/compacted" => {
                effects.push(durable(&json!({ "type": "system", "subtype": "compact_boundary" })));
            }
            "skills/changed" => {
                let params = json!({ "cwds": [self.cwd], "forceReload": true });
                effects.push(self.call("skills/list", params, Pending::new("skills")));
            }
            "mcpServer/startupStatus/updated" => {
                let (server, status) = (text_of(p, "name"), text_of(p, "status"));
                let error = match text_of(p, "error") {
                    "" => text_of(p, "failureReason"),
                    e => e,
                };
                if !server.is_empty() && matches!(status, "failed" | "errored") && !error.is_empty() {
                    effects.push(stderr(&format!("MCP server {server} failed: {error}")));
                }
            }
            "item/autoApprovalReview/started" => {
                let target = text_of(p, "targetItemId");
                if !target.is_empty() {
                    effects.push(live(&tool_progress(target, "Guardian reviewing…")));
                }
            }
            "item/autoApprovalReview/completed" => {
                let (target, review_id) = (text_of(p, "targetItemId"), text_of(p, "reviewId"));
                let review = get(p, "review").unwrap_or(&NULL);
                let status = text_of(review, "status");
                if status == "approved" && !target.is_empty() {
                    effects.push(live(&tool_progress(target, "Guardian approved")));
                } else if matches!(status, "denied" | "aborted") && !target.is_empty() {
                    effects.push(durable(&json!({
                        "type": "system",
                        "subtype": "guardian_denied",
                        "tool_use_id": target,
                        "review_id": review_id,
                        "status": status,
                        "risk_level": text_of(review, "riskLevel"),
                        "rationale": text_of(review, "rationale"),
                    })));
                }
            }
            "thread/queue/changed" => {
                let count = ["queuedSubmissions", "items", "queue"]
                    .iter()
                    .find_map(|name| get(p, name).and_then(Value::as_array))
                    .map_or(0, Vec::len);
                self.queue_frame = if count > 0 { to_string(&json!({ "type": "queue", "count": count })) } else { String::new() };
                effects.push(frame(&if self.queue_frame.is_empty() {
                    to_string(&json!({ "type": "queue", "count": 0 }))
                } else {
                    self.queue_frame.clone()
                }));
            }
            "error" => {
                if let Some(failed) = get(p, "error") {
                    effects.push(durable(&json!({
                        "type": "system",
                        "subtype": "api_error",
                        "error": { "message": text_of(failed, "message") },
                    })));
                }
            }
            _ => {}
        }
    }

    fn set_goal(&mut self, goal: Option<GoalState>, effects: &mut Vec<ChatEffect>) {
        self.goal_frame = match &goal {
            None => to_string(&json!({ "type": "goal", "goal": null })),
            Some(g) => to_string(&json!({
                "type": "goal",
                "goal": {
                    "objective": g.objective,
                    "status": g.status,
                    "tokenBudget": g.token_budget,
                    "tokensUsed": g.tokens_used,
                    "timeUsedSeconds": g.time_used_seconds,
                    "createdAt": g.created_at,
                    "updatedAt": g.updated_at,
                },
            })),
        };
        self.goal = goal;
        effects.push(frame(&self.goal_frame));
    }

    fn update_usage(&mut self, token_usage: &Value, record: &mut HostRecord, effects: &mut Vec<ChatEffect>) {
        if !token_usage.is_object() {
            return;
        }
        let last = get(token_usage, "last").filter(|l| l.is_object()).unwrap_or(&NULL);
        let total = get(token_usage, "total").filter(|t| t.is_object()).unwrap_or(&NULL);
        let input = num(last, "inputTokens");
        let cached = num(last, "cachedInputTokens");
        let output = num(last, "outputTokens");
        let reasoning = num(last, "reasoningOutputTokens");
        let last_total = num(last, "totalTokens");
        let thread_total = num(total, "totalTokens");
        let ctx = if input > 0 { input } else { last_total };
        let window = num(token_usage, "modelContextWindow");
        if ctx > 0 {
            record.context_tokens = ctx;
        }
        if window > 0 {
            record.context_window = window;
        }
        let effective_window = if window > 0 { window } else { record.context_window };
        if ctx <= 0 && effective_window <= 0 && thread_total <= 0 {
            return;
        }
        self.usage_frame = to_string(&json!({
            "type": "usage",
            "contextTokens": if ctx > 0 { ctx } else { record.context_tokens },
            "contextWindow": effective_window,
            "totalTokens": if thread_total > 0 { thread_total } else { last_total },
            "inputTokens": input,
            "cachedInputTokens": cached,
            "outputTokens": output,
            "reasoningOutputTokens": reasoning,
        }));
        effects.push(frame(&self.usage_frame));
    }

    fn set_rate_limits(&mut self, limits: &Value, effects: &mut Vec<ChatEffect>) {
        if !limits.is_object() {
            return;
        }
        let primary = rate_window(limits, "primary");
        let secondary = rate_window(limits, "secondary");
        let credits = match get(limits, "credits").filter(|c| c.is_object()) {
            Some(c) => json!({
                "hasCredits": get(c, "hasCredits") == Some(&Value::Bool(true)),
                "unlimited": get(c, "unlimited") == Some(&Value::Bool(true)),
                "balance": text_of(c, "balance"),
            }),
            None => Value::Null,
        };
        if primary.is_null() && secondary.is_null() && credits.is_null() {
            return;
        }
        self.rate_limits_frame = to_string(&json!({
            "type": "rate_limits",
            "limitId": text_of(limits, "limitId"),
            "limitName": text_of(limits, "limitName"),
            "primary": primary,
            "secondary": secondary,
            "credits": credits,
        }));
        effects.push(frame(&self.rate_limits_frame));
    }

    fn asked(&mut self, id: &Value, method: &str, p: &Value, record: &mut HostRecord, now: DateTime<Utc>, effects: &mut Vec<ChatEffect>) {
        if method == "mcpServer/elicitation/request" {
            self.elicited(id, p, record, now, effects);
            return;
        }
        let file = method == "item/fileChange/requestApproval";
        if !file && method != "item/commandExecution/requestApproval" {
            effects.push(ChatEffect::to_cli(bytes(&json!({
                "id": id,
                "error": { "code": -32601, "message": format!("Session Deck does not handle {method}") },
            }))));
            return;
        }
        let key = format!("{REQUEST_PREFIX}{}", raw_id(id));
        let command = command_of(p);
        self.set_open(key.clone(), OpenRequest { id: id.clone(), elicit: false });
        let remember = if file {
            json!([{ "type": "setMode", "mode": "acceptEdits", "destination": "session" }])
        } else {
            json!([{
                "type": "addRules",
                "rules": [{ "toolName": "Shell", "ruleContent": command }],
                "behavior": "allow",
                "destination": "session",
            }])
        };
        let tool = if file { "Edit" } else { "Shell" };
        effects.push(durable(&json!({
            "type": "control_request",
            "request_id": key,
            "request": {
                "subtype": "can_use_tool",
                "tool_name": tool,
                "tool_use_id": text_of(p, "itemId"),
                "description": text_of(p, "reason"),
                "input": if file { json!({}) } else { json!({ "command": command }) },
                "permission_suggestions": remember,
            },
        })));
        record.last_tool = tool.to_string();
        record.last_event = "PermissionRequest".to_string();
        set_status(record, "waiting", now);
    }

    fn elicited(&mut self, id: &Value, p: &Value, record: &mut HostRecord, now: DateTime<Utc>, effects: &mut Vec<ChatEffect>) {
        let key = format!("{REQUEST_PREFIX}e-{}", raw_id(id));
        let server = text_of(p, "serverName");
        let message = text_of(p, "message");
        let url = text_of(p, "url");
        let header = if server.is_empty() { "MCP".to_string() } else { format!("MCP: {server}") };
        let mut questions = Vec::new();
        let props = get(p, "requestedSchema")
            .filter(|s| s.is_object())
            .and_then(|s| get(s, "properties"))
            .and_then(Value::as_object);
        for (name, prop) in props.into_iter().flatten() {
            if !prop.is_object() {
                continue;
            }
            let label = [text_of(prop, "title"), text_of(prop, "description")]
                .into_iter()
                .find(|s| !s.is_empty())
                .unwrap_or(name.as_str());
            let mut options: Vec<Value> = get(prop, "enum")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(|s| json!({ "id": s, "label": s }))
                .collect();
            if options.is_empty() && text_of(prop, "type") == "boolean" {
                options.push(json!({ "id": "true", "label": "Yes" }));
                options.push(json!({ "id": "false", "label": "No" }));
            }
            questions.push(json!({
                "key": name,
                "header": header,
                "question": label,
                "options": options,
                "multiSelect": false,
            }));
        }
        if questions.is_empty() {
            let mut prompt =
                if message.is_empty() { format!("MCP server {server} requests confirmation.") } else { message.to_string() };
            if !url.is_empty() {
                prompt.push('\n');
                prompt.push_str(url);
            }
            questions.push(json!({
                "key": "confirm",
                "header": header,
                "question": prompt,
                "options": [{ "id": "accept", "label": "Accept" }],
                "multiSelect": false,
            }));
        }
        self.set_open(key.clone(), OpenRequest { id: id.clone(), elicit: true });
        effects.push(durable(&json!({
            "type": "control_request",
            "request_id": key,
            "request": {
                "subtype": "can_use_tool",
                "tool_name": "AskUserQuestion",
                "tool_use_id": key,
                "description": message,
                "input": { "questions": questions },
                "permission_suggestions": [],
            },
        })));
        record.last_tool = "AskUserQuestion".to_string();
        record.last_event = "PermissionRequest".to_string();
        set_status(record, "waiting", now);
    }

    fn answered(&mut self, pending: Pending, msg: &Value, record: &mut HostRecord, now: DateTime<Utc>, effects: &mut Vec<ChatEffect>) {
        let result = get(msg, "result").filter(|r| r.is_object());
        let ok = result.is_some();
        let res = result.unwrap_or(&NULL);
        let why = get(msg, "error").map_or("", |e| text_of(e, "message"));
        let because = |fallback: &str| if why.is_empty() { fallback.to_string() } else { why.to_string() };
        let colon = || if why.is_empty() { ".".to_string() } else { format!(": {why}") };
        let (request, tag) = (pending.request.as_str(), pending.tag.as_str());
        match pending.what {
            "initialize" => {
                effects.push(ChatEffect::to_cli(bytes(&json!({ "method": "initialized", "params": {} }))));
                effects.push(self.call("model/list", json!({}), Pending::new("models")));
                effects.push(self.open_thread());
            }
            "models" => {
                if ok {
                    self.load_models(res);
                    self.catalog = self.build_catalog();
                    effects.push(frame(&self.catalog));
                }
            }
            "skills" => {
                if ok {
                    self.load_skills(res);
                    self.catalog = self.build_catalog();
                    effects.push(frame(&self.catalog));
                }
            }
            "skills_reload" => {
                if !ok {
                    effects.push(ChatEffect::reply(tag, no_commands_frame(request, &because("Codex did not reload skills."))));
                    return;
                }
                self.load_skills(res);
                self.catalog = self.build_catalog();
                effects.push(frame(&self.catalog));
                let before = pending.before.clone().unwrap_or_default();
                let added: Vec<String> = self.skills.keys().filter(|k| !before.contains_key(*k)).cloned().collect();
                let removed: Vec<String> = before.keys().filter(|k| !self.skills.contains_key(*k)).cloned().collect();
                let changed: Vec<String> = self
                    .skills
                    .iter()
                    .filter(|(k, v)| before.get(*k).is_some_and(|prev| prev != *v))
                    .map(|(k, _)| k.clone())
                    .collect();
                effects.push(ChatEffect::reply(tag, commands_frame(request, self.skills.len(), &added, &removed, &changed)));
            }
            "compact" => {
                if !ok {
                    effects.push(stderr(&format!("Codex could not compact the conversation{}", colon())));
                    set_status(record, "idle", now);
                }
            }
            "review" => {
                if let Some(turn) = get(res, "turn").filter(|_| ok) {
                    self.turn = text_of(turn, "id").to_string();
                }
                self.turn_starting = false;
                if !ok {
                    effects.push(failed_result(&because("Codex did not start the review")));
                    record.last_event = "Stop".to_string();
                    set_status(record, "idle", now);
                }
            }
            "guardian_approve" => {
                if ok {
                    effects.push(durable(&json!({ "type": "system", "subtype": "guardian_approved", "review_id": pending.name })));
                    if !pending.viewer_id.is_empty() {
                        effects.push(live(&control_success(&pending.viewer_id, json!({}))));
                    }
                } else if !pending.viewer_id.is_empty() {
                    let error = because("Codex did not approve the Guardian-denied action.");
                    effects.push(live(&control_error(&pending.viewer_id, &error)));
                }
            }
            "rate_limits" => {
                if let Some(limits) = get(res, "rateLimits").filter(|_| ok) {
                    self.set_rate_limits(limits, effects);
                }
            }
            "mcp_reload" => {
                if !ok {
                    effects.push(mcp_refusal(request, tag, &because("Codex did not reload MCP servers.")));
                    return;
                }
                effects.push(self.call("mcpServerStatus/list", json!({}), Pending::asked("mcp_status", request, tag)));
            }
            "mcp_status" => {
                if !ok {
                    effects.push(mcp_refusal(request, tag, &because("Codex did not list MCP servers.")));
                    return;
                }
                effects.push(ChatEffect::reply(tag, codex_mcp_frame(request, res)));
            }
            "revert" => {
                if !ok {
                    effects.push(ChatEffect::reply(
                        tag,
                        bytes(&json!({
                            "type": "rewound",
                            "request": request,
                            "ok": false,
                            "dryRun": false,
                            "error": because("Codex did not rewind that turn."),
                        })),
                    ));
                    return;
                }
                self.tools_shown.clear();
                self.page_before.clear();
                effects.push(ChatEffect::reply(
                    tag,
                    bytes(&json!({ "type": "rewound", "request": request, "ok": true, "dryRun": false, "canRewind": true })),
                ));
                let session = format!("{}\n{}", record.title, record.transcript_path);
                effects.push(self.turns(None, Pending::new("seed").session(session)));
            }
            "thread" | "switch" | "fork" => self.opened(&pending, ok, res, why, record, effects),
            "seed" => self.seeded(&pending, ok, res, record, now, effects),
            "history" | "walk" => self.paged(pending, ok, res, effects),
            "sessions" => {
                let mut entries = Vec::new();
                let data = get(res, "data").filter(|_| ok).and_then(Value::as_array);
                for t in data.into_iter().flatten() {
                    let tid = text_of(t, "id");
                    if tid.is_empty() || tid.eq_ignore_ascii_case(&self.thread) {
                        continue;
                    }
                    let label = match text_of(t, "name") {
                        "" => one_line(text_of(t, "preview")),
                        given => given.to_string(),
                    };
                    let at = get(t, "updatedAt").and_then(Value::as_i64).map_or(0, |s| s * 1000);
                    if !label.is_empty() {
                        entries.push(SessionEntry { id: tid.to_string(), title: label, at, live: false });
                    }
                }
                effects.push(ChatEffect::reply(tag, list_frame(request, &self.thread, &entries)));
            }
            "rename" => {
                if !ok {
                    let error = because("Codex did not rename the conversation.");
                    effects.push(ChatEffect::reply(tag, not_renamed_frame(request, &error)));
                    return;
                }
                if pending.session == self.thread {
                    self.titled = true;
                    retitle(&pending.name, record, effects);
                }
                effects.push(ChatEffect::reply(tag, renamed_frame(request, &pending.name)));
            }
            "initial_name" => {}
            "goal" => {
                if ok {
                    let parsed = get(res, "goal").and_then(parse_goal);
                    if parsed.is_some() || self.goal.is_some() {
                        self.set_goal(parsed, effects);
                    }
                }
            }
            "goal_set" => {
                if ok {
                    if let Some(parsed) = get(res, "goal").and_then(parse_goal) {
                        self.set_goal(Some(parsed), effects);
                    }
                    if !pending.viewer_id.is_empty() {
                        effects.push(live(&control_success(&pending.viewer_id, json!({}))));
                    }
                } else if !pending.viewer_id.is_empty() {
                    effects.push(live(&control_error(&pending.viewer_id, &because("Codex did not update the goal."))));
                }
            }
            "goal_clear" => {
                if ok {
                    self.set_goal(None, effects);
                    if !pending.viewer_id.is_empty() {
                        effects.push(live(&control_success(&pending.viewer_id, json!({}))));
                    }
                } else if !pending.viewer_id.is_empty() {
                    effects.push(live(&control_error(&pending.viewer_id, &because("Codex did not clear the goal."))));
                }
            }
            "turn" => {
                if let Some(turn) = get(res, "turn").filter(|_| ok) {
                    self.turn = text_of(turn, "id").to_string();
                }
                self.turn_starting = false;
                if !ok {
                    effects.push(failed_result(&because("Codex did not start the turn")));
                    record.last_event = "Stop".to_string();
                    set_status(record, "idle", now);
                }
                self.flush(effects);
            }
            "steer" if !ok && get(msg, "error").is_some() => {
                effects.push(stderr(&format!("That message did not reach the running turn{}", colon())));
            }
            _ => {}
        }
    }

    fn opened(&mut self, pending: &Pending, ok: bool, res: &Value, why: &str, record: &mut HostRecord, effects: &mut Vec<ChatEffect>) {
        let colon = if why.is_empty() { ".".to_string() } else { format!(": {why}") };
        if !ok {
            match pending.what {
                "fork" => {
                    let error = if why.is_empty() { "Could not fork that conversation." } else { why };
                    effects.push(ChatEffect::reply(
                        pending.tag.as_str(),
                        bytes(&json!({ "type": "forked", "request": pending.request, "ok": false, "error": error })),
                    ));
                }
                "switch" => {
                    let error = format!("Could not resume that conversation{colon}");
                    effects.push(ChatEffect::reply(pending.tag.as_str(), refused_frame(&pending.request, &error)));
                }
                _ if self.resume.is_empty() => {
                    effects.push(stderr(&format!("Codex could not start a conversation{colon}")));
                }
                _ => {
                    effects.push(stderr(&format!("Could not resume that conversation{colon} A new one was started.")));
                    self.resume.clear();
                    effects.push(self.open_thread());
                }
            }
            return;
        }
        let Some(thread) = get(res, "thread") else {
            return;
        };
        let resumed = !pending.session.is_empty();
        self.thread = text_of(thread, "id").to_string();
        if pending.what == "fork" {
            effects.push(ChatEffect::reply(
                pending.tag.as_str(),
                bytes(&json!({ "type": "forked", "request": pending.request, "ok": true, "session": self.thread })),
            ));
        }
        self.turn.clear();
        self.tools_shown.clear();
        self.page_before.clear();
        if self.goal.is_some() || !self.goal_frame.is_empty() {
            self.set_goal(None, effects);
        }
        if !self.usage_frame.is_empty() {
            self.usage_frame.clear();
            effects.push(frame(&to_string(&json!({ "type": "usage", "contextTokens": 0, "contextWindow": 0 }))));
        }
        if !self.diff_frame.is_empty() {
            self.diff_frame.clear();
            effects.push(frame(&empty_diff()));
        }
        if !self.queue_frame.is_empty() {
            self.queue_frame.clear();
            effects.push(frame(&to_string(&json!({ "type": "queue", "count": 0 }))));
        }
        let switching = pending.what == "switch";
        if (self.model.is_empty() || switching) && !text_of(res, "model").is_empty() {
            self.model = text_of(res, "model").to_string();
        }
        if (self.effort.is_empty() || switching) && !text_of(res, "reasoningEffort").is_empty() {
            self.effort = text_of(res, "reasoningEffort").to_string();
        }
        let name = text_of(thread, "name");
        self.titled = !name.is_empty();
        let title = if self.titled { name.to_string() } else { short(text_of(thread, "preview")) };
        self.titled |= !title.is_empty();
        record.model = self.model.clone();
        record.effort = self.effort.clone();
        record.permission_mode = self.mode.clone();
        effects.push(frame(&self.settings_json()));
        let goal_params = json!({ "threadId": self.thread });
        effects.push(self.call("thread/goal/get", goal_params, Pending::new("goal")));
        if self.rate_limits_frame.is_empty() {
            effects.push(self.call("account/rateLimits/read", json!({}), Pending::new("rate_limits")));
        }
        if !self.skills_requested {
            self.skills_requested = true;
            let params = json!({ "cwds": [self.cwd], "forceReload": false });
            effects.push(self.call("skills/list", params, Pending::new("skills")));
        }
        let path = text_of(thread, "path");
        if resumed {
            let seed = Pending::asked("seed", &pending.request, &pending.tag).session(format!("{title}\n{path}"));
            effects.push(self.turns(None, seed));
        } else {
            record.session_id = self.thread.clone();
            record.transcript_path = path.to_string();
            if !self.thread.is_empty() && !self.initial_title.is_empty() {
                let initial = std::mem::take(&mut self.initial_title);
                self.titled = true;
                retitle(&initial, record, effects);
                let params = json!({ "threadId": self.thread, "name": initial });
                effects.push(self.call("thread/name/set", params, Pending::new("initial_name").session(self.thread.clone()).name(initial)));
            }
            self.flush(effects);
        }
    }

    fn seeded(&mut self, pending: &Pending, ok: bool, res: &Value, record: &mut HostRecord, now: DateTime<Utc>, effects: &mut Vec<ChatEffect>) {
        let mut named = pending.session.splitn(2, '\n');
        let title = named.next().unwrap_or("").to_string();
        let path = named.next().unwrap_or("").to_string();
        let (mut lines, next) = if ok {
            let (lines, next, _) = chronological(res, None);
            (lines, next)
        } else {
            (Vec::new(), None)
        };
        let mut earlier = next.is_some();
        let mut size: usize = lines.iter().map(|l| l.len() + 1).sum();
        let mut drop = 0;
        while drop + 1 < lines.len() && size > self.budget {
            size -= lines[drop].len() + 1;
            drop += 1;
        }
        if drop > 0 {
            lines.drain(..drop);
            earlier = true;
        } else {
            let first = first_uuid(&lines);
            if !first.is_empty() {
                self.page_before.insert(first, next);
            }
        }
        record.session_id = self.thread.clone();
        record.transcript_path = path;
        record.title = title.clone();
        record.last_tool.clear();
        record.last_event.clear();
        set_status(record, "idle", now);
        effects.push(ChatEffect::reset(ChatSeed {
            session: self.thread.clone(),
            title,
            path: record.transcript_path.clone(),
            lines,
            earlier,
        }));
        self.flush(effects);
    }

    fn paged(&mut self, pending: Pending, ok: bool, res: &Value, effects: &mut Vec<ChatEffect>) {
        if !ok {
            effects.push(ChatEffect::reply(pending.tag.as_str(), history_reply(Vec::new(), false, &pending.request)));
            return;
        }
        let walk = pending.what == "walk";
        let uuid = pending.uuid.clone();
        let (lines, next, found) = chronological(res, walk.then_some(uuid.as_str()));
        if walk && !found {
            match next {
                Some(cursor) => {
                    let onward = self.turns(Some(cursor), pending);
                    effects.push(onward);
                }
                None => effects.push(ChatEffect::reply(pending.tag.as_str(), history_reply(Vec::new(), false, &pending.request))),
            }
            return;
        }
        if lines.is_empty() && next.is_some() {
            let whole = Pending::asked("history", &pending.request, &pending.tag);
            effects.push(self.turns(next, whole));
            return;
        }
        let first = first_uuid(&lines);
        if !first.is_empty() {
            self.page_before.insert(first, next.clone());
        }
        effects.push(ChatEffect::reply(pending.tag.as_str(), history_reply(lines, next.is_some(), &pending.request)));
    }

    fn load_models(&mut self, models: &Value) {
        self.models.clear();
        for m in get(models, "data").and_then(Value::as_array).into_iter().flatten() {
            if text_of(m, "id").is_empty() || get(m, "hidden") == Some(&Value::Bool(true)) {
                continue;
            }
            let efforts: Vec<&str> = get(m, "supportedReasoningEfforts")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .map(|level| text_of(level, "reasoningEffort"))
                .filter(|e| !e.is_empty())
                .collect();
            self.models.push(json!({
                "value": text_of(m, "id"),
                "resolved": text_of(m, "model"),
                "name": text_of(m, "displayName"),
                "description": text_of(m, "description"),
                "efforts": efforts,
            }));
        }
    }

    fn load_skills(&mut self, result: &Value) {
        self.skills.clear();
        for entry in get(result, "data").and_then(Value::as_array).into_iter().flatten() {
            for s in get(entry, "skills").and_then(Value::as_array).into_iter().flatten() {
                if get(s, "enabled") == Some(&Value::Bool(false)) {
                    continue;
                }
                let name = text_of(s, "name");
                if name.is_empty() {
                    continue;
                }
                let description = match text_of(s, "shortDescription") {
                    "" => text_of(s, "description"),
                    short => short,
                };
                self.skills.insert(name.to_string(), description.to_string());
            }
        }
    }

    fn build_catalog(&self) -> String {
        let mut commands = vec![
            json!({
                "name": "review",
                "description": "Review uncommitted changes, a base branch, or a commit",
                "argumentHint": "[base <branch> | commit <sha> | <instructions>]",
            }),
            json!({ "name": "compact", "description": "Compact conversation history to free context", "argumentHint": "" }),
        ];
        for (name, description) in &self.skills {
            if name != "review" && name != "compact" {
                commands.push(json!({ "name": name, "description": description, "argumentHint": "" }));
            }
        }
        to_string(&json!({
            "type": "catalog",
            "agent": "Codex",
            "models": self.models,
            "commands": commands,
            "reload": true,
            "mcp": true,
            "fork": true,
            "rewind": true,
            "modes": [[ASK, "Ask before acting", "Ask"], [FULL, "Full access", "Full"], [PLAN, "Plan mode", "Plan"]],
        }))
    }

    fn item_started(&mut self, item: &Value, record: &mut HostRecord, effects: &mut Vec<ChatEffect>) {
        let kind = text_of(item, "type");
        if kind == "agentMessage" || kind == "reasoning" {
            let block = if kind == "reasoning" { "thinking" } else { "text" };
            effects.push(live(&json!({
                "type": "stream_event",
                "event": { "type": "content_block_start", "content_block": { "type": block } },
                "parent_tool_use_id": null,
            })));
            return;
        }
        if matches!(
            kind,
            "userMessage" | "hookPrompt" | "functionCallOutput" | "plan" | "contextCompaction" | "enteredReviewMode" | "exitedReviewMode"
        ) {
            return;
        }
        let Some(call) = tool_call(item, false) else {
            return;
        };
        self.tools_shown.insert(text_of(item, "id").to_string());
        record.last_tool = tool_name(item);
        effects.push(ChatEffect::durable(call));
    }

    /// A finished item as the lines a viewer reads; `call_shown` says the call was already sent when the item began.
    pub fn lines(item: &Value, history: bool, call_shown: bool, turn_id: &str) -> Vec<Vec<u8>> {
        let mut lines = Vec::new();
        let id = text_of(item, "id");
        match text_of(item, "type") {
            "userMessage" => {
                let mut user = Map::new();
                user.insert("type".into(), json!("user"));
                user.insert("uuid".into(), json!(id));
                user.insert("isReplay".into(), json!(true));
                user.insert("message".into(), json!({ "role": "user", "content": user_content(item) }));
                user.insert("parent_tool_use_id".into(), Value::Null);
                if !turn_id.is_empty() {
                    user.insert("turn_id".into(), json!(turn_id));
                }
                lines.push(line(user, history));
            }
            "agentMessage" => {
                let text = text_of(item, "text");
                if !text.is_empty() || !history {
                    lines.push(assistant(id, json!({ "type": "text", "text": text }), history));
                }
            }
            "plan" => {
                let plan = text_of(item, "text");
                if !plan.is_empty() {
                    lines.push(assistant(id, json!({ "type": "text", "text": plan }), history));
                }
            }
            "reasoning" => {
                let thought = strings(item, "summary")
                    .into_iter()
                    .chain(strings(item, "content"))
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
                    .join("\n\n");
                if !thought.is_empty() || !history {
                    lines.push(assistant(id, json!({ "type": "thinking", "thinking": thought }), history));
                }
            }
            "hookPrompt" | "functionCallOutput" => {}
            "contextCompaction" => lines.push(line(object(json!({ "type": "system", "subtype": "compact_boundary" })), history)),
            "enteredReviewMode" => {
                let text = match text_of(item, "review") {
                    "" => "Started review".to_string(),
                    review => format!("Started review: {review}"),
                };
                lines.push(line(object(json!({ "type": "host", "subtype": "note", "text": text })), history));
            }
            "exitedReviewMode" => {
                lines.push(line(object(json!({ "type": "host", "subtype": "note", "text": "Finished review" })), history));
            }
            _ => {
                if !call_shown && let Some(call) = tool_call(item, history) {
                    lines.push(call);
                }
                if let Some(result) = tool_result(item, history) {
                    lines.push(result);
                }
            }
        }
        if let Some(at) = Self::when(item) {
            for l in &mut lines {
                *l = stamped(l, at);
            }
        }
        lines
    }

    /// When an item was said: when it completed, or when it started if it has not; `None` when Codex recorded neither.
    pub fn when(item: &Value) -> Option<DateTime<Utc>> {
        if !item.is_object() {
            return None;
        }
        ["completedAtMs", "startedAtMs"].iter().find_map(|name| {
            let ms = get(item, name)?.as_i64()?;
            if ms <= 0 || ms > MAX_UNIX_MS {
                return None;
            }
            DateTime::from_timestamp_millis(ms)
        })
    }
}

impl ChatAgent for CodexChat {
    fn start(&mut self) -> Vec<ChatEffect> {
        let params = json!({
            "clientInfo": { "name": "session-deck", "title": "Session Deck", "version": "1" },
            "capabilities": null,
        });
        vec![self.call("initialize", params, Pending::new("initialize"))]
    }

    fn from_cli(&mut self, message: &Value, record: &mut HostRecord, now: DateTime<Utc>) -> Vec<ChatEffect> {
        let mut effects = Vec::new();
        if !message.is_object() {
            return effects;
        }
        let id = get(message, "id").filter(|v| v.is_number() || v.is_string());
        let method = text_of(message, "method");
        let p = get(message, "params").unwrap_or(&NULL);
        if method.is_empty() {
            if let Some(answered) = id.and_then(Value::as_i64)
                && let Some(pending) = self.pending.remove(&answered)
            {
                self.answered(pending, message, record, now, &mut effects);
            }
            return effects;
        }
        if let Some(id) = id {
            self.asked(id, method, p, record, now, &mut effects);
            return effects;
        }
        let about = text_of(p, "threadId");
        if !about.is_empty() && !about.eq_ignore_ascii_case(&self.thread) {
            return effects;
        }
        self.notification(method, p, record, now, &mut effects);
        effects
    }

    fn from_viewer(&mut self, line: &Value, record: &mut HostRecord, now: DateTime<Utc>) -> Vec<ChatEffect> {
        let mut effects = Vec::new();
        match text_of(line, "type") {
            "user" => {
                let Some(content) = get(line, "message").and_then(|m| get(m, "content")) else {
                    return effects;
                };
                if self.try_slash_command(content, record, now, &mut effects) {
                    return effects;
                }
                let input = self.input(content);
                if input.as_array().is_none_or(Vec::is_empty) {
                    return effects;
                }
                record.last_event = "UserPromptSubmit".to_string();
                set_status(record, "busy", now);
                if self.thread.is_empty() || self.turn_starting {
                    self.waiting.push(input);
                } else if !self.turn.is_empty() {
                    effects.push(self.steer(input));
                } else {
                    effects.push(self.start_turn(input));
                }
            }
            "control_response" => self.viewer_response(line, record, now, &mut effects),
            "control_request" => self.viewer_request(line, record, &mut effects),
            _ => {}
        }
        effects
    }

    fn tick(&mut self, _record: &mut HostRecord, _now: DateTime<Utc>) -> Vec<ChatEffect> {
        Vec::new()
    }

    fn history(&mut self, request: &str, uuid: &str, tag: &str) -> Vec<ChatEffect> {
        if self.thread.is_empty() || uuid.is_empty() {
            return vec![ChatEffect::reply(tag, history_reply(Vec::new(), false, request))];
        }
        match self.page_before.get(uuid).cloned() {
            Some(None) => vec![ChatEffect::reply(tag, history_reply(Vec::new(), false, request))],
            Some(Some(cursor)) => vec![self.turns(Some(cursor), Pending::asked("history", request, tag))],
            None => vec![self.turns(None, Pending::asked("walk", request, tag).uuid(uuid))],
        }
    }

    fn sessions(&mut self, request: &str, tag: &str) -> Vec<ChatEffect> {
        let params = json!({ "cwd": self.cwd, "limit": 100, "sortKey": "updated_at", "useStateDbOnly": true });
        vec![self.call("thread/list", params, Pending::asked("sessions", request, tag))]
    }

    fn resume(&mut self, request: &str, session: &str, tag: &str) -> Vec<ChatEffect> {
        let refusal = if !is_session_id(session) {
            "That conversation is not in this folder."
        } else if session.eq_ignore_ascii_case(&self.thread) {
            "That conversation is the one open here."
        } else if !self.turn.is_empty() || self.turn_starting {
            "Stop the current turn first."
        } else if self.changing(&[]) {
            "The session is already changing."
        } else {
            ""
        };
        if !refusal.is_empty() {
            return vec![ChatEffect::reply(tag, refused_frame(request, refusal))];
        }
        let params = json!({
            "threadId": session,
            "excludeTurns": true,
            "approvalPolicy": self.approval_policy(),
            "sandbox": "danger-full-access",
        });
        vec![self.call("thread/resume", params, Pending::asked("switch", request, tag).session(session))]
    }

    fn commands(&mut self, request: &str, tag: &str) -> Vec<ChatEffect> {
        let params = json!({ "cwds": [self.cwd], "forceReload": true });
        let pending = Pending::asked("skills_reload", request, tag).before(self.skills.clone());
        vec![self.call("skills/list", params, pending)]
    }

    fn rename(&mut self, request: &str, name: &str, tag: &str, _record: &mut HostRecord) -> Vec<ChatEffect> {
        if self.thread.is_empty() {
            return vec![ChatEffect::reply(tag, not_renamed_frame(request, "There is no conversation to name yet."))];
        }
        let params = json!({ "threadId": self.thread, "name": name });
        let pending = Pending::asked("rename", request, tag).session(self.thread.clone()).name(name);
        vec![self.call("thread/name/set", params, pending)]
    }

    fn catalog_frame(&self) -> String {
        self.catalog.clone()
    }

    fn settings_frame(&self) -> String {
        self.settings_json()
    }

    fn goal_frame(&self) -> String {
        self.goal_frame.clone()
    }

    fn state_frames(&self) -> Vec<String> {
        [&self.usage_frame, &self.rate_limits_frame, &self.diff_frame, &self.queue_frame]
            .into_iter()
            .filter(|f| !f.is_empty())
            .cloned()
            .collect()
    }

    fn mcp(&mut self, request: &str, ask: &Value, tag: &str) -> Vec<ChatEffect> {
        match text_of(ask, "action") {
            "reconnect" | "reload" => {
                vec![self.call("config/mcpServer/reload", json!({}), Pending::asked("mcp_reload", request, tag))]
            }
            "" | "status" | "list" => {
                vec![self.call("mcpServerStatus/list", json!({}), Pending::asked("mcp_status", request, tag))]
            }
            action => vec![mcp_refusal(request, tag, &format!("Codex MCP supports status and reload (not {action})."))],
        }
    }

    fn fork(&mut self, request: &str, _message_id: &str, turn_id: &str, tag: &str) -> Vec<ChatEffect> {
        let refusal = if self.thread.is_empty() {
            "There is no conversation to fork yet."
        } else if !self.turn.is_empty() || self.turn_starting {
            "Stop the current turn first."
        } else if self.changing(&["fork", "revert"]) {
            "The session is already changing."
        } else {
            ""
        };
        if !refusal.is_empty() {
            return vec![ChatEffect::reply(
                tag,
                bytes(&json!({ "type": "forked", "request": request, "ok": false, "error": refusal })),
            )];
        }
        let params = clean([
            ("threadId", json!(self.thread)),
            ("excludeTurns", json!(true)),
            ("approvalPolicy", json!(self.approval_policy())),
            ("sandbox", json!("danger-full-access")),
            ("lastTurnId", blank(turn_id)),
        ]);
        let pending = Pending::asked("fork", request, tag).session(self.thread.clone());
        vec![self.call("thread/fork", params, pending)]
    }

    fn rewind(&mut self, request: &str, _message_id: &str, turn_id: &str, dry_run: bool, tag: &str) -> Vec<ChatEffect> {
        let refusal = if self.thread.is_empty() {
            "There is no conversation to rewind yet."
        } else if turn_id.is_empty() {
            "No turn id to rewind to."
        } else if !self.turn.is_empty() || self.turn_starting {
            "Stop the current turn first."
        } else if self.changing(&["fork", "revert"]) {
            "The session is already changing."
        } else {
            ""
        };
        if !refusal.is_empty() {
            return vec![ChatEffect::reply(
                tag,
                bytes(&json!({ "type": "rewound", "request": request, "ok": false, "dryRun": dry_run, "error": refusal })),
            )];
        }
        if dry_run {
            return vec![ChatEffect::reply(
                tag,
                bytes(&json!({ "type": "rewound", "request": request, "ok": true, "dryRun": true, "canRewind": true })),
            )];
        }
        let params = json!({ "threadId": self.thread, "beforeTurnId": turn_id });
        let pending = Pending::asked("revert", request, tag).session(self.thread.clone());
        vec![self.call("thread/revert", params, pending)]
    }
}

fn get<'a>(value: &'a Value, name: &str) -> Option<&'a Value> {
    value.as_object()?.get(name)
}

fn text_of<'a>(value: &'a Value, name: &str) -> &'a str {
    get(value, name).and_then(Value::as_str).unwrap_or("")
}

fn num(value: &Value, name: &str) -> i64 {
    get(value, name).and_then(Value::as_i64).unwrap_or(0)
}

fn strings<'a>(item: &'a Value, name: &str) -> Vec<&'a str> {
    get(item, name).and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).collect()
}

fn raw_id(id: &Value) -> String {
    to_string(id).trim_matches('"').to_string()
}

fn bytes(value: &Value) -> Vec<u8> {
    serde_json::to_vec(value).unwrap_or_default()
}

fn to_string(value: &Value) -> String {
    serde_json::to_string(value).unwrap_or_default()
}

fn blank(text: &str) -> Value {
    if text.is_empty() { Value::Null } else { json!(text) }
}

fn clean<'a>(pairs: impl IntoIterator<Item = (&'a str, Value)>) -> Value {
    Value::Object(pairs.into_iter().filter(|(_, v)| !v.is_null()).map(|(k, v)| (k.to_string(), v)).collect())
}

fn object(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

fn durable(line: &Value) -> ChatEffect {
    ChatEffect::durable(bytes(line))
}

fn live(line: &Value) -> ChatEffect {
    ChatEffect::live(bytes(line))
}

fn frame(json: &str) -> ChatEffect {
    ChatEffect::frame(json.as_bytes().to_vec())
}

fn stderr(text: &str) -> ChatEffect {
    durable(&json!({ "type": "host", "subtype": "stderr", "text": text }))
}

fn failed_result(why: &str) -> ChatEffect {
    durable(&json!({ "type": "result", "subtype": "error", "is_error": true, "result": why }))
}

fn mcp_refusal(request: &str, tag: &str, error: &str) -> ChatEffect {
    ChatEffect::reply(tag, bytes(&json!({ "type": "mcp", "request": request, "ok": false, "error": error })))
}

fn control_success(request_id: &str, response: Value) -> Value {
    json!({
        "type": "control_response",
        "response": { "subtype": "success", "request_id": request_id, "response": response },
    })
}

fn control_error(request_id: &str, error: &str) -> Value {
    json!({
        "type": "control_response",
        "response": { "subtype": "error", "request_id": request_id, "error": error },
    })
}

fn stream_delta(delta: Value) -> Value {
    json!({
        "type": "stream_event",
        "event": { "type": "content_block_delta", "delta": delta },
        "parent_tool_use_id": null,
    })
}

fn tool_progress(tool_use_id: &str, message: &str) -> Value {
    json!({ "type": "system", "subtype": "tool_progress", "tool_use_id": tool_use_id, "message": message })
}

fn empty_diff() -> String {
    to_string(&json!({ "type": "turn_diff", "diff": "" }))
}

fn text_part(text: &str) -> Value {
    json!({ "type": "text", "text": text, "text_elements": [] })
}

fn history_reply(lines: Vec<Vec<u8>>, more: bool, request: &str) -> Vec<u8> {
    history_frame(&HistoryPage { lines, next: if more { 1 } else { -1 } }, request)
}

fn set_status(record: &mut HostRecord, status: &str, now: DateTime<Utc>) {
    if record.agent_status == status {
        return;
    }
    record.agent_status = status.to_string();
    record.status_at = Some(now);
}

fn retitle(title: &str, record: &mut HostRecord, effects: &mut Vec<ChatEffect>) {
    if title.is_empty() || record.title == title {
        return;
    }
    record.title = title.to_string();
    effects.push(frame(&to_string(&json!({ "type": "title", "title": title }))));
}

fn short(text: &str) -> String {
    let line = one_line(text);
    if line.encode_utf16().count() <= 60 {
        return line;
    }
    let mut cut = String::new();
    let mut units = 0;
    for c in line.chars() {
        units += c.len_utf16();
        if units > 59 {
            break;
        }
        cut.push(c);
    }
    format!("{}…", cut.trim_end())
}

fn parse_review_target(rest: &str) -> Value {
    if rest.is_empty() {
        return json!({ "type": "uncommittedChanges" });
    }
    if let Some(branch) = strip_prefix_ignore_case(rest, "base ").map(str::trim)
        && !branch.is_empty()
    {
        return json!({ "type": "baseBranch", "branch": branch });
    }
    if let Some(commit) = strip_prefix_ignore_case(rest, "commit ").map(str::trim)
        && !commit.is_empty()
    {
        let (sha, title) = match commit.find(' ') {
            Some(sp) => (&commit[..sp], commit[sp + 1..].trim()),
            None => (commit, ""),
        };
        return if title.is_empty() {
            json!({ "type": "commit", "sha": sha })
        } else {
            json!({ "type": "commit", "sha": sha, "title": title })
        };
    }
    json!({ "type": "custom", "instructions": rest })
}

fn strip_prefix_ignore_case<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    let head = text.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix).then(|| &text[prefix.len()..])
}

fn parse_goal(el: &Value) -> Option<GoalState> {
    if !el.is_object() {
        return None;
    }
    let (objective, status) = (text_of(el, "objective"), text_of(el, "status"));
    if objective.is_empty() && status.is_empty() {
        return None;
    }
    Some(GoalState {
        objective: objective.to_string(),
        status: status.to_string(),
        token_budget: get(el, "tokenBudget").and_then(Value::as_i64),
        tokens_used: num(el, "tokensUsed"),
        time_used_seconds: num(el, "timeUsedSeconds"),
        created_at: num(el, "createdAt"),
        updated_at: num(el, "updatedAt"),
    })
}

fn emit_plan_steps(p: &Value, effects: &mut Vec<ChatEffect>) {
    let mut steps = Vec::new();
    for entry in get(p, "plan").and_then(Value::as_array).into_iter().flatten() {
        let title = text_of(entry, "step");
        if title.is_empty() {
            continue;
        }
        let status = match text_of(entry, "status") {
            "inProgress" | "in_progress" => "in_progress",
            "completed" | "done" => "done",
            "failed" => "failed",
            "skipped" => "skipped",
            _ => "pending",
        };
        steps.push(json!({ "title": title, "status": status }));
    }
    effects.push(durable(&json!({
        "type": "system",
        "subtype": "plan_steps",
        "explanation": text_of(p, "explanation"),
        "steps": steps,
    })));
}

fn whole_or_fraction(value: f64) -> Value {
    if value.fract() == 0.0 && value.abs() < 9.0e15 {
        json!(value as i64)
    } else {
        json!(value)
    }
}

fn rate_window(parent: &Value, name: &str) -> Value {
    let Some(w) = get(parent, name).filter(|w| w.is_object()) else {
        return Value::Null;
    };
    let used = get(w, "usedPercent").and_then(Value::as_f64);
    let mins = get(w, "windowDurationMins").and_then(Value::as_i64);
    let resets = get(w, "resetsAt").and_then(Value::as_i64);
    if used.is_none() && mins.is_none() && resets.is_none() {
        return Value::Null;
    }
    json!({
        "usedPercent": used.map_or(json!(0), whole_or_fraction),
        "windowDurationMins": mins.unwrap_or(0),
        "resetsAt": resets.unwrap_or(0),
    })
}

fn extract_elicit_content(answer: Option<&Value>) -> Value {
    let Some(answer) = answer.filter(|a| a.is_object()) else {
        return json!({});
    };
    if let Some(direct) = get(answer, "content").filter(|c| c.is_object()) {
        return direct.clone();
    }
    if let Some(updated) = get(answer, "updatedInput").filter(|u| u.is_object()) {
        if let Some(elicit) = get(updated, "elicit").filter(|e| e.is_object()) {
            return elicit.clone();
        }
        if let Some(answers) = get(updated, "answers").filter(|a| a.is_object()) {
            return answers.clone();
        }
    }
    json!({})
}

fn codex_mcp_frame(request: &str, result: &Value) -> Vec<u8> {
    let mut servers = Vec::new();
    for s in get(result, "data").and_then(Value::as_array).into_iter().flatten() {
        let name = text_of(s, "name");
        if name.is_empty() {
            continue;
        }
        let auth = text_of(s, "authStatus");
        let needs_auth = auth.eq_ignore_ascii_case("notLoggedIn") || auth.eq_ignore_ascii_case("expired");
        let tools: Vec<Value> = match get(s, "tools") {
            Some(Value::Object(props)) => props
                .iter()
                .map(|(tool, body)| json!({ "name": tool, "description": text_of(body, "description") }))
                .collect(),
            Some(Value::Array(list)) => list
                .iter()
                .filter(|t| !text_of(t, "name").is_empty())
                .map(|t| json!({ "name": text_of(t, "name"), "description": text_of(t, "description") }))
                .collect(),
            _ => Vec::new(),
        };
        servers.push(json!({
            "name": name,
            "scope": "codex",
            "transport": "mcp",
            "url": "",
            "command": "",
            "disabled": false,
            "needsAuth": needs_auth,
            "connected": !needs_auth,
            "status": if auth.is_empty() { "connected" } else { auth },
            "error": "",
            "editable": false,
            "canToggle": false,
            "canReconnect": false,
            "tools": tools,
        }));
    }
    bytes(&json!({
        "type": "mcp",
        "request": request,
        "ok": true,
        "agent": "Codex",
        "live": true,
        "canToggle": false,
        "canReconnect": true,
        "servers": servers,
    }))
}

fn line(mut map: Map<String, Value>, history: bool) -> Vec<u8> {
    if history {
        map.insert("history".into(), Value::Bool(true));
    }
    bytes(&Value::Object(map))
}

fn assistant(id: &str, block: Value, history: bool) -> Vec<u8> {
    line(
        object(json!({
            "type": "assistant",
            "uuid": id,
            "message": { "role": "assistant", "content": [block] },
            "parent_tool_use_id": null,
        })),
        history,
    )
}

fn tool_name(item: &Value) -> String {
    match text_of(item, "type") {
        "commandExecution" => "Shell".to_string(),
        "fileChange" => "Edit".to_string(),
        "mcpToolCall" => format!("{}:{}", text_of(item, "server"), text_of(item, "tool")),
        "dynamicToolCall" => text_of(item, "tool").to_string(),
        "collabAgentToolCall" | "subAgentActivity" => "Agent".to_string(),
        "webSearch" => "WebSearch".to_string(),
        "" => "Tool".to_string(),
        other => {
            let mut chars = other.chars();
            let first = chars.next().unwrap_or_default();
            let mut upper = first.to_uppercase();
            let head = match (upper.next(), upper.next()) {
                (Some(c), None) => c,
                _ => first,
            };
            format!("{head}{}", chars.as_str())
        }
    }
}

fn tool_call(item: &Value, history: bool) -> Option<Vec<u8>> {
    let id = text_of(item, "id");
    if id.is_empty() {
        return None;
    }
    let input = match text_of(item, "type") {
        "commandExecution" => json!({ "command": command_of(item) }),
        "fileChange" => {
            let changes = changes(item);
            json!({
                "file_path": changes.iter().map(|(path, _)| path.as_str()).collect::<Vec<_>>().join(", "),
                "diff": changes.iter().map(|(_, diff)| diff.as_str()).collect::<Vec<_>>().join("\n"),
            })
        }
        "mcpToolCall" | "dynamicToolCall" => get(item, "arguments").cloned().unwrap_or_else(|| json!({})),
        "collabAgentToolCall" => json!({ "prompt": text_of(item, "prompt") }),
        "webSearch" => json!({ "query": text_of(item, "query") }),
        _ => json!({}),
    };
    Some(assistant(id, json!({ "type": "tool_use", "id": id, "name": tool_name(item), "input": input }), history))
}

fn tool_result(item: &Value, history: bool) -> Option<Vec<u8>> {
    let (id, status) = (text_of(item, "id"), text_of(item, "status"));
    if id.is_empty() || status == "inProgress" {
        return None;
    }
    let mut failed = status == "failed" || status == "declined";
    let mut text = String::new();
    match text_of(item, "type") {
        "commandExecution" => {
            text = text_of(item, "aggregatedOutput").to_string();
            let nonzero = get(item, "exitCode")
                .filter(|c| c.is_number())
                .is_some_and(|c| c.as_i64().map_or_else(|| c.as_f64().is_some_and(|f| f != 0.0), |n| n != 0));
            if nonzero {
                failed = true;
            }
            if status == "declined" && text.is_empty() {
                text = "Declined.".to_string();
            }
        }
        "fileChange" => {
            if failed {
                text = if status == "declined" { "Declined." } else { "The change was not applied." }.to_string();
            }
        }
        "mcpToolCall" => {
            let error = get(item, "error").map_or("", |e| text_of(e, "message"));
            if !error.is_empty() {
                text = error.to_string();
                failed = true;
            } else if let Some(content) =
                get(item, "result").filter(|r| r.is_object()).and_then(|r| get(r, "content")).and_then(Value::as_array)
            {
                text = content
                    .iter()
                    .map(|c| match text_of(c, "text") {
                        "" => to_string(c),
                        t => t.to_string(),
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
            }
        }
        _ => {}
    }
    Some(line(
        object(json!({
            "type": "user",
            "uuid": id,
            "message": {
                "role": "user",
                "content": [{ "type": "tool_result", "tool_use_id": id, "content": text, "is_error": failed }],
            },
            "parent_tool_use_id": null,
        })),
        history,
    ))
}

fn command_of(item: &Value) -> String {
    if let Some(actions) = get(item, "commandActions").and_then(Value::as_array)
        && actions.len() == 1
    {
        let inner = text_of(&actions[0], "command");
        if !inner.is_empty() {
            return inner.to_string();
        }
    }
    text_of(item, "command").to_string()
}

fn changes(item: &Value) -> Vec<(String, String)> {
    let mut changes = Vec::new();
    for change in get(item, "changes").and_then(Value::as_array).into_iter().flatten() {
        let mut diff = text_of(change, "diff").to_string();
        let kind = get(change, "kind").map_or("", |k| text_of(k, "type"));
        if kind == "add" || kind == "delete" {
            let sign = if kind == "add" { '+' } else { '-' };
            diff = diff
                .trim_end_matches('\n')
                .split('\n')
                .map(|l| format!("{sign}{}", l.trim_end_matches('\r')))
                .collect::<Vec<_>>()
                .join("\n");
        }
        changes.push((text_of(change, "path").to_string(), diff.trim_end_matches('\n').to_string()));
    }
    changes
}

fn user_content(item: &Value) -> Value {
    let mut blocks = Vec::new();
    let mut text = String::new();
    for part in get(item, "content").and_then(Value::as_array).into_iter().flatten() {
        match text_of(part, "type") {
            "text" => {
                let (clean, docs) = extract_references(text_of(part, "text"));
                if !clean.is_empty() {
                    if !text.is_empty() {
                        text.push('\n');
                    }
                    text.push_str(&clean);
                }
                for name in docs {
                    blocks.push(json!({
                        "type": "document",
                        "title": name,
                        "source": { "type": "base64", "media_type": "application/pdf", "data": "", "omitted": 1 },
                    }));
                }
            }
            "image" | "localImage" => blocks.push(json!({
                "type": "image",
                "source": { "type": "base64", "media_type": "", "data": "", "omitted": text_of(part, "url").encode_utf16().count() },
            })),
            _ => {}
        }
    }
    if blocks.is_empty() {
        return Value::String(text);
    }
    if !text.is_empty() {
        blocks.insert(0, json!({ "type": "text", "text": text }));
    }
    Value::Array(blocks)
}

fn first_text(item: &Value) -> String {
    let mut doc_fallback: Option<String> = None;
    for part in get(item, "content").and_then(Value::as_array).into_iter().flatten() {
        let text = text_of(part, "text");
        if text_of(part, "type") != "text" || text.is_empty() {
            continue;
        }
        let (clean, docs) = extract_references(text);
        if !clean.is_empty() {
            return clean;
        }
        if doc_fallback.is_none() {
            doc_fallback = docs.into_iter().next();
        }
    }
    doc_fallback.unwrap_or_default()
}

/// A page of turns (newest first, as the app server gives them) as lines oldest first; with `before`, only what
/// precedes the item of that id, and whether it was on the page.
fn chronological(page: &Value, before: Option<&str>) -> (Vec<Vec<u8>>, Option<String>, bool) {
    let next = Some(text_of(page, "nextCursor")).filter(|c| !c.is_empty()).map(str::to_string);
    let mut found = before.is_none();
    let mut lines = Vec::new();
    let Some(turns) = get(page, "data").and_then(Value::as_array) else {
        return (lines, next, found);
    };
    let mut from = 0;
    let mut partial = None;
    if let Some(before) = before {
        for (i, turn) in turns.iter().enumerate() {
            let holds = get(turn, "items")
                .and_then(Value::as_array)
                .is_some_and(|items| items.iter().any(|item| text_of(item, "id") == before));
            if holds {
                found = true;
                partial = Some(turn);
                from = i + 1;
                break;
            }
        }
    }
    if !found {
        return (lines, next, found);
    }
    for turn in turns[from..].iter().rev() {
        add_turn(turn, None, &mut lines);
    }
    if let Some(cut) = partial {
        add_turn(cut, before, &mut lines);
    }
    (lines, next, found)
}

fn add_turn(turn: &Value, stop_at: Option<&str>, lines: &mut Vec<Vec<u8>>) {
    let turn_id = text_of(turn, "id");
    let Some(items) = get(turn, "items").and_then(Value::as_array) else {
        return;
    };
    for item in items {
        if stop_at.is_some_and(|stop| text_of(item, "id") == stop) {
            return;
        }
        lines.extend(CodexChat::lines(item, true, false, turn_id));
    }
    if stop_at.is_none() && text_of(turn, "status") == "interrupted" {
        lines.push(bytes(&json!({
            "type": "user",
            "history": true,
            "message": { "role": "user", "content": INTERRUPTED },
            "parent_tool_use_id": null,
        })));
    }
}

fn first_uuid(lines: &[Vec<u8>]) -> String {
    for line in lines {
        let Ok(value) = serde_json::from_slice::<Value>(line) else {
            continue;
        };
        if matches!(text_of(&value, "type"), "user" | "assistant") {
            let uuid = text_of(&value, "uuid");
            if !uuid.is_empty() {
                return uuid.to_string();
            }
        }
    }
    String::new()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat_agent::ChatEffectKind;
    use base64::Engine;
    use chrono::TimeZone;

    const THREAD: &str = "01a1d346-0f38-74b1-9d27-2413232a9b1e";
    const OTHER: &str = "01a1d33c-2727-70f0-b24f-116fd1536c2a";
    const THIRD: &str = "33333333-3333-4333-8333-333333333333";
    const THREAD_RESULT: &str = r#"{"thread":{"id":"THREAD","preview":"","name":null,"path":"C:\\Users\\x\\.codex\\sessions\\rollout-THREAD.jsonl"},"model":"gpt-6-astra","reasoningEffort":"medium"}"#;
    const EXEC: &str = r#"{"type":"commandExecution","id":"exec-1","command":"\"C:\\\\pwsh.exe\" -Command 'echo hi'","commandActions":[{"type":"unknown","command":"echo hi"}],"status":"STATUS","aggregatedOutput":OUTPUT,"exitCode":CODE}"#;

    fn t0() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 11, 12, 12, 0, 0).unwrap()
    }

    fn j(text: &str) -> Value {
        serde_json::from_str(text).unwrap_or_else(|e| panic!("bad json {text}: {e}"))
    }

    fn parse(line: &[u8]) -> Value {
        serde_json::from_slice(line).unwrap()
    }

    fn of(effect: &ChatEffect) -> Value {
        parse(&effect.data)
    }

    fn raw(effect: &ChatEffect) -> String {
        String::from_utf8(effect.data.clone()).unwrap()
    }

    fn of_kind(effects: &[ChatEffect], kind: ChatEffectKind) -> Vec<Value> {
        effects.iter().filter(|e| e.kind == kind).map(of).collect()
    }

    fn sent(effects: &[ChatEffect]) -> Vec<Value> {
        of_kind(effects, ChatEffectKind::ToCli)
    }

    fn kept(effects: &[ChatEffect]) -> Vec<Value> {
        of_kind(effects, ChatEffectKind::Durable)
    }

    fn passed(effects: &[ChatEffect]) -> Vec<Value> {
        of_kind(effects, ChatEffectKind::Live)
    }

    fn frames(effects: &[ChatEffect]) -> Vec<Value> {
        of_kind(effects, ChatEffectKind::Frame)
    }

    fn replies(effects: &[ChatEffect]) -> Vec<&ChatEffect> {
        effects.iter().filter(|e| e.kind == ChatEffectKind::Reply).collect()
    }

    fn reset_seed(effects: &[ChatEffect]) -> ChatSeed {
        let resets: Vec<&ChatEffect> = effects.iter().filter(|e| e.kind == ChatEffectKind::Reset).collect();
        single(resets).seed.clone().unwrap()
    }

    fn single<T: std::fmt::Debug>(items: Vec<T>) -> T {
        assert_eq!(items.len(), 1, "expected exactly one: {items:?}");
        items.into_iter().next().unwrap()
    }

    fn method(m: &Value) -> &str {
        m["method"].as_str().unwrap()
    }

    fn id(m: &Value) -> i64 {
        m["id"].as_i64().unwrap()
    }

    fn find(messages: &[Value], wanted: &str) -> Value {
        single(messages.iter().filter(|m| m["method"] == wanted).cloned().collect())
    }

    fn methods(messages: &[Value]) -> Vec<&str> {
        messages.iter().map(method).collect()
    }

    fn types(lines: &[Value]) -> Vec<&str> {
        lines.iter().map(|l| l["type"].as_str().unwrap_or("")).collect()
    }

    fn response(id: i64, result: &str) -> Value {
        j(&format!(r#"{{"id":{id},"result":{result}}}"#))
    }

    fn failure(id: i64, message: &str) -> Value {
        json!({ "id": id, "error": { "code": -32000, "message": message } })
    }

    fn note(method: &str, params: &str) -> Value {
        j(&format!(r#"{{"method":"{method}","params":{params}}}"#))
    }

    fn on_thread(params: &str) -> String {
        params.replace("THREAD", THREAD)
    }

    fn user_says(text: &str) -> Value {
        json!({ "type": "user", "message": { "role": "user", "content": text }, "parent_tool_use_id": null, "session_id": "" })
    }

    fn item(kind: &str, item: &str) -> Value {
        note(&format!("item/{kind}"), &format!(r#"{{"threadId":"{THREAD}","item":{item}}}"#))
    }

    fn turn_started(thread: &str, turn: &str) -> Value {
        json!({ "method": "turn/started", "params": { "threadId": thread, "turn": { "id": turn } } })
    }

    fn turn_completed(thread: &str, turn: &str, status: &str) -> Value {
        json!({ "method": "turn/completed", "params": { "threadId": thread, "turn": { "id": turn, "status": status, "error": null } } })
    }

    fn thread_result(thread: &str) -> String {
        THREAD_RESULT.replace("THREAD", thread)
    }

    fn exec(id: &str, status: &str, output: &str, code: &str) -> String {
        EXEC.replace("exec-1", id).replace("STATUS", status).replace("OUTPUT", output).replace("CODE", code)
    }

    fn control(request_id: &str, request: Value) -> Value {
        json!({ "type": "control_request", "request_id": request_id, "request": request })
    }

    fn turn(id: &str, status: &str, items: &[String]) -> String {
        format!(r#"{{"id":"{id}","status":"{status}","items":[{}]}}"#, items.join(","))
    }

    fn user_item(id: &str, text: &str) -> String {
        format!(r#"{{"type":"userMessage","id":"{id}","content":[{{"type":"text","text":"{text}"}}]}}"#)
    }

    fn agent_item(id: &str, text: &str) -> String {
        format!(r#"{{"type":"agentMessage","id":"{id}","text":"{text}"}}"#)
    }

    fn page(next: Option<&str>, turns_newest_first: &[String]) -> String {
        let cursor = next.map_or("null".to_string(), |c| format!("\"{c}\""));
        format!(r#"{{"data":[{}],"nextCursor":{cursor}}}"#, turns_newest_first.join(","))
    }

    fn uuids(frame: &Value) -> Vec<String> {
        frame["lines"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|l| l.get("uuid").and_then(Value::as_str).map(str::to_string))
            .collect()
    }

    fn open_with(session: &str, model: &str, effort: &str, mode: &str) -> (CodexChat, HostRecord) {
        let mut chat = CodexChat::new(r"C:\work", session, model, effort, mode, DEFAULT_SEED_BYTES);
        let mut record = HostRecord::default();
        let hello = single(sent(&chat.start()));
        assert_eq!(method(&hello), "initialize");
        let next = sent(&chat.from_cli(&response(id(&hello), r#"{"userAgent":"x"}"#), &mut record, t0()));
        let opening = if session.is_empty() { "thread/start" } else { "thread/resume" };
        assert_eq!(methods(&next), ["initialized", "model/list", opening]);
        assert!(next[0].get("id").is_none());
        let thread = if session.is_empty() { THREAD } else { session };
        chat.from_cli(&response(id(&next[2]), &thread_result(thread)), &mut record, t0());
        (chat, record)
    }

    fn open() -> (CodexChat, HostRecord) {
        open_with("", "", "", FULL)
    }

    #[test]
    fn an_item_codex_recorded_a_time_for_carries_it_live_and_read_back() {
        let (started, completed) = (1_794_940_000_000_i64, 1_794_940_004_500_i64);
        let when = DateTime::from_timestamp_millis(completed).unwrap().format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string();
        let timed = |kind: &str, rest: &str| {
            j(&format!(r#"{{"type":"{kind}",{rest},"startedAtMs":{started},"completedAtMs":{completed}}}"#))
        };
        for history in [true, false] {
            let user = CodexChat::lines(&timed("userMessage", r#""id":"u1","content":[{"type":"text","text":"hi"}]"#), history, false, "");
            assert_eq!(parse(&single(user))["timestamp"], when.as_str());
            let agent = CodexChat::lines(&timed("agentMessage", r#""id":"a1","text":"hello""#), history, false, "");
            assert_eq!(parse(&single(agent))["timestamp"], when.as_str());
        }
        let running = j(&format!(r#"{{"type":"agentMessage","startedAtMs":{started},"completedAtMs":null}}"#));
        assert_eq!(CodexChat::when(&running), DateTime::from_timestamp_millis(started));
        let done = j(&format!(r#"{{"type":"agentMessage","startedAtMs":{started},"completedAtMs":{completed}}}"#));
        assert_eq!(CodexChat::when(&done), DateTime::from_timestamp_millis(completed));
        assert_eq!(CodexChat::when(&j(r#"{"type":"agentMessage","id":"a1","text":"hello"}"#)), None);
        assert_eq!(CodexChat::when(&j(r#"{"type":"agentMessage","startedAtMs":0,"completedAtMs":"soon"}"#)), None);
        let untimed = CodexChat::lines(&j(r#"{"type":"agentMessage","id":"a1","text":"hello"}"#), true, false, "");
        assert!(parse(&single(untimed)).get("timestamp").is_none());
    }

    #[test]
    fn it_introduces_itself_asks_for_the_models_and_opens_a_thread_as_the_mode_says() {
        let mut chat = CodexChat::new(r"C:\work", "", "", "", ASK, DEFAULT_SEED_BYTES);
        let mut record = HostRecord::default();
        let hello = single(sent(&chat.start()));
        let next = sent(&chat.from_cli(&response(id(&hello), "{}"), &mut record, t0()));
        let start = find(&next, "thread/start");
        let params = &start["params"];
        assert_eq!(params["cwd"], r"C:\work");
        assert_eq!(params["approvalPolicy"], "untrusted");
        assert_eq!(params["sandbox"], "danger-full-access");
        assert!(params.get("model").is_none());

        let models = find(&next, "model/list");
        let told = chat.from_cli(
            &response(
                id(&models),
                r#"{"data":[{"id":"gpt-6-astra","model":"gpt-6-astra","displayName":"GPT-6-Astra","description":"Deep","hidden":false,"supportedReasoningEfforts":[{"reasoningEffort":"low"},{"reasoningEffort":"ultra"}]},{"id":"secret","model":"secret","displayName":"Hidden","hidden":true,"supportedReasoningEfforts":[]}]}"#,
            ),
            &mut record,
            t0(),
        );
        let catalog_effect = single(told.iter().filter(|e| e.kind == ChatEffectKind::Frame).collect());
        let catalog = of(catalog_effect);
        assert_eq!(catalog["type"], "catalog");
        assert_eq!(catalog["agent"], "Codex");
        let only = single(catalog["models"].as_array().unwrap().clone());
        assert_eq!(only["value"], "gpt-6-astra");
        assert_eq!(only["name"], "GPT-6-Astra");
        assert_eq!(only["efforts"], json!(["low", "ultra"]));
        let modes: Vec<&str> = catalog["modes"].as_array().unwrap().iter().map(|m| m[0].as_str().unwrap()).collect();
        assert_eq!(modes, ["default", "bypassPermissions", "plan"]);
        assert_eq!(raw(catalog_effect), chat.catalog_frame());

        let opened = chat.from_cli(&response(id(&start), &thread_result(THREAD)), &mut record, t0());
        assert_eq!(
            (record.session_id.as_str(), record.model.as_str(), record.effort.as_str(), record.permission_mode.as_str()),
            (THREAD, "gpt-6-astra", "medium", "default")
        );
        assert!(record.transcript_path.ends_with(&format!("{THREAD}.jsonl")));
        let settings = single(frames(&opened));
        assert_eq!(settings["type"], "settings");
        assert_eq!(settings["mode"], "default");
        assert_eq!(settings["model"], "gpt-6-astra");
        assert_eq!(settings["effort"], "medium");
    }

    #[test]
    fn a_message_starts_a_turn_and_one_typed_while_a_turn_runs_joins_it() {
        let (mut chat, mut record) = open_with("", "gpt-6.1-sol", "high", FULL);
        let first = single(sent(&chat.from_viewer(&user_says("do the thing"), &mut record, t0())));
        let params = &first["params"];
        assert_eq!(method(&first), "turn/start");
        assert_eq!(params["threadId"], THREAD);
        assert_eq!(params["approvalPolicy"], "never");
        assert_eq!(params["sandboxPolicy"]["type"], "dangerFullAccess");
        assert_eq!(params["model"], "gpt-6.1-sol");
        assert_eq!(params["effort"], "high");
        assert_eq!(params["input"][0]["type"], "text");
        assert_eq!(params["input"][0]["text"], "do the thing");
        assert_eq!((record.agent_status.as_str(), record.last_event.as_str()), ("busy", "UserPromptSubmit"));

        assert!(chat.from_viewer(&user_says("and this"), &mut record, t0()).is_empty());
        let began = chat.from_cli(&response(id(&first), r#"{"turn":{"id":"turn-1","status":"inProgress"}}"#), &mut record, t0());
        let steer = single(sent(&began));
        assert_eq!(method(&steer), "turn/steer");
        assert_eq!(steer["params"]["expectedTurnId"], "turn-1");
        assert_eq!(steer["params"]["input"][0]["text"], "and this");
        assert_eq!(method(&single(sent(&chat.from_viewer(&user_says("one more"), &mut record, t0())))), "turn/steer");

        let started = chat.from_cli(&turn_started(THREAD, "turn-1"), &mut record, t0());
        let init = single(passed(&started));
        assert_eq!(init["type"], "system");
        assert_eq!(init["subtype"], "init");
        assert_eq!(init["session_id"], THREAD);
        assert_eq!(init["model"], "gpt-6.1-sol");
        assert!(kept(&started).is_empty());

        let with_image = j(r#"{"type":"user","message":{"role":"user","content":[{"type":"image","source":{"type":"base64","media_type":"image/png","data":"QUJD"}}]}}"#);
        let input = single(sent(&chat.from_viewer(&with_image, &mut record, t0())))["params"]["input"].clone();
        assert_eq!(input[0]["type"], "image");
        assert_eq!(input[0]["url"], "data:image/png;base64,QUJD");
        assert!(chat.from_viewer(&user_says(""), &mut record, t0()).is_empty());
    }

    #[test]
    fn a_pdf_is_saved_to_disk_for_codex_and_echoes_back_as_a_document_block() {
        let dir = tempfile::tempdir().unwrap();
        let mut chat = CodexChat::new(r"C:\work", "", "", "", FULL, DEFAULT_SEED_BYTES).with_attachments_dir(dir.path().join("pdfs"));
        let mut record = HostRecord::default();
        let hello = single(sent(&chat.start()));
        let next = sent(&chat.from_cli(&response(id(&hello), "{}"), &mut record, t0()));
        chat.from_cli(&response(id(&find(&next, "thread/start")), &thread_result(THREAD)), &mut record, t0());

        let b64 = base64::engine::general_purpose::STANDARD.encode(b"%PDF-1.4\ncodex");
        let with_pdf = json!({
            "type": "user",
            "message": { "role": "user", "content": [
                { "type": "text", "text": "read this" },
                { "type": "document", "title": "spec.pdf", "source": { "type": "base64", "media_type": "application/pdf", "data": b64 } },
            ] },
        });
        let input = single(sent(&chat.from_viewer(&with_pdf, &mut record, t0())))["params"]["input"].clone();
        assert_eq!(input.as_array().unwrap().len(), 2);
        assert_eq!(input[0]["text"], "read this");
        let reference = input[1]["text"].as_str().unwrap().to_string();
        let prefix = "[Attached PDF: spec.pdf -> ";
        assert!(reference.starts_with(prefix), "{reference}");
        let saved = &reference[prefix.len()..reference.len() - 1];
        assert!(std::path::Path::new(saved).exists());
        assert_eq!(std::fs::read_to_string(saved).unwrap(), "%PDF-1.4\ncodex");

        let echoed = json!({ "type": "userMessage", "id": "u-pdf", "content": [
            { "type": "text", "text": "read this" },
            { "type": "text", "text": reference },
        ] });
        let echo = chat.from_cli(&item("completed", &echoed.to_string()), &mut record, t0());
        let content = single(kept(&echo))["message"]["content"].clone();
        assert_eq!(content[0]["type"], "text");
        assert_eq!(content[0]["text"], "read this");
        assert_eq!(content[1]["type"], "document");
        assert_eq!(content[1]["title"], "spec.pdf");
        assert_eq!(content[1]["source"]["media_type"], "application/pdf");
    }

    #[test]
    fn a_message_typed_before_the_thread_is_open_waits_for_it() {
        let mut chat = CodexChat::new(r"C:\work", "", "", "", FULL, DEFAULT_SEED_BYTES);
        let mut record = HostRecord::default();
        let hello = single(sent(&chat.start()));
        assert!(chat.from_viewer(&user_says("early"), &mut record, t0()).is_empty());
        let next = sent(&chat.from_cli(&response(id(&hello), "{}"), &mut record, t0()));
        let opened = sent(&chat.from_cli(&response(id(&find(&next, "thread/start")), &thread_result(THREAD)), &mut record, t0()));
        let started_turn = find(&opened, "turn/start");
        assert_eq!(started_turn["params"]["input"][0]["text"], "early");
    }

    #[test]
    fn a_turn_reads_as_the_message_what_was_said_each_call_with_its_result_and_an_end() {
        let (mut chat, mut record) = open();
        chat.from_cli(&turn_started(THREAD, "turn-1"), &mut record, t0());

        let user = chat.from_cli(
            &item(
                "completed",
                r#"{"type":"userMessage","id":"u1","content":[{"type":"text","text":"Fix   the\nretry loop, please, and tell me what was wrong with it afterwards in detail"},{"type":"image","url":"data:image/png;base64,AAAA"}]}"#,
            ),
            &mut record,
            t0(),
        );
        let said = single(kept(&user));
        assert_eq!(said["type"], "user");
        assert_eq!(said["uuid"], "u1");
        assert_eq!(said["isReplay"], true);
        let blocks = &said["message"]["content"];
        assert_eq!(blocks[0]["type"], "text");
        assert_eq!(blocks[1]["type"], "image");
        assert_eq!(blocks[1]["source"]["data"], "");
        assert_eq!(blocks[1]["source"]["omitted"], 26);
        let title = single(frames(&user));
        assert_eq!(title["type"], "title");
        assert_eq!(title["title"], record.title.as_str());
        assert!(record.title.starts_with("Fix the retry loop, please"), "{}", record.title);
        assert!(record.title.encode_utf16().count() <= 60 && record.title.ends_with('…'), "{}", record.title);
        let again = chat.from_cli(&item("completed", r#"{"type":"userMessage","id":"u2","content":[{"type":"text","text":"another"}]}"#), &mut record, t0());
        assert!(frames(&again).is_empty());

        let streamed = single(passed(&chat.from_cli(&item("started", r#"{"type":"agentMessage","id":"m1","text":""}"#), &mut record, t0())));
        assert_eq!(streamed["event"]["type"], "content_block_start");
        assert_eq!(streamed["event"]["content_block"]["type"], "text");
        let delta_note = note("item/agentMessage/delta", &on_thread(r#"{"threadId":"THREAD","itemId":"m1","delta":"Loo"}"#));
        let delta = single(passed(&chat.from_cli(&delta_note, &mut record, t0())));
        assert_eq!(delta["event"]["delta"]["type"], "text_delta");
        assert_eq!(delta["event"]["delta"]["text"], "Loo");
        let whole = single(kept(&chat.from_cli(&item("completed", r#"{"type":"agentMessage","id":"m1","text":"Looking."}"#), &mut record, t0())));
        assert_eq!(whole["type"], "assistant");
        assert_eq!(whole["uuid"], "m1");
        assert_eq!(whole["message"]["content"][0]["text"], "Looking.");
        let thought = single(passed(&chat.from_cli(&item("started", r#"{"type":"reasoning","id":"r1","summary":[],"content":[]}"#), &mut record, t0())));
        assert_eq!(thought["event"]["content_block"]["type"], "thinking");
        let thinking_note = note("item/reasoning/summaryTextDelta", &on_thread(r#"{"threadId":"THREAD","delta":"hm"}"#));
        assert_eq!(single(passed(&chat.from_cli(&thinking_note, &mut record, t0())))["event"]["delta"]["type"], "thinking_delta");
        let thought_done = item("completed", r#"{"type":"reasoning","id":"r1","summary":["hm"],"content":["more"]}"#);
        assert_eq!(single(kept(&chat.from_cli(&thought_done, &mut record, t0())))["message"]["content"][0]["thinking"], "hm\n\nmore");

        let call = single(kept(&chat.from_cli(&item("started", &exec("exec-1", "inProgress", "null", "null")), &mut record, t0())))["message"]["content"][0].clone();
        assert_eq!(call["type"], "tool_use");
        assert_eq!(call["id"], "exec-1");
        assert_eq!(call["name"], "Shell");
        assert_eq!(call["input"]["command"], "echo hi");
        assert_eq!(record.last_tool, "Shell");
        let result = single(kept(&chat.from_cli(&item("completed", &exec("exec-1", "completed", "\"hi\\r\\n\"", "0")), &mut record, t0())))["message"]["content"][0].clone();
        assert_eq!(result["type"], "tool_result");
        assert_eq!(result["tool_use_id"], "exec-1");
        assert_eq!(result["content"], "hi\r\n");
        assert_eq!(result["is_error"], false);
        chat.from_cli(&item("started", &exec("exec-2", "inProgress", "null", "null")), &mut record, t0());
        let nonzero = single(kept(&chat.from_cli(&item("completed", &exec("exec-2", "completed", "\"no\"", "2")), &mut record, t0())));
        assert_eq!(nonzero["message"]["content"][0]["is_error"], true);

        let change_started = item(
            "started",
            r#"{"type":"fileChange","id":"fc1","status":"inProgress","changes":[{"path":"C:\\work\\a.txt","kind":{"type":"add"},"diff":"alpha\nbeta\n"},{"path":"C:\\work\\b.txt","kind":{"type":"update","move_path":null},"diff":"@@ -1 +1 @@\n-old\n+new\n"}]}"#,
        );
        let change = single(kept(&chat.from_cli(&change_started, &mut record, t0())))["message"]["content"][0].clone();
        assert_eq!(change["name"], "Edit");
        assert_eq!(change["input"]["file_path"], r"C:\work\a.txt, C:\work\b.txt");
        assert_eq!(change["input"]["diff"], "+alpha\n+beta\n@@ -1 +1 @@\n-old\n+new");
        let declined = single(kept(&chat.from_cli(&item("completed", r#"{"type":"fileChange","id":"fc1","status":"declined","changes":[]}"#), &mut record, t0())))["message"]["content"][0].clone();
        assert_eq!(declined["is_error"], true);
        assert_eq!(declined["content"], "Declined.");

        let mcp = item(
            "completed",
            r#"{"type":"mcpToolCall","id":"mcp1","server":"docs","tool":"search","status":"completed","arguments":{"q":"retry"},"result":{"content":[{"type":"text","text":"found"}]},"error":null}"#,
        );
        let both = kept(&chat.from_cli(&mcp, &mut record, t0()));
        assert_eq!(types(&both), ["assistant", "user"]);
        assert_eq!(both[0]["message"]["content"][0]["name"], "docs:search");
        assert_eq!(both[0]["message"]["content"][0]["input"]["q"], "retry");
        assert_eq!(both[1]["message"]["content"][0]["content"], "found");

        let later = t0() + chrono::Duration::seconds(5);
        let end = single(kept(&chat.from_cli(&turn_completed(THREAD, "turn-1", "completed"), &mut record, later)));
        assert_eq!(end["type"], "result");
        assert_eq!(end["subtype"], "success");
        assert_eq!(end["is_error"], false);
        assert_eq!((record.agent_status.as_str(), record.last_event.as_str(), record.status_at), ("idle", "Stop", Some(later)));
        assert_eq!(method(&single(sent(&chat.from_viewer(&user_says("next"), &mut record, t0())))), "turn/start");
    }

    #[test]
    fn a_stopped_turn_says_so_and_a_failed_one_says_why() {
        let (mut chat, mut record) = open();
        chat.from_cli(&turn_started(THREAD, "turn-1"), &mut record, t0());
        let stop = single(sent(&chat.from_viewer(&control("interrupt-1", json!({ "subtype": "interrupt" })), &mut record, t0())));
        assert_eq!(method(&stop), "turn/interrupt");
        assert_eq!(stop["params"]["threadId"], THREAD);
        assert_eq!(stop["params"]["turnId"], "turn-1");
        let stopped = kept(&chat.from_cli(&turn_completed(THREAD, "turn-1", "interrupted"), &mut record, t0()));
        assert_eq!(types(&stopped), ["user", "result"]);
        assert!(stopped[0]["message"]["content"].as_str().unwrap().starts_with("[Request interrupted by user"));
        assert_eq!(stopped[1]["subtype"], "error_during_execution");
        assert_eq!(stopped[1]["is_error"], false);
        assert!(sent(&chat.from_viewer(&control("interrupt-2", json!({ "subtype": "interrupt" })), &mut record, t0())).is_empty());

        chat.from_cli(&turn_started(THREAD, "turn-2"), &mut record, t0());
        let error_note = note("error", &on_thread(r#"{"threadId":"THREAD","error":{"message":"stream dropped"},"willRetry":true}"#));
        let error = single(kept(&chat.from_cli(&error_note, &mut record, t0())));
        assert_eq!(error["type"], "system");
        assert_eq!(error["subtype"], "api_error");
        assert_eq!(error["error"]["message"], "stream dropped");
        let failed_note = note(
            "turn/completed",
            &on_thread(r#"{"threadId":"THREAD","turn":{"id":"turn-2","status":"failed","error":{"message":"usage limit reached"}}}"#),
        );
        let failed = single(kept(&chat.from_cli(&failed_note, &mut record, t0())));
        assert_eq!(failed["subtype"], "error");
        assert_eq!(failed["is_error"], true);
        assert_eq!(failed["result"], "usage limit reached");

        let turn = single(sent(&chat.from_viewer(&user_says("again"), &mut record, t0())));
        let refused = single(kept(&chat.from_cli(&failure(id(&turn), "thread is archived"), &mut record, t0())));
        assert_eq!(refused["is_error"], true);
        assert_eq!(refused["result"], "thread is archived");
        assert_eq!(record.agent_status, "idle");
    }

    #[test]
    fn an_approval_goes_to_the_viewers_and_their_answer_goes_back_as_codex_names_it() {
        let (mut chat, mut record) = open_with("", "", "", ASK);
        chat.from_cli(&turn_started(THREAD, "turn-1"), &mut record, t0());
        let ask = |id: i64, method: &str, extra: Value| {
            let mut params = json!({ "threadId": THREAD, "turnId": "turn-1", "itemId": format!("it-{id}") });
            for (k, v) in extra.as_object().unwrap() {
                params[k] = v.clone();
            }
            json!({ "id": id, "method": method, "params": params })
        };
        let answer = |key: &str, body: Value| {
            json!({ "type": "control_response", "response": { "subtype": "success", "request_id": key, "response": body } })
        };
        let raw_sent = |effects: &[ChatEffect]| -> String {
            raw(single(effects.iter().filter(|e| e.kind == ChatEffectKind::ToCli).collect()))
        };

        let shell_ask = ask(
            0,
            "item/commandExecution/requestApproval",
            json!({ "reason": "needs the network", "command": "\"C:\\\\pwsh.exe\" -Command 'npm test'", "commandActions": [{ "type": "unknown", "command": "npm test" }] }),
        );
        let asked = single(kept(&chat.from_cli(&shell_ask, &mut record, t0())));
        let request = &asked["request"];
        assert_eq!(asked["type"], "control_request");
        assert_eq!(asked["request_id"], "cx-0");
        assert_eq!(request["subtype"], "can_use_tool");
        assert_eq!(request["tool_name"], "Shell");
        assert_eq!(request["tool_use_id"], "it-0");
        assert_eq!(request["description"], "needs the network");
        assert_eq!(request["input"]["command"], "npm test");
        let remember = &request["permission_suggestions"][0];
        assert_eq!(remember["type"], "addRules");
        assert_eq!(remember["destination"], "session");
        assert_eq!(remember["rules"][0]["toolName"], "Shell");
        assert_eq!(remember["rules"][0]["ruleContent"], "npm test");
        assert_eq!(
            (record.agent_status.as_str(), record.last_event.as_str(), record.last_tool.as_str()),
            ("waiting", "PermissionRequest", "Shell")
        );

        let allowed = chat.from_viewer(&answer("cx-0", json!({ "behavior": "allow", "updatedInput": {} })), &mut record, t0());
        assert_eq!(raw_sent(&allowed), r#"{"id":0,"result":{"decision":"accept"}}"#);
        let closed = single(kept(&allowed));
        assert_eq!(closed["type"], "control_response");
        assert_eq!(closed["response"]["request_id"], "cx-0");
        assert_eq!(record.agent_status, "busy");
        assert!(chat.from_viewer(&answer("cx-0", json!({ "behavior": "allow" })), &mut record, t0()).is_empty());
        assert!(chat.from_viewer(&answer("cx-99", json!({ "behavior": "allow" })), &mut record, t0()).is_empty());

        let file_ask = ask(1, "item/fileChange/requestApproval", json!({ "reason": null }));
        let file = single(kept(&chat.from_cli(&file_ask, &mut record, t0())))["request"].clone();
        assert_eq!(file["tool_name"], "Edit");
        assert_eq!(file["permission_suggestions"][0]["type"], "setMode");
        assert_eq!(file["permission_suggestions"][0]["mode"], "acceptEdits");
        let always = answer("cx-1", json!({ "behavior": "allow", "updatedPermissions": [{ "type": "setMode" }] }));
        assert_eq!(raw_sent(&chat.from_viewer(&always, &mut record, t0())), r#"{"id":1,"result":{"decision":"acceptForSession"}}"#);
        chat.from_cli(&ask(2, "item/commandExecution/requestApproval", json!({ "command": "rm x" })), &mut record, t0());
        let denied = answer("cx-2", json!({ "behavior": "deny", "message": "no" }));
        assert_eq!(raw_sent(&chat.from_viewer(&denied, &mut record, t0())), r#"{"id":2,"result":{"decision":"decline"}}"#);

        chat.from_cli(&ask(3, "item/commandExecution/requestApproval", json!({ "command": "ls" })), &mut record, t0());
        let resolved = note("serverRequest/resolved", &on_thread(r#"{"threadId":"THREAD","requestId":3}"#));
        let settled = single(kept(&chat.from_cli(&resolved, &mut record, t0())));
        assert_eq!(settled["type"], "control_cancel_request");
        assert_eq!(settled["request_id"], "cx-3");
        assert_eq!(record.agent_status, "busy");
        let resolved_again = note("serverRequest/resolved", &on_thread(r#"{"threadId":"THREAD","requestId":0}"#));
        assert!(chat.from_cli(&resolved_again, &mut record, t0()).is_empty());
        chat.from_cli(&ask(4, "item/commandExecution/requestApproval", json!({ "command": "ls" })), &mut record, t0());
        let ended = kept(&chat.from_cli(&turn_completed(THREAD, "turn-1", "completed"), &mut record, t0()));
        assert_eq!(types(&ended), ["control_cancel_request", "result"]);

        let other = chat.from_cli(
            &j(&on_thread(r#"{"id":"abc","method":"item/tool/requestUserInput","params":{"threadId":"THREAD"}}"#)),
            &mut record,
            t0(),
        );
        let no = single(sent(&other));
        assert_eq!(no["id"], "abc");
        assert_eq!(no["error"]["code"], -32601);
        assert!(no["error"]["message"].as_str().unwrap().contains("item/tool/requestUserInput"));
        assert!(kept(&other).is_empty());
    }

    #[test]
    fn the_model_effort_and_mode_a_viewer_picks_go_with_the_next_turn() {
        let (mut chat, mut record) = open();
        let model = chat.from_viewer(&control("sd-set-1", json!({ "subtype": "set_model", "model": "gpt-6.1-sol" })), &mut record, t0());
        assert_eq!(single(passed(&model))["response"]["subtype"], "success");
        assert_eq!(single(frames(&model))["model"], "gpt-6.1-sol");
        chat.from_viewer(&control("sd-set-2", json!({ "subtype": "apply_flag_settings", "settings": { "effortLevel": "ultra" } })), &mut record, t0());
        chat.from_viewer(&control("sd-set-3", json!({ "subtype": "set_permission_mode", "mode": "default" })), &mut record, t0());
        assert_eq!(
            (record.model.as_str(), record.effort.as_str(), record.permission_mode.as_str()),
            ("gpt-6.1-sol", "ultra", "default")
        );
        let params = single(sent(&chat.from_viewer(&user_says("go"), &mut record, t0())))["params"].clone();
        assert_eq!(params["model"], "gpt-6.1-sol");
        assert_eq!(params["effort"], "ultra");
        assert_eq!(params["approvalPolicy"], "untrusted");

        for body in [json!({ "subtype": "set_permission_mode", "mode": "acceptEdits" }), json!({ "subtype": "set_max_thinking_tokens" })] {
            let refused = chat.from_viewer(&control("sd-set-9", body), &mut record, t0());
            let told = single(passed(&refused));
            assert_eq!(told["response"]["subtype"], "error");
            assert_eq!(told["response"]["request_id"], "sd-set-9");
            assert!(frames(&refused).is_empty());
        }
        assert_eq!(record.permission_mode, "default");
    }

    #[test]
    fn a_resumed_conversation_is_read_back_newest_page_first_and_earlier_turns_on_request() {
        let mut chat = CodexChat::new(r"C:\work", THREAD, "", "", FULL, DEFAULT_SEED_BYTES);
        let mut record = HostRecord::default();
        let hello = single(sent(&chat.start()));
        let next = sent(&chat.from_cli(&response(id(&hello), "{}"), &mut record, t0()));
        let resume = find(&next, "thread/resume");
        assert_eq!(resume["params"]["threadId"], THREAD);
        assert_eq!(resume["params"]["excludeTurns"], true);
        let resumed = thread_result(THREAD).replace("\"preview\":\"\"", "\"preview\":\"what was first asked\"");
        let opened = chat.from_cli(&response(id(&resume), &resumed), &mut record, t0());
        let seed = find(&sent(&opened), "thread/turns/list");
        assert_eq!(seed["params"]["sortDirection"], "desc");
        assert_eq!(seed["params"]["itemsView"], "full");
        assert!(seed["params"].get("cursor").is_none());

        let first_page = page(
            Some("cursor-1"),
            &[
                turn("t3", "completed", &[user_item("u3", "third"), agent_item("a3", "three")]),
                turn("t2", "interrupted", &[user_item("u2", "second")]),
            ],
        );
        let served = chat.from_cli(&response(id(&seed), &first_page), &mut record, t0());
        let reset = reset_seed(&served);
        assert_eq!((reset.session.as_str(), reset.title.as_str(), reset.earlier), (THREAD, "what was first asked", true));
        let lines: Vec<Value> = reset.lines.iter().map(|l| parse(l)).collect();
        let said: Vec<&str> = lines
            .iter()
            .map(|l| {
                let content = &l["message"]["content"];
                content.as_str().unwrap_or_else(|| content[0]["text"].as_str().unwrap())
            })
            .collect();
        assert_eq!(said, ["second", "[Request interrupted by user]", "third", "three"]);
        assert!(lines.iter().all(|l| l["history"] == true));
        assert_eq!(
            (record.session_id.as_str(), record.title.as_str(), record.agent_status.as_str()),
            (THREAD, "what was first asked", "idle")
        );

        let ask = single(sent(&chat.history("h1", "u2", "viewer-a")));
        assert_eq!(ask["params"]["cursor"], "cursor-1");
        let earlier_page = page(None, &[turn("t1", "completed", &[user_item("u1", "first"), agent_item("a1", "one")])]);
        let got = chat.from_cli(&response(id(&ask), &earlier_page), &mut record, t0());
        let reply = single(got.iter().collect());
        assert_eq!((reply.kind, reply.tag.as_str()), (ChatEffectKind::Reply, "viewer-a"));
        let frame = of(reply);
        assert_eq!(frame["type"], "history");
        assert_eq!(frame["request"], "h1");
        assert!(frame["next"].is_null());
        assert_eq!(uuids(&frame), ["u1", "a1"]);
        let none = single(chat.history("h2", "u1", "viewer-a"));
        assert_eq!(none.kind, ChatEffectKind::Reply);
        assert!(of(&none)["lines"].as_array().unwrap().is_empty());

        let walk = single(sent(&chat.history("h3", "a3", "viewer-b")));
        assert!(walk["params"].get("cursor").is_none());
        let found = single(chat.from_cli(&response(id(&walk), &first_page), &mut record, t0()));
        assert_eq!(found.tag, "viewer-b");
        assert_eq!(uuids(&of(&found)), ["u2", "u3"]);
        assert!(of(&found)["next"].is_number());

        let far = single(sent(&chat.history("h4", "a1", "viewer-b")));
        let onward_page = page(Some("cursor-1"), &[turn("t3", "completed", &[user_item("u3", "third")])]);
        let onward = single(sent(&chat.from_cli(&response(id(&far), &onward_page), &mut record, t0())));
        assert_eq!(onward["params"]["cursor"], "cursor-1");
        let last = single(chat.from_cli(&response(id(&onward), &earlier_page), &mut record, t0()));
        assert_eq!(uuids(&of(&last)), ["u1"]);
        let lost = single(sent(&chat.history("h5", "no-such-message", "viewer-b")));
        let only_first = page(None, &[turn("t1", "completed", &[user_item("u1", "first")])]);
        let nothing = single(chat.from_cli(&response(id(&lost), &only_first), &mut record, t0()));
        assert!(of(&nothing)["lines"].as_array().unwrap().is_empty());
    }

    #[test]
    fn more_history_than_the_scrollback_holds_keeps_the_newest_and_says_there_is_more() {
        let mut chat = CodexChat::new(r"C:\work", THREAD, "", "", FULL, 600);
        let mut record = HostRecord::default();
        let hello = single(sent(&chat.start()));
        let next = sent(&chat.from_cli(&response(id(&hello), "{}"), &mut record, t0()));
        let opened = sent(&chat.from_cli(&response(id(&find(&next, "thread/resume")), &thread_result(THREAD)), &mut record, t0()));
        let seed = find(&opened, "thread/turns/list");
        let long = page(
            None,
            &[turn(
                "t1",
                "completed",
                &[user_item("u1", &"a".repeat(400)), agent_item("a1", &"b".repeat(400)), user_item("u2", "short"), agent_item("a2", "tail")],
            )],
        );
        let reset = reset_seed(&chat.from_cli(&response(id(&seed), &long), &mut record, t0()));
        assert!(reset.earlier);
        let kept_ids: Vec<String> = reset.lines.iter().map(|l| parse(l)["uuid"].as_str().unwrap().to_string()).collect();
        assert_eq!(kept_ids, ["u2", "a2"]);
        assert!(reset.lines.iter().map(|l| l.len() + 1).sum::<usize>() <= 600);
    }

    #[test]
    fn the_conversation_it_was_started_on_being_gone_starts_a_new_one_and_says_so() {
        let mut chat = CodexChat::new(r"C:\work", THREAD, "", "", FULL, DEFAULT_SEED_BYTES);
        let mut record = HostRecord::default();
        let hello = single(sent(&chat.start()));
        let next = sent(&chat.from_cli(&response(id(&hello), "{}"), &mut record, t0()));
        let failed = chat.from_cli(&failure(id(&find(&next, "thread/resume")), "no rollout found"), &mut record, t0());
        let start = single(sent(&failed));
        assert_eq!(method(&start), "thread/start");
        assert_eq!(single(kept(&failed))["text"], "Could not resume that conversation: no rollout found A new one was started.");
        chat.from_cli(&response(id(&start), &thread_result(OTHER)), &mut record, t0());
        assert_eq!(record.session_id, OTHER);
    }

    #[test]
    fn conversations_in_the_folder_are_listed_and_moving_to_one_serves_it_without_a_restart() {
        let (mut chat, mut record) = open();
        let list = single(sent(&chat.sessions("s1", "viewer-a")));
        assert_eq!(method(&list), "thread/list");
        assert_eq!(list["params"]["cwd"], r"C:\work");
        assert_eq!(list["params"]["sortKey"], "updated_at");
        assert_eq!(list["params"]["useStateDbOnly"], true);
        let threads = json!({ "data": [
            { "id": THREAD, "name": null, "preview": "the one open here", "updatedAt": 300 },
            { "id": OTHER, "name": "Named thread", "preview": "p", "updatedAt": 200 },
            { "id": THIRD, "name": null, "preview": "first   words\nof it", "updatedAt": 100 },
            { "id": "44444444-4444-4444-8444-444444444444", "name": null, "preview": "", "updatedAt": 50 },
        ] });
        let listed = single(chat.from_cli(&response(id(&list), &threads.to_string()), &mut record, t0()));
        assert_eq!((listed.kind, listed.tag.as_str()), (ChatEffectKind::Reply, "viewer-a"));
        let frame = of(&listed);
        let sessions: Vec<(String, String, i64)> = frame["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| (s["id"].as_str().unwrap().to_string(), s["title"].as_str().unwrap().to_string(), s["at"].as_i64().unwrap()))
            .collect();
        assert_eq!(
            sessions,
            [
                (OTHER.to_string(), "Named thread".to_string(), 200_000),
                (THIRD.to_string(), "first words of it".to_string(), 100_000)
            ]
        );
        assert_eq!(frame["current"], THREAD);

        for (session, why) in [(r"..\elsewhere", "not in this folder"), (THREAD, "the one open here")] {
            let refused = single(chat.resume("r0", session, "viewer-a"));
            assert_eq!(refused.kind, ChatEffectKind::Reply);
            assert!(of(&refused)["error"].as_str().unwrap().contains(why));
        }
        chat.from_viewer(&user_says("busy now"), &mut record, t0());
        assert!(of(&single(chat.resume("r0", OTHER, "viewer-a")))["error"].as_str().unwrap().contains("Stop the current turn first"));
        chat.from_cli(&turn_completed(THREAD, "turn-1", "completed"), &mut record, t0());

        let resume = single(sent(&chat.resume("r1", OTHER, "viewer-a")));
        assert_eq!(method(&resume), "thread/resume");
        assert_eq!(resume["params"]["threadId"], OTHER);
        assert!(of(&single(chat.resume("r2", THIRD, "viewer-b")))["error"].as_str().unwrap().contains("already changing"));
        let other_result = thread_result(OTHER).replace("\"name\":null", "\"name\":\"Named thread\"").replace("gpt-6-astra", "gpt-6-luna");
        let seed = find(&sent(&chat.from_cli(&response(id(&resume), &other_result), &mut record, t0())), "thread/turns/list");
        assert_eq!(record.session_id, THREAD);
        let there = page(None, &[turn("o1", "completed", &[user_item("ou1", "said there"), agent_item("oa1", "answered there")])]);
        let reset = reset_seed(&chat.from_cli(&response(id(&seed), &there), &mut record, t0()));
        assert_eq!((reset.session.as_str(), reset.title.as_str(), reset.earlier, reset.lines.len()), (OTHER, "Named thread", false, 2));
        assert_eq!(
            (record.session_id.as_str(), record.title.as_str(), record.model.as_str()),
            (OTHER, "Named thread", "gpt-6-luna")
        );

        assert!(chat.from_cli(&item("completed", &agent_item("late", "from the old one")), &mut record, t0()).is_empty());
        assert_eq!(single(sent(&chat.from_viewer(&user_says("here now"), &mut record, t0())))["params"]["threadId"], OTHER);

        chat.from_cli(&turn_completed(OTHER, "t", "completed"), &mut record, t0());
        let bad = single(sent(&chat.resume("r3", THIRD, "viewer-b")));
        let told = single(chat.from_cli(&failure(id(&bad), "thread not found"), &mut record, t0()));
        assert_eq!((told.kind, told.tag.as_str()), (ChatEffectKind::Reply, "viewer-b"));
        assert_eq!(of(&told)["error"], "Could not resume that conversation: thread not found");
        assert_eq!(record.session_id, OTHER);
        assert_eq!(method(&single(sent(&chat.resume("r4", THREAD, "viewer-b")))), "thread/resume");
    }

    #[test]
    fn codex_reloads_skills_via_skills_list_and_reports_the_diff() {
        let (mut chat, mut record) = open();
        let request = single(sent(&chat.commands("c1", "viewer-a")));
        assert_eq!(method(&request), "skills/list");
        assert_eq!(request["params"]["forceReload"], true);

        let skills = r#"{"data":[{"cwd":"C:\\work","skills":[{"name":"deploy","shortDescription":"Deploy app","enabled":true},{"name":"hidden","description":"Off","enabled":false}]}]}"#;
        let replied = chat.from_cli(&response(id(&request), skills), &mut record, t0());
        let catalog = single(frames(&replied));
        assert_eq!(catalog["reload"], true);
        let names: Vec<&str> = catalog["commands"].as_array().unwrap().iter().map(|c| c["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["review", "compact", "deploy"]);

        let reply = single(replies(&replied));
        let frame = of(reply);
        assert_eq!(reply.tag, "viewer-a");
        assert_eq!(frame["type"], "commands");
        assert_eq!(frame["request"], "c1");
        assert_eq!(frame["ok"], true);
        assert_eq!(frame["count"], 1);
        assert_eq!(frame["added"], json!(["deploy"]));
    }

    #[test]
    fn a_rename_is_codexs_own_request_and_no_turn() {
        let (mut chat, mut record) = open();
        let asked = chat.rename("n1", "ship the thing", "viewer-a", &mut record);
        assert_eq!(asked.len(), 1);
        let set = single(sent(&asked));
        assert_eq!(method(&set), "thread/name/set");
        assert_eq!(set["params"]["threadId"], THREAD);
        assert_eq!(set["params"]["name"], "ship the thing");
        assert_eq!(record.title, "");

        let answered = chat.from_cli(&response(id(&set), "{}"), &mut record, t0());
        assert!(sent(&answered).is_empty());
        assert!(kept(&answered).is_empty());
        let title = single(frames(&answered));
        assert_eq!(title["type"], "title");
        assert_eq!(title["title"], "ship the thing");
        let reply = single(replies(&answered));
        assert_eq!(reply.tag, "viewer-a");
        assert_eq!(raw(reply), r#"{"type":"renamed","request":"n1","ok":true,"name":"ship the thing"}"#);
        assert_eq!(record.title, "ship the thing");
        assert_ne!(record.agent_status, "busy");

        let turn = chat.from_viewer(&user_says("what is left to do"), &mut record, t0());
        assert_eq!(method(&single(sent(&turn))), "turn/start");
        assert!(frames(&chat.from_cli(&item("completed", &user_item("u1", "what is left to do")), &mut record, t0())).is_empty());
        assert_eq!(record.title, "ship the thing");
        let renamed = note("thread/name/updated", &on_thread(r#"{"threadId":"THREAD","threadName":"ship the thing"}"#));
        assert!(chat.from_cli(&renamed, &mut record, t0()).is_empty());
        assert_eq!(record.title, "ship the thing");
    }

    #[test]
    fn a_rename_answered_after_the_chat_moved_on_does_not_name_the_conversation_it_moved_to() {
        let (mut chat, mut record) = open();
        let set = single(sent(&chat.rename("n1", "for the one left", "viewer-a", &mut record)));
        let resume = single(sent(&chat.resume("r1", OTHER, "viewer-a")));
        let other_result = thread_result(OTHER).replace("\"name\":null", "\"name\":\"Named thread\"");
        let seed = find(&sent(&chat.from_cli(&response(id(&resume), &other_result), &mut record, t0())), "thread/turns/list");
        let there = page(None, &[turn("o1", "completed", &[user_item("ou1", "said there"), agent_item("oa1", "answered there")])]);
        chat.from_cli(&response(id(&seed), &there), &mut record, t0());
        assert_eq!((record.session_id.as_str(), record.title.as_str()), (OTHER, "Named thread"));

        let late = single(chat.from_cli(&response(id(&set), "{}"), &mut record, t0()));
        assert_eq!(late.tag, "viewer-a");
        assert_eq!(raw(&late), r#"{"type":"renamed","request":"n1","ok":true,"name":"for the one left"}"#);
        assert_eq!(record.title, "Named thread");
    }

    #[test]
    fn a_rename_codex_refuses_is_told_to_the_viewer_that_asked_and_one_before_any_thread_goes_nowhere() {
        let (mut chat, mut record) = open();
        let set = single(sent(&chat.rename("n1", "taken", "viewer-a", &mut record)));
        let refused = single(chat.from_cli(&failure(id(&set), "thread name must not be empty"), &mut record, t0()));
        assert_eq!((refused.kind, refused.tag.as_str()), (ChatEffectKind::Reply, "viewer-a"));
        assert_eq!(raw(&refused), r#"{"type":"renamed","request":"n1","ok":false,"error":"thread name must not be empty"}"#);
        assert_eq!(record.title, "");

        let mut early = CodexChat::new(r"C:\work", "", "", "", FULL, DEFAULT_SEED_BYTES);
        let none = single(early.rename("n2", "too soon", "viewer-b", &mut HostRecord::default()));
        assert_eq!((none.kind, none.tag.as_str()), (ChatEffectKind::Reply, "viewer-b"));
        assert_eq!(raw(&none), r#"{"type":"renamed","request":"n2","ok":false,"error":"There is no conversation to name yet."}"#);
    }

    #[test]
    fn an_initial_title_on_a_new_thread_sets_codex_thread_name_and_survives_initial_prompt() {
        let mut chat = CodexChat::new(r"C:\work", "", "", "", FULL, DEFAULT_SEED_BYTES).with_initial_title("  Codex\nRefactor  ");
        let mut record = HostRecord { title: "Codex Refactor".into(), ..Default::default() };
        let hello = single(sent(&chat.start()));
        chat.from_viewer(&j(r#"{"type":"user","message":{"role":"user","content":"Audit the whole repo"}}"#), &mut record, t0());
        let next = sent(&chat.from_cli(&response(id(&hello), "{}"), &mut record, t0()));
        let started = sent(&chat.from_cli(&response(id(&find(&next, "thread/start")), &thread_result(THREAD)), &mut record, t0()));

        let set_pos = started.iter().position(|m| method(m) == "thread/name/set").expect("thread/name/set sent");
        let turn_pos = started.iter().position(|m| method(m) == "turn/start").expect("turn/start sent");
        assert!(set_pos < turn_pos, "thread/name/set should precede turn/start");
        assert_eq!(started[set_pos]["params"]["threadId"], THREAD);
        assert_eq!(started[set_pos]["params"]["name"], "Codex Refactor");
        assert_eq!(record.title, "Codex Refactor");

        // Completing the initial userMessage must not overwrite the explicit title.
        assert!(frames(&chat.from_cli(&item("completed", &user_item("u1", "Audit the whole repo")), &mut record, t0())).is_empty());
        assert_eq!(record.title, "Codex Refactor");

        // A newer rename arriving while initial_name is still in flight must not be reverted when initial_name answers.
        let newer = note("thread/name/updated", &on_thread(r#"{"threadId":"THREAD","threadName":"Newer Name"}"#));
        chat.from_cli(&newer, &mut record, t0());
        assert_eq!(record.title, "Newer Name");
        assert!(chat.from_cli(&response(id(&started[set_pos]), "{}"), &mut record, t0()).is_empty());
        assert_eq!(record.title, "Newer Name");

        // Resuming an existing thread ignores with_initial_title and does not call thread/name/set.
        let mut resumed = CodexChat::new(r"C:\work", THREAD, "", "", FULL, DEFAULT_SEED_BYTES).with_initial_title("Carried Preview");
        let mut r_rec = HostRecord::default();
        let h2 = single(sent(&resumed.start()));
        let n2 = sent(&resumed.from_cli(&response(id(&h2), "{}"), &mut r_rec, t0()));
        let r_out = sent(&resumed.from_cli(&response(id(&find(&n2, "thread/resume")), &thread_result(THREAD)), &mut r_rec, t0()));
        assert!(!r_out.iter().any(|m| method(m) == "thread/name/set"));
    }

    #[test]
    fn a_name_given_to_the_thread_becomes_the_title_and_what_is_not_an_object_is_let_go() {
        let (mut chat, mut record) = open();
        let named_note = note("thread/name/updated", &on_thread(r#"{"threadId":"THREAD","threadName":"Retry fix"}"#));
        let named = chat.from_cli(&named_note, &mut record, t0());
        assert_eq!(record.title, "Retry fix");
        assert_eq!(of(&single(named))["title"], "Retry fix");
        assert!(frames(&chat.from_cli(&item("completed", &user_item("u9", "something else")), &mut record, t0())).is_empty());
        let odd_cli = [
            "[]".to_string(),
            "7".to_string(),
            r#"{"method":"turn/started"}"#.to_string(),
            r#"{"method":"item/completed","params":[]}"#.to_string(),
            r#"{"id":999,"result":{}}"#.to_string(),
            on_thread(r#"{"method":"turn/completed","params":{"threadId":"THREAD","turn":null}}"#),
        ];
        for odd in &odd_cli {
            chat.from_cli(&j(odd), &mut record, t0());
        }
        let odd_viewer = [
            r#"{"type":"user"}"#,
            r#"{"type":"user","message":7}"#,
            r#"{"type":"control_response","response":5}"#,
            r#"{"type":"control_request","request":[]}"#,
            "{}",
        ];
        for odd in odd_viewer {
            let effects = chat.from_viewer(&j(odd), &mut record, t0());
            assert!(effects.iter().all(|e| e.kind != ChatEffectKind::ToCli || of(e)["method"] == "turn/start"), "{odd}");
        }
    }

    #[test]
    fn goal_tracker_loads_on_thread_open_and_resumes_pauses_and_clears_via_codex_rpcs() {
        let mut chat = CodexChat::new(r"C:\work", "", "", "", FULL, DEFAULT_SEED_BYTES);
        let mut record = HostRecord::default();
        let hello = single(sent(&chat.start()));
        let next = sent(&chat.from_cli(&response(id(&hello), "{}"), &mut record, t0()));
        let opened = sent(&chat.from_cli(&response(id(&find(&next, "thread/start")), &thread_result(THREAD)), &mut record, t0()));

        let goal_get = find(&opened, "thread/goal/get");
        assert_eq!(goal_get["params"]["threadId"], THREAD);
        let paused = on_thread(
            r#"{"goal":{"threadId":"THREAD","objective":"Ship Axe-Fx parity","status":"paused","tokenBudget":50000000,"tokensUsed":48436545,"timeUsedSeconds":366186,"createdAt":100,"updatedAt":200}}"#,
        );
        let loaded = chat.from_cli(&response(id(&goal_get), &paused), &mut record, t0());
        let frame_effect = single(loaded.iter().filter(|e| e.kind == ChatEffectKind::Frame).collect());
        let frame = of(frame_effect);
        assert_eq!(frame["type"], "goal");
        assert_eq!(frame["goal"]["objective"], "Ship Axe-Fx parity");
        assert_eq!(frame["goal"]["status"], "paused");
        assert_eq!(frame["goal"]["tokenBudget"], 50_000_000);
        assert_eq!(frame["goal"]["tokensUsed"], 48_436_545);
        assert_eq!(raw(frame_effect), chat.goal_frame());

        let resume_ask = chat.from_viewer(&control("sd-set-g1", json!({ "subtype": "set_goal", "status": "active" })), &mut record, t0());
        let set_request = single(sent(&resume_ask));
        assert_eq!(method(&set_request), "thread/goal/set");
        let params = &set_request["params"];
        assert_eq!(params["threadId"], THREAD);
        assert_eq!(params["objective"], "Ship Axe-Fx parity");
        assert_eq!(params["status"], "active");
        assert_eq!(params["tokenBudget"], 50_000_000);
        assert_eq!(params["origin"], "user");

        let active = paused.replace("\"paused\"", "\"active\"").replace("\"updatedAt\":200", "\"updatedAt\":201");
        let set_done = chat.from_cli(&response(id(&set_request), &active), &mut record, t0());
        assert_eq!(single(frames(&set_done))["goal"]["status"], "active");
        assert_eq!(single(passed(&set_done))["response"]["subtype"], "success");

        let pushed_note = note(
            "thread/goal/updated",
            &on_thread(
                r#"{"threadId":"THREAD","turnId":"t1","goal":{"threadId":"THREAD","objective":"Ship Axe-Fx parity","status":"complete","tokenBudget":null,"tokensUsed":49000000,"timeUsedSeconds":370000,"createdAt":100,"updatedAt":202}}"#,
            ),
        );
        let pushed = chat.from_cli(&pushed_note, &mut record, t0());
        assert_eq!(single(frames(&pushed))["goal"]["status"], "complete");

        let clear_ask = chat.from_viewer(&control("sd-set-g2", json!({ "subtype": "clear_goal" })), &mut record, t0());
        let clear_request = single(sent(&clear_ask));
        assert_eq!(method(&clear_request), "thread/goal/clear");
        assert_eq!(clear_request["params"]["threadId"], THREAD);
        assert_eq!(clear_request["params"]["origin"], "user");
        let cleared = chat.from_cli(&response(id(&clear_request), r#"{"cleared":true}"#), &mut record, t0());
        assert!(single(frames(&cleared))["goal"].is_null());
    }

    #[test]
    fn plan_updates_and_streaming_plan_deltas_forward_into_the_chat_stream() {
        let (mut chat, mut record) = open();
        let delta_note = note("item/plan/delta", &on_thread(r###"{"threadId":"THREAD","turnId":"t1","itemId":"p1","delta":"## Plan"}"###));
        let live = single(passed(&chat.from_cli(&delta_note, &mut record, t0())));
        assert_eq!(live["event"]["delta"]["type"], "text_delta");
        assert_eq!(live["event"]["delta"]["text"], "## Plan");

        let plan_note = note(
            "turn/plan/updated",
            &on_thread(
                r#"{"threadId":"THREAD","turnId":"t1","explanation":"Two steps left","plan":[{"step":"Inspect schema","status":"completed"},{"step":"Wire handler","status":"inProgress"},{"step":"Run tests","status":"pending"}]}"#,
            ),
        );
        let line = single(kept(&chat.from_cli(&plan_note, &mut record, t0())));
        assert_eq!(line["type"], "system");
        assert_eq!(line["subtype"], "plan_steps");
        assert_eq!(line["explanation"], "Two steps left");
        assert_eq!(
            line["steps"],
            json!([
                { "title": "Inspect schema", "status": "done" },
                { "title": "Wire handler", "status": "in_progress" },
                { "title": "Run tests", "status": "pending" },
            ])
        );
    }

    #[test]
    fn live_tool_deltas_turn_diff_token_usage_and_rate_limits_update_stream_and_state_frames() {
        let (mut chat, mut record) = open();

        let cmd_note = note("item/commandExecution/outputDelta", &on_thread(r#"{"threadId":"THREAD","turnId":"t1","itemId":"c1","delta":"building...\n"}"#));
        let live_cmd = single(passed(&chat.from_cli(&cmd_note, &mut record, t0())));
        assert_eq!(live_cmd["type"], "system");
        assert_eq!(live_cmd["subtype"], "tool_output_delta");
        assert_eq!(live_cmd["tool_use_id"], "c1");
        assert_eq!(live_cmd["delta"], "building...\n");

        let file_note = note("item/fileChange/outputDelta", &on_thread(r#"{"threadId":"THREAD","turnId":"t1","itemId":"f1","delta":"patched a.cs\n"}"#));
        assert_eq!(single(passed(&chat.from_cli(&file_note, &mut record, t0())))["tool_use_id"], "f1");

        let mcp_note = note("item/mcpToolCall/progress", &on_thread(r#"{"threadId":"THREAD","turnId":"t1","itemId":"m1","message":"Indexing 3/10"}"#));
        let live_mcp = single(passed(&chat.from_cli(&mcp_note, &mut record, t0())));
        assert_eq!(live_mcp["subtype"], "tool_progress");
        assert_eq!(live_mcp["tool_use_id"], "m1");
        assert_eq!(live_mcp["message"], "Indexing 3/10");

        let diff_note = note("turn/diff/updated", &on_thread(r#"{"threadId":"THREAD","turnId":"t1","diff":"diff --git a/a.cs b/a.cs\n+new line\n-old line"}"#));
        let diff_frame = single(frames(&chat.from_cli(&diff_note, &mut record, t0())));
        assert_eq!(diff_frame["type"], "turn_diff");
        assert!(diff_frame["diff"].as_str().unwrap().contains("+new line"));

        let usage_note = note(
            "thread/tokenUsage/updated",
            &on_thread(
                r#"{"threadId":"THREAD","turnId":"t1","tokenUsage":{"total":{"totalTokens":85000,"inputTokens":70000,"cachedInputTokens":50000,"cacheWriteInputTokens":0,"outputTokens":15000,"reasoningOutputTokens":4000},"last":{"totalTokens":44000,"inputTokens":42000,"cachedInputTokens":30000,"cacheWriteInputTokens":0,"outputTokens":2000,"reasoningOutputTokens":500},"modelContextWindow":200000}}"#,
            ),
        );
        let usage_fx = chat.from_cli(&usage_note, &mut record, t0());
        assert_eq!((record.context_tokens, record.context_window), (42_000, 200_000));
        let usage = single(frames(&usage_fx));
        assert_eq!(usage["type"], "usage");
        assert_eq!(usage["contextTokens"], 42_000);
        assert_eq!(usage["contextWindow"], 200_000);
        assert_eq!(usage["totalTokens"], 85_000);

        let limits_note = note(
            "account/rateLimits/updated",
            r#"{"rateLimits":{"limitId":"codex","limitName":"Codex","primary":{"usedPercent":78,"windowDurationMins":300,"resetsAt":1800000000},"secondary":{"usedPercent":35,"windowDurationMins":10080,"resetsAt":1800500000}}}"#,
        );
        let limits = single(frames(&chat.from_cli(&limits_note, &mut record, t0())));
        assert_eq!(limits["type"], "rate_limits");
        assert_eq!(limits["primary"]["usedPercent"].as_i64(), Some(78));
        assert_eq!(chat.state_frames().len(), 3);

        let next_turn = chat.from_cli(&turn_started(THREAD, "t2"), &mut record, t0());
        let cleared = single(frames(&next_turn));
        assert_eq!(cleared["type"], "turn_diff");
        assert_eq!(cleared["diff"], "");
        assert_eq!(chat.state_frames().len(), 2);
    }

    #[test]
    fn plan_mode_slash_review_compact_guardian_reviews_and_server_queue_work() {
        let (mut chat, mut record) = open_with("", "gpt-6-astra", "high", FULL);

        let set_plan = chat.from_viewer(&control("sd-set-p1", json!({ "subtype": "set_permission_mode", "mode": "plan" })), &mut record, t0());
        assert_eq!(record.permission_mode, "plan");
        assert_eq!(single(passed(&set_plan))["response"]["subtype"], "success");
        let turn_request = single(sent(&chat.from_viewer(&user_says("design it"), &mut record, t0())));
        let params = &turn_request["params"];
        assert_eq!(params["approvalPolicy"], "untrusted");
        assert_eq!(params["collaborationMode"]["mode"], "plan");
        assert_eq!(params["collaborationMode"]["settings"]["reasoning_effort"], "high");
        chat.from_cli(&response(id(&turn_request), r#"{"turn":{"id":"t1"}}"#), &mut record, t0());
        chat.from_cli(&turn_completed(THREAD, "t1", "completed"), &mut record, t0());

        let compact = single(sent(&chat.from_viewer(&user_says("/compact"), &mut record, t0())));
        assert_eq!(method(&compact), "thread/compact/start");
        assert_eq!(compact["params"]["threadId"], THREAD);
        let compacted = chat.from_cli(&note("thread/compacted", &on_thread(r#"{"threadId":"THREAD","turnId":"t1"}"#)), &mut record, t0());
        assert_eq!(single(kept(&compacted))["subtype"], "compact_boundary");

        let review = single(sent(&chat.from_viewer(&user_says("/review base main"), &mut record, t0())));
        assert_eq!(method(&review), "review/start");
        assert_eq!(review["params"]["target"]["type"], "baseBranch");
        assert_eq!(review["params"]["target"]["branch"], "main");

        let review_started = note(
            "item/autoApprovalReview/started",
            &on_thread(r#"{"threadId":"THREAD","turnId":"t2","reviewId":"rev-1","targetItemId":"cmd-1"}"#),
        );
        let reviewing = single(passed(&chat.from_cli(&review_started, &mut record, t0())));
        assert_eq!(reviewing["subtype"], "tool_progress");
        assert_eq!(reviewing["tool_use_id"], "cmd-1");
        assert_eq!(reviewing["message"], "Guardian reviewing…");

        let review_denied = note(
            "item/autoApprovalReview/completed",
            &on_thread(
                r#"{"threadId":"THREAD","turnId":"t2","reviewId":"rev-1","targetItemId":"cmd-1","review":{"status":"denied","riskLevel":"high","rationale":"Modifies system files"}}"#,
            ),
        );
        let denied = single(kept(&chat.from_cli(&review_denied, &mut record, t0())));
        assert_eq!(denied["subtype"], "guardian_denied");
        assert_eq!(denied["tool_use_id"], "cmd-1");
        assert_eq!(denied["review_id"], "rev-1");
        assert_eq!(denied["risk_level"], "high");

        let approve = single(sent(&chat.from_viewer(&control("sd-set-g9", json!({ "subtype": "approve_guardian", "reviewId": "rev-1" })), &mut record, t0())));
        assert_eq!(method(&approve), "thread/approveGuardianDeniedAction");
        assert_eq!(approve["params"]["threadId"], THREAD);
        assert_eq!(approve["params"]["reviewId"], "rev-1");
        let approved = single(kept(&chat.from_cli(&response(id(&approve), "{}"), &mut record, t0())));
        assert_eq!(approved["subtype"], "guardian_approved");
        assert_eq!(approved["review_id"], "rev-1");

        let queue_note = note("thread/queue/changed", &on_thread(r#"{"threadId":"THREAD","queuedSubmissions":[{"id":"q1"},{"id":"q2"}]}"#));
        let queue = single(frames(&chat.from_cli(&queue_note, &mut record, t0())));
        assert_eq!(queue["type"], "queue");
        assert_eq!(queue["count"], 2);
    }

    #[test]
    fn codex_mcp_status_reload_and_mcp_elicitation_round_trip_cleanly() {
        let (mut chat, mut record) = open();

        let reload = single(sent(&chat.mcp("m1", &json!({ "type": "mcp", "request": "m1", "action": "reload" }), "v1")));
        assert_eq!(method(&reload), "config/mcpServer/reload");
        let list = single(sent(&chat.from_cli(&response(id(&reload), "{}"), &mut record, t0())));
        assert_eq!(method(&list), "mcpServerStatus/list");
        let status = r#"{"data":[{"name":"linear","authStatus":"loggedIn","tools":{"list_issues":{"description":"List issues"}}}]}"#;
        let listed = chat.from_cli(&response(id(&list), status), &mut record, t0());
        let reply = single(replies(&listed));
        let frame = of(reply);
        assert_eq!(reply.tag, "v1");
        assert_eq!(frame["type"], "mcp");
        assert_eq!(frame["request"], "m1");
        assert_eq!(frame["ok"], true);
        assert_eq!(frame["agent"], "Codex");
        assert_eq!(frame["servers"][0]["name"], "linear");

        let elicit = r#"{"id":99,"method":"mcpServer/elicitation/request","params":{"serverName":"deploy","message":"Choose target","requestedSchema":{"type":"object","properties":{"env":{"type":"string","title":"Environment","enum":["beta","prod"]}}}}}"#;
        let card = single(kept(&chat.from_cli(&j(elicit), &mut record, t0())));
        assert_eq!(card["type"], "control_request");
        assert_eq!(card["request"]["tool_name"], "AskUserQuestion");
        let request_id = card["request_id"].as_str().unwrap().to_string();
        assert_eq!(record.agent_status, "waiting");

        let answer = json!({ "type": "control_response", "response": { "subtype": "success", "request_id": request_id, "response": {
            "behavior": "allow", "updatedInput": { "answers": { "Environment": "prod" }, "elicit": { "env": "prod" } },
        } } });
        let to_cli = single(sent(&chat.from_viewer(&answer, &mut record, t0())));
        assert_eq!(to_cli["id"], 99);
        assert_eq!(to_cli["result"]["action"], "accept");
        assert_eq!(to_cli["result"]["content"]["env"], "prod");
    }

    #[test]
    fn codex_fork_and_rewind_branch_and_revert_threads_with_turn_ids_on_user_messages() {
        let (mut chat, mut record) = open();

        let user_note = note(
            "item/completed",
            &on_thread(r#"{"threadId":"THREAD","turnId":"turn-7","item":{"type":"userMessage","id":"u7","content":[{"type":"text","text":"hello"}]}}"#),
        );
        assert_eq!(single(kept(&chat.from_cli(&user_note, &mut record, t0())))["turn_id"], "turn-7");

        let fork = single(sent(&chat.fork("f1", "u7", "turn-7", "v1")));
        assert_eq!(method(&fork), "thread/fork");
        assert_eq!(fork["params"]["threadId"], THREAD);
        assert_eq!(fork["params"]["lastTurnId"], "turn-7");
        assert_eq!(fork["params"]["excludeTurns"], true);
        let forked = chat.from_cli(&response(id(&fork), &thread_result(OTHER)), &mut record, t0());
        let fork_reply = of(single(replies(&forked)));
        assert_eq!(fork_reply["type"], "forked");
        assert_eq!(fork_reply["request"], "f1");
        assert_eq!(fork_reply["ok"], true);
        assert_eq!(fork_reply["session"], OTHER);
        assert_eq!(chat.thread(), OTHER);
        let seed = find(&sent(&forked), "thread/turns/list");
        chat.from_cli(&response(id(&seed), &page(None, &[])), &mut record, t0());

        let dry = single(chat.rewind("rw1", "u7", "turn-7", true, "v1"));
        assert_eq!(of(&dry)["dryRun"], true);
        let revert = single(sent(&chat.rewind("rw2", "u7", "turn-7", false, "v1")));
        assert_eq!(method(&revert), "thread/revert");
        assert_eq!(revert["params"]["threadId"], OTHER);
        assert_eq!(revert["params"]["beforeTurnId"], "turn-7");
        let reverted = chat.from_cli(&response(id(&revert), "{}"), &mut record, t0());
        assert!(sent(&reverted).iter().any(|m| m["method"] == "thread/turns/list"));
        assert_eq!(of(single(replies(&reverted)))["ok"], true);
    }
}
