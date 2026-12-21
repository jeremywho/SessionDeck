//! Stream-json chat state machine for `claude -p` hosts, ported from `Host/ChatStream.cs`.
//!
//! Reads the CLI's outbound lines for what the host record needs (status, model, session name),
//! decides which lines a later viewer still needs, and builds the host's own control requests.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use serde_json::{Map, Value, json};

pub use crate::chat_frames::{CHAT_KIND as KIND, CHAT_REVISION as REVISION, history_frame, host_line, live_frame};
use crate::spec::HostRecord;

pub const PROTOCOL_FLAGS: &str = "-p --input-format stream-json --output-format stream-json --verbose --include-partial-messages --replay-user-messages --permission-prompt-tool stdio";

pub const INITIALIZE_ID: &str = "sd-initialize";
pub const SETTINGS_ID: &str = "sd-settings";
pub const SET_PREFIX: &str = "sd-set-";
pub const RENAME_PREFIX: &str = "sd-rename-";
pub const RELOAD_PREFIX: &str = "sd-reload-";
pub const MCP_PREFIX: &str = "sd-mcp-";
pub const REWIND_PREFIX: &str = "sd-rewind-";
pub const TASK_CONTROL_PREFIX: &str = "sd-task-";
pub const CWD_PREFIX: &str = "sd-cwd-";
pub const BTW_PREFIX: &str = "sd-btw-";

const SUBAGENT_TEXT_KEPT: usize = 1500;
const DESCRIPTION_LONGEST: usize = 240;
const AGENT_TASKS: [&str; 4] = ["local_agent", "remote_agent", "in_process_teammate", "local_workflow"];
const DOTNET_UNIX_EPOCH_TICKS: i64 = 621_355_968_000_000_000;

/// The CLI's answer to one of the host's prefixed control requests. `error` is empty on success,
/// and `answer` is the inner `response` object then (`Value::Null` when absent or refused).
#[derive(Clone, Debug, PartialEq)]
pub struct ControlAnswer {
    pub id: String,
    pub error: String,
    pub answer: Value,
}

/// What [`ChatStream::apply`] changed, and whether to ask the CLI for its settings again.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ChatStreamChange {
    pub record: bool,
    pub catalog: bool,
    pub settings: bool,
    pub tasks: bool,
    pub refresh: bool,
}

#[derive(Clone, Debug)]
struct ModelEntry {
    value: String,
    resolved: String,
    name: String,
    description: String,
    efforts: Vec<String>,
}

#[derive(Clone, Debug)]
struct CommandEntry {
    name: String,
    description: String,
    hint: String,
}

#[derive(Clone, Debug, Default)]
pub struct ChatStream {
    open_requests: HashSet<String>,
    agents_running: usize,
    models: Vec<ModelEntry>,
    commands: Vec<CommandEntry>,
    introduced: bool,
    catalog: String,
    tasks_frame: String,
    mode: String,
    model: String,
    effort: String,
    mode_outside_plan: String,
}

impl ChatStream {
    pub fn new() -> Self {
        Self::default()
    }

    /// The CLI was started again on another conversation; the settings stay, since the host puts them back.
    pub fn new_conversation(&mut self) {
        self.open_requests.clear();
        self.tasks_frame.clear();
    }

    pub fn introduces(root: &Value) -> bool {
        introduces(root)
    }

    pub fn answers_the_host(root: &Value) -> bool {
        answers_the_host(root)
    }

    pub fn decline(root: &Value) -> Option<String> {
        decline(root)
    }

    pub fn for_ring(line: &[u8]) -> Vec<u8> {
        for_ring(line)
    }

    pub fn input_lines(data: &str) -> Vec<String> {
        input_lines(data)
    }

    pub fn signature(record: &HostRecord) -> String {
        signature(record)
    }

    /// Kept for a viewer that attaches later, or only passed to the viewers attached now. Ask before [`Self::apply`].
    pub fn durable(&self, root: &Value) -> bool {
        match text(root, "type") {
            "stream_event" | "keep_alive" => false,
            "system" => !matches!(
                text(root, "subtype"),
                "init"
                    | "status"
                    | "thinking_tokens"
                    | "hook_started"
                    | "hook_progress"
                    | "hook_response"
                    | "session_title_changed"
                    | "commands_changed"
                    | "background_tasks_changed"
                    | "per_turn_effort_changed"
            ),
            "control_response" => {
                root.get("response").is_some_and(|response| self.open_requests.contains(text(response, "request_id")))
            }
            _ => true,
        }
    }

    /// Folds one outbound line into the record and into what this knows of the session's lists and settings.
    pub fn apply(&mut self, root: &Value, record: &mut HostRecord, now: DateTime<Utc>) -> ChatStreamChange {
        let before = signature(record);
        let catalog_before = self.catalog.clone();
        let settings_before = self.settings_frame();
        let tasks_before = self.tasks_frame.clone();
        let mut refresh = false;
        match text(root, "type") {
            "system" => self.apply_system(root, record, now),
            "user" => {
                if is_true(root, "isReplay") && !is_local_command_output(root) {
                    record.last_event = "UserPromptSubmit".to_string();
                    status(record, "busy", now);
                }
            }
            "assistant" => {
                if !root.get("parent_tool_use_id").is_some_and(Value::is_string) {
                    if let Some(tool) = tool_name(root).filter(|t| !t.is_empty()) {
                        record.last_tool = tool.to_string();
                    }
                    if self.open_requests.is_empty() {
                        status(record, "busy", now);
                    }
                }
            }
            "control_request" => {
                if let Some(request) = root.get("request") {
                    let subtype = text(request, "subtype");
                    if subtype == "can_use_tool" || subtype == "elicitation" {
                        self.open_requests.insert(text(root, "request_id").to_string());
                        let asked = if subtype == "elicitation" {
                            match text(request, "mcp_server_name") {
                                "" => "MCP".to_string(),
                                server => format!("MCP:{server}"),
                            }
                        } else {
                            text(request, "tool_name").to_string()
                        };
                        if !asked.is_empty() {
                            record.last_tool = asked;
                        }
                        record.last_event = "PermissionRequest".to_string();
                        status(record, "waiting", now);
                    }
                }
            }
            "control_response" => {
                if let Some(response) = root.get("response") {
                    refresh = self.apply_response(response, record, now);
                }
            }
            "control_cancel_request" => {
                if self.open_requests.remove(text(root, "request_id")) && self.open_requests.is_empty() {
                    status(record, "busy", now);
                }
            }
            "result" => {
                self.open_requests.clear();
                record.last_event = "Stop".to_string();
                let over = self.turn_over();
                status(record, over, now);
                refresh = true;
            }
            _ => {}
        }
        record.permission_mode = self.mode.clone();
        record.effort = self.effort.clone();
        ChatStreamChange {
            record: signature(record) != before,
            catalog: self.catalog != catalog_before,
            settings: self.settings_frame() != settings_before,
            tasks: self.tasks_frame != tasks_before,
            refresh,
        }
    }

    fn apply_system(&mut self, root: &Value, record: &mut HostRecord, now: DateTime<Utc>) {
        match text(root, "subtype") {
            "init" => {
                let session = text(root, "session_id");
                if !session.is_empty() {
                    record.session_id = session.to_string();
                }
                let model = text(root, "model");
                if !model.is_empty() {
                    record.model = model.to_string();
                    self.model = model.to_string();
                }
                let mode = text(root, "permissionMode");
                if !mode.is_empty() {
                    self.set_mode(mode);
                }
                status(record, "busy", now);
            }
            "session_title_changed" => {
                let named = text(root, "title");
                if !named.is_empty() {
                    record.title = named.to_string();
                }
            }
            "commands_changed" => {
                if let Some(pushed) = root.get("commands").filter(|c| c.is_array()) {
                    self.update_commands(pushed);
                }
            }
            "background_tasks_changed" => {
                self.agents_running = 0;
                let mut visible = Vec::new();
                if let Some(tasks) = root.get("tasks").and_then(Value::as_array) {
                    for task in tasks {
                        if task.get("ambient") == Some(&Value::Bool(true)) {
                            continue;
                        }
                        let task_type = text(task, "task_type");
                        if AGENT_TASKS.contains(&task_type) {
                            self.agents_running += 1;
                        }
                        let tid = text(task, "task_id");
                        if tid.is_empty() {
                            continue;
                        }
                        let start_time = task.get("start_time").and_then(Value::as_i64).unwrap_or(0);
                        visible.push(json!({
                            "id": tid,
                            "type": task_type,
                            "subagent": text(task, "subagent_type"),
                            "description": text(task, "description"),
                            "startTime": start_time,
                            "canOutput": matches!(task_type, "local_bash" | "monitor" | "shell"),
                        }));
                    }
                }
                self.tasks_frame = json!({ "type": "bg_tasks", "tasks": visible }).to_string();
                if record.agent_status == "idle" || record.agent_status == "scheduled" {
                    let over = self.turn_over();
                    status(record, over, now);
                }
            }
            _ => {}
        }
    }

    /// Returns whether the host should ask the CLI for its settings again.
    fn apply_response(&mut self, response: &Value, record: &mut HostRecord, now: DateTime<Utc>) -> bool {
        let id = text(response, "request_id");
        if self.open_requests.remove(id) {
            if let Some(next) = response.get("response").map(mode_in).filter(|m| !m.is_empty()) {
                self.set_mode(&next);
            }
            if self.open_requests.is_empty() {
                status(record, "busy", now);
            }
            return false;
        }
        if text(response, "subtype") != "success" {
            return false;
        }
        let answer = response.get("response").unwrap_or(&Value::Null);
        if id == INITIALIZE_ID {
            self.introduced_by(answer);
        } else if id == SETTINGS_ID {
            self.in_force(answer, record);
        } else if id.starts_with(SET_PREFIX) {
            let set = text(answer, "mode");
            if !set.is_empty() {
                self.set_mode(set);
            }
            return true;
        }
        false
    }

    fn turn_over(&self) -> &'static str {
        if self.agents_running > 0 { "scheduled" } else { "idle" }
    }

    /// The CLI's answer to `initialize`: the models and commands it offers, cut to what a picker and a menu show.
    fn introduced_by(&mut self, answer: &Value) {
        self.agents_running = 0;
        self.tasks_frame.clear();
        if !answer.is_object() {
            return;
        }
        self.introduced = true;
        let mode = text(answer, "current_permission_mode");
        if !mode.is_empty() {
            self.set_mode(mode);
        }
        self.models.clear();
        if let Some(models) = answer.get("models").and_then(Value::as_array) {
            for m in models {
                if text(m, "value").is_empty() {
                    continue;
                }
                let efforts = m
                    .get("supportedEffortLevels")
                    .and_then(Value::as_array)
                    .map(|levels| levels.iter().filter_map(Value::as_str).map(str::to_string).collect())
                    .unwrap_or_default();
                self.models.push(ModelEntry {
                    value: text(m, "value").to_string(),
                    resolved: text(m, "resolvedModel").to_string(),
                    name: text(m, "displayName").to_string(),
                    description: text(m, "description").to_string(),
                    efforts,
                });
            }
        }
        self.commands.clear();
        if let Some(commands) = answer.get("commands").filter(|c| c.is_array()) {
            self.parse_commands(commands);
        }
        self.rebuild_catalog();
    }

    pub fn command_descriptions(&self) -> HashMap<String, String> {
        self.commands.iter().map(|c| (c.name.clone(), c.description.clone())).collect()
    }

    pub fn update_commands(&mut self, cmds: &Value) -> bool {
        if !cmds.is_array() {
            return false;
        }
        let before = self.catalog.clone();
        self.commands.clear();
        self.parse_commands(cmds);
        if self.introduced {
            self.rebuild_catalog();
        }
        self.catalog != before
    }

    fn parse_commands(&mut self, commands: &Value) {
        let Some(list) = commands.as_array() else {
            return;
        };
        for c in list {
            let name = text(c, "name");
            if name.is_empty() || name.starts_with("__") {
                continue;
            }
            let mut description = text(c, "description").to_string();
            if utf16_len(&description) > DESCRIPTION_LONGEST {
                description = format!("{}…", utf16_prefix(&description, DESCRIPTION_LONGEST - 1));
            }
            self.commands.push(CommandEntry {
                name: name.to_string(),
                description,
                hint: text(c, "argumentHint").to_string(),
            });
        }
    }

    fn rebuild_catalog(&mut self) {
        let models: Vec<Value> = self
            .models
            .iter()
            .map(|m| {
                json!({
                    "value": m.value,
                    "resolved": m.resolved,
                    "name": m.name,
                    "description": m.description,
                    "efforts": m.efforts,
                })
            })
            .collect();
        let commands: Vec<Value> = self
            .commands
            .iter()
            .map(|c| json!({ "name": c.name, "description": c.description, "hint": c.hint }))
            .collect();
        self.catalog = json!({
            "type": "catalog",
            "reload": true,
            "mcp": true,
            "rewind": true,
            "bgTasks": true,
            "cd": true,
            "btw": true,
            "models": models,
            "commands": commands,
        })
        .to_string();
    }

    /// The CLI's answer to `get_settings`: the model and effort in force now.
    fn in_force(&mut self, answer: &Value, record: &mut HostRecord) {
        let Some(applied) = answer.as_object().and_then(|_| answer.get("applied")) else {
            return;
        };
        let model = text(applied, "model");
        if !model.is_empty() {
            record.model = model.to_string();
            self.model = model.to_string();
        }
        self.effort = text(applied, "effort").to_string();
    }

    /// Empty until the CLI has introduced itself.
    pub fn catalog_frame(&self) -> String {
        self.catalog.clone()
    }

    /// Empty until the CLI has reported its background tasks.
    pub fn tasks_frame(&self) -> String {
        self.tasks_frame.clone()
    }

    /// `resume` is the mode the session was in before plan mode: what approving a plan goes back to by default.
    pub fn settings_frame(&self) -> String {
        json!({
            "type": "settings",
            "mode": self.mode,
            "model": self.model,
            "effort": self.effort,
            "resume": self.mode_outside_plan,
        })
        .to_string()
    }

    fn set_mode(&mut self, mode: &str) {
        self.mode = mode.to_string();
        if mode != "plan" {
            self.mode_outside_plan = mode.to_string();
        }
    }
}

/// The CLI's answer to one of the host's own questions: tens of kilobytes no viewer reads.
pub fn answers_the_host(root: &Value) -> bool {
    text(root, "type") == "control_response"
        && root.get("response").is_some_and(|r| matches!(text(r, "request_id"), INITIALIZE_ID | SETTINGS_ID))
}

/// The CLI's successful answer to `initialize`: the sign that it came up on the session it was started on.
pub fn introduces(root: &Value) -> bool {
    text(root, "type") == "control_response"
        && root
            .get("response")
            .is_some_and(|r| text(r, "request_id") == INITIALIZE_ID && text(r, "subtype") == "success")
}

/// The host declines every control request but a permission request, because an unanswered one stalls the turn.
pub fn decline(root: &Value) -> Option<String> {
    if text(root, "type") != "control_request" {
        return None;
    }
    let request = root.get("request")?;
    let subtype = text(request, "subtype");
    if subtype == "can_use_tool" || subtype == "elicitation" {
        return None;
    }
    Some(
        json!({
            "type": "control_response",
            "response": {
                "subtype": "error",
                "request_id": text(root, "request_id"),
                "error": format!("Session Deck does not handle {subtype} requests"),
            },
        })
        .to_string(),
    )
}

fn control_line(id: &str, request: Value) -> String {
    json!({ "type": "control_request", "request_id": id, "request": request }).to_string()
}

pub fn initialize_line() -> String {
    control_line(INITIALIZE_ID, json!({ "subtype": "initialize" }))
}

pub fn settings_line() -> String {
    control_line(SETTINGS_ID, json!({ "subtype": "get_settings" }))
}

/// Puts a restarted session back in its mode and effort, named like a viewer's change so the answers read the same.
pub fn restore_lines(mode: &str, effort: &str) -> Vec<String> {
    let mut lines = Vec::new();
    if !mode.is_empty() {
        lines.push(control_line(
            &format!("{SET_PREFIX}restore-mode"),
            json!({ "subtype": "set_permission_mode", "mode": mode }),
        ));
    }
    if !effort.is_empty() {
        lines.push(control_line(
            &format!("{SET_PREFIX}restore-effort"),
            json!({ "subtype": "apply_flag_settings", "settings": { "effortLevel": effort } }),
        ));
    }
    lines
}

/// One person's message, as the CLI reads it from its input.
pub fn user_line(text: &str) -> String {
    json!({
        "type": "user",
        "message": { "role": "user", "content": text },
        "parent_tool_use_id": null,
        "session_id": "",
    })
    .to_string()
}

/// The CLI's `rename_session`; naming the session makes a CLI that has moved on refuse.
pub fn rename_line(id: &str, title: &str, session: &str) -> String {
    let mut request = Map::new();
    request.insert("subtype".into(), "rename_session".into());
    request.insert("title".into(), title.into());
    request.insert("source".into(), "host".into());
    if !session.is_empty() {
        request.insert("session_id".into(), session.into());
    }
    control_line(id, Value::Object(request))
}

pub fn reload_plugins_line(id: &str) -> String {
    control_line(id, json!({ "subtype": "reload_plugins" }))
}

pub fn mcp_status_line(id: &str) -> String {
    control_line(id, json!({ "subtype": "mcp_status" }))
}

pub fn mcp_toggle_line(id: &str, server_name: &str, enabled: bool) -> String {
    control_line(id, json!({ "subtype": "mcp_toggle", "serverName": server_name, "enabled": enabled }))
}

pub fn mcp_reconnect_line(id: &str, server_name: &str) -> String {
    control_line(id, json!({ "subtype": "mcp_reconnect", "serverName": server_name }))
}

pub fn rewind_files_line(id: &str, user_message_id: &str, dry_run: bool) -> String {
    control_line(
        id,
        json!({ "subtype": "rewind_files", "user_message_id": user_message_id, "dry_run": dry_run }),
    )
}

pub fn stop_task_line(id: &str, task_id: &str) -> String {
    control_line(id, json!({ "subtype": "stop_task", "task_id": task_id }))
}

pub fn background_tasks_line(id: &str, tool_use_id: &str) -> String {
    let mut request = Map::new();
    request.insert("subtype".into(), "background_tasks".into());
    if !tool_use_id.is_empty() {
        request.insert("tool_use_id".into(), tool_use_id.into());
    }
    control_line(id, Value::Object(request))
}

pub fn get_task_output_line(id: &str, task_id: &str) -> String {
    control_line(id, json!({ "subtype": "get_task_output", "task_id": task_id }))
}

pub fn set_cwd_line(id: &str, path: &str) -> String {
    control_line(id, json!({ "subtype": "set_cwd", "path": path, "trust_accepted": true }))
}

/// An ephemeral `/btw` question; `history` is earlier question/response pairs of this side thread.
pub fn side_question_line(id: &str, question: &str, history: &[(String, String)]) -> String {
    let mut request = Map::new();
    request.insert("subtype".into(), "side_question".into());
    request.insert("question".into(), question.into());
    request.insert("can_read".into(), true.into());
    if !history.is_empty() {
        let pairs: Vec<Value> = history.iter().map(|(q, r)| json!({ "question": q, "response": r })).collect();
        request.insert("history".into(), Value::Array(pairs));
    }
    control_line(id, Value::Object(request))
}

fn prefix_answer(root: &Value, prefix: &str, fallback_error: &str) -> Option<ControlAnswer> {
    if text(root, "type") != "control_response" {
        return None;
    }
    let response = root.get("response")?;
    let id = text(response, "request_id");
    if !id.starts_with(prefix) {
        return None;
    }
    let (error, answer) = if text(response, "subtype") != "success" {
        let why = text(response, "error");
        (if why.is_empty() { fallback_error } else { why }.to_string(), Value::Null)
    } else {
        (String::new(), response.get("response").cloned().unwrap_or(Value::Null))
    };
    Some(ControlAnswer { id: id.to_string(), error, answer })
}

pub fn rename_answer(root: &Value) -> Option<ControlAnswer> {
    prefix_answer(root, RENAME_PREFIX, "The session was not renamed.")
}

pub fn reload_answer(root: &Value) -> Option<ControlAnswer> {
    prefix_answer(root, RELOAD_PREFIX, "The skills were not reloaded.")
}

pub fn mcp_answer(root: &Value) -> Option<ControlAnswer> {
    prefix_answer(root, MCP_PREFIX, "MCP request failed.")
}

pub fn rewind_answer(root: &Value) -> Option<ControlAnswer> {
    prefix_answer(root, REWIND_PREFIX, "Could not rewind files.")
}

pub fn task_control_answer(root: &Value) -> Option<ControlAnswer> {
    prefix_answer(root, TASK_CONTROL_PREFIX, "Task request failed.")
}

pub fn cwd_answer(root: &Value) -> Option<ControlAnswer> {
    prefix_answer(root, CWD_PREFIX, "Could not change directory.")
}

pub fn btw_answer(root: &Value) -> Option<ControlAnswer> {
    prefix_answer(root, BTW_PREFIX, "Side question failed.")
}

/// The CLI's `mcp_status` answer as the pane's `mcp` frame.
pub fn claude_mcp_frame(request: &str, answer: &Value) -> Vec<u8> {
    let list = match answer {
        Value::Object(_) => answer
            .get("mcpServers")
            .filter(|s| s.is_array())
            .or_else(|| answer.get("servers").filter(|s| s.is_array())),
        Value::Array(_) => Some(answer),
        _ => None,
    };
    let mut servers = Vec::new();
    for s in list.and_then(Value::as_array).into_iter().flatten() {
        let name = text(s, "name");
        if name.is_empty() {
            continue;
        }
        let status = text(s, "status");
        let disabled = status.eq_ignore_ascii_case("disabled");
        let needs_auth = status.eq_ignore_ascii_case("needs-auth") || status.eq_ignore_ascii_case("needs_auth");
        let connected = status.eq_ignore_ascii_case("connected");
        let mut transport = "stdio";
        let mut url = "";
        let mut command = "";
        let scope = match text(s, "scope") {
            "" => "session",
            scope => scope,
        };
        if let Some(cfg) = s.get("config").filter(|c| c.is_object()) {
            let kind = text(cfg, "type");
            if !kind.is_empty() {
                transport = kind;
            }
            url = text(cfg, "url");
            command = text(cfg, "command");
            if !url.is_empty() && kind.is_empty() {
                transport = "http";
            }
        }
        let tools: Vec<Value> = s
            .get("tools")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|t| {
                let tool = t.as_str().unwrap_or_else(|| text(t, "name"));
                (!tool.is_empty()).then(|| json!({ "name": tool, "description": text(t, "description") }))
            })
            .collect();
        servers.push(json!({
            "name": name,
            "scope": scope,
            "transport": transport,
            "url": url,
            "command": command,
            "disabled": disabled,
            "needsAuth": needs_auth,
            "connected": connected,
            "status": status,
            "error": text(s, "error"),
            "editable": false,
            "canToggle": true,
            "canReconnect": true,
            "tools": tools,
        }));
    }
    serde_json::to_vec(&json!({
        "type": "mcp",
        "request": request,
        "ok": true,
        "agent": "Claude",
        "live": true,
        "canToggle": true,
        "canReconnect": true,
        "servers": servers,
    }))
    .unwrap_or_default()
}

/// What a viewer sent, as whole lines the CLI can read: anything that is not a JSON object is dropped.
pub fn input_lines(data: &str) -> Vec<String> {
    data.split('\n')
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .filter(|line| serde_json::from_str::<Value>(line).is_ok_and(|v| v.is_object()))
        .map(str::to_string)
        .collect()
}

/// The record fields whose change makes the host write it, with `status_at` in .NET ticks as the C# host wrote it.
pub fn signature(r: &HostRecord) -> String {
    let ticks = r.status_at.map(dotnet_ticks).map(|t| t.to_string()).unwrap_or_default();
    format!(
        "{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}",
        r.agent_status,
        ticks,
        r.session_id,
        r.model,
        r.title,
        r.last_tool,
        r.last_event,
        r.permission_mode,
        r.effort,
        r.context_tokens,
        r.context_window
    )
}

fn dotnet_ticks(at: DateTime<Utc>) -> i64 {
    at.timestamp() * 10_000_000 + i64::from(at.timestamp_subsec_nanos() / 100) + DOTNET_UNIX_EPOCH_TICKS
}

/// The line without the bytes of any image or document in it; returned unchanged when there are none.
pub fn without_image_data(line: &[u8]) -> Vec<u8> {
    if !contains(line, br#""base64""#) {
        return line.to_vec();
    }
    let Some(mut root) = parse_json(line) else {
        return line.to_vec();
    };
    if !strip(&mut root) {
        return line.to_vec();
    }
    serde_json::to_vec(&root).unwrap_or_else(|_| line.to_vec())
}

/// The line as the scrollback keeps it: no image bytes, no structured tool-result copy, and a
/// subagent's reads and writes cut to their beginning. Returned unchanged when nothing applies.
pub fn for_ring(line: &[u8]) -> Vec<u8> {
    let sub = contains(line, br#""parent_tool_use_id":""#);
    if !sub
        && !contains(line, br#""base64""#)
        && !contains(line, br#""tool_use_result""#)
        && !contains(line, br#""tool_result_meta""#)
    {
        return line.to_vec();
    }
    let Some(mut root) = parse_json(line) else {
        return line.to_vec();
    };
    let Some(top) = root.as_object_mut() else {
        return line.to_vec();
    };
    let mut changed = top.shift_remove("tool_use_result").is_some();
    changed |= top.shift_remove("tool_result_meta").is_some();
    changed |= strip(&mut root);
    if let Some(top) = root.as_object_mut() {
        changed |= cut_subagent_work(top);
    }
    if changed { serde_json::to_vec(&root).unwrap_or_else(|_| line.to_vec()) } else { line.to_vec() }
}

fn cut_subagent_work(top: &mut Map<String, Value>) -> bool {
    if top.get("parent_tool_use_id").and_then(Value::as_str).is_none_or(str::is_empty) {
        return false;
    }
    let Some(blocks) = top
        .get_mut("message")
        .and_then(Value::as_object_mut)
        .and_then(|m| m.get_mut("content"))
        .and_then(Value::as_array_mut)
    else {
        return false;
    };
    let mut changed = false;
    for block in blocks.iter_mut().filter_map(Value::as_object_mut) {
        if let Some(shorter) = block.get("content").filter(|c| !c.is_null()).and_then(cut) {
            block.insert("content".into(), Value::String(shorter));
            changed = true;
        }
        if let Some(input) = block.get_mut("input").and_then(Value::as_object_mut) {
            for value in input.values_mut() {
                if let Some(long) = value.as_str().filter(|t| utf16_len(t) > SUBAGENT_TEXT_KEPT) {
                    *value = Value::String(format!("{}…", utf16_prefix(long, SUBAGENT_TEXT_KEPT)));
                    changed = true;
                }
            }
        }
    }
    changed
}

/// A tool result as its first stretch of text, or `None` when it is already a short string.
fn cut(result: &Value) -> Option<String> {
    let text = match result {
        Value::String(plain) => {
            if utf16_len(plain) <= SUBAGENT_TEXT_KEPT {
                return None;
            }
            plain.clone()
        }
        Value::Array(parts) => parts
            .iter()
            .filter(|p| p.is_object())
            .map(|p| p.get("text").and_then(Value::as_str).unwrap_or(""))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => return None,
    };
    if utf16_len(&text) <= SUBAGENT_TEXT_KEPT {
        Some(text)
    } else {
        Some(format!("{}…", utf16_prefix(&text, SUBAGENT_TEXT_KEPT)))
    }
}

fn strip(node: &mut Value) -> bool {
    match node {
        Value::Array(items) => items.iter_mut().fold(false, |changed, item| strip(item) | changed),
        Value::Object(obj) => {
            if matches!(obj.get("type").and_then(Value::as_str), Some("image" | "document"))
                && let Some(source) = obj.get_mut("source").and_then(Value::as_object_mut)
                && let Some(omitted) = source.get("data").and_then(Value::as_str).filter(|d| !d.is_empty()).map(utf16_len)
            {
                source.insert("omitted".into(), omitted.into());
                source.insert("data".into(), "".into());
                return true;
            }
            obj.values_mut().fold(false, |changed, value| strip(value) | changed)
        }
        _ => false,
    }
}

/// A transcript line in the shape of a history line a viewer reads.
pub fn history_line(transcript_line: &str) -> Option<Vec<u8>> {
    crate::chat_transcript::line(transcript_line.as_bytes(), -1)
}

fn status(record: &mut HostRecord, value: &str, now: DateTime<Utc>) {
    if record.agent_status == value {
        return;
    }
    record.agent_status = value.to_string();
    record.status_at = Some(now);
}

fn is_local_command_output(user_line: &Value) -> bool {
    user_line
        .get("message")
        .and_then(|m| m.get("content"))
        .and_then(Value::as_str)
        .is_some_and(|c| c.trim_start().starts_with("<local-command-"))
}

/// The mode an answer to a permission request switches the session to, if it names one.
fn mode_in(answer: &Value) -> String {
    let mut mode = "";
    for update in answer.get("updatedPermissions").and_then(Value::as_array).into_iter().flatten() {
        if text(update, "type") == "setMode" {
            let named = text(update, "mode");
            if !named.is_empty() {
                mode = named;
            }
        }
    }
    mode.to_string()
}

fn tool_name(assistant_line: &Value) -> Option<&str> {
    let content = assistant_line.get("message")?.get("content")?.as_array()?;
    let mut name = None;
    for block in content {
        if text(block, "type") == "tool_use" {
            name = Some(text(block, "name"));
        }
    }
    name
}

pub(crate) fn text<'a>(value: &'a Value, name: &str) -> &'a str {
    value.get(name).and_then(Value::as_str).unwrap_or("")
}

pub(crate) fn is_true(value: &Value, name: &str) -> bool {
    value.get(name) == Some(&Value::Bool(true))
}

/// Parses JSON, retrying once with lone UTF-16 surrogate escapes (`\ud83d` with no pair) made
/// U+FFFD: valid JSON that serde_json refuses, and that JavaScript writes for a string cut mid-pair.
pub(crate) fn parse_json(bytes: &[u8]) -> Option<Value> {
    lenient(bytes, |b| serde_json::from_slice(b).ok())
}

pub(crate) fn lenient<T>(bytes: &[u8], parse: impl Fn(&[u8]) -> Option<T>) -> Option<T> {
    parse(bytes).or_else(|| without_lone_surrogates(bytes).and_then(|fixed| parse(&fixed)))
}

/// The bytes with every unpaired `\uD800`-`\uDFFF` escape replaced by `\ufffd`, or `None` when there is none.
fn without_lone_surrogates(bytes: &[u8]) -> Option<Vec<u8>> {
    let unit = |at: usize| {
        let digits = bytes.get(at..at + 4)?;
        u16::from_str_radix(std::str::from_utf8(digits).ok()?, 16).ok()
    };
    let escape_at = |at: usize| bytes.get(at..at + 2) == Some(br"\u".as_slice());
    let mut out = Vec::with_capacity(bytes.len());
    let mut changed = false;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'\\' {
            out.push(bytes[i]);
            i += 1;
            continue;
        }
        let Some(code) = escape_at(i).then(|| unit(i + 2)).flatten() else {
            let end = (i + 2).min(bytes.len());
            out.extend_from_slice(&bytes[i..end]);
            i = end;
            continue;
        };
        let paired = (0xD800..=0xDBFF).contains(&code)
            && escape_at(i + 6)
            && unit(i + 8).is_some_and(|low| (0xDC00..=0xDFFF).contains(&low));
        if paired {
            out.extend_from_slice(&bytes[i..i + 12]);
            i += 12;
        } else if (0xD800..=0xDFFF).contains(&code) {
            out.extend_from_slice(br"\ufffd");
            changed = true;
            i += 6;
        } else {
            out.extend_from_slice(&bytes[i..i + 6]);
            i += 6;
        }
    }
    changed.then_some(out)
}

pub(crate) fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|w| w == needle)
}

/// Length in UTF-16 code units, the unit C# string lengths count in.
pub(crate) fn utf16_len(s: &str) -> usize {
    s.chars().map(char::len_utf16).sum()
}

/// The longest prefix of `s` that is at most `units` UTF-16 code units and ends on a char boundary.
pub(crate) fn utf16_prefix(s: &str, units: usize) -> &str {
    let mut used = 0usize;
    for (at, c) in s.char_indices() {
        used += c.len_utf16();
        if used > units {
            return &s[..at];
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Duration, TimeZone};

    fn t0() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 11, 12, 12, 0, 0).unwrap()
    }

    fn line(json: &str) -> Value {
        serde_json::from_str(json).unwrap()
    }

    fn bytes_line(b: &[u8]) -> Value {
        serde_json::from_slice(b).unwrap()
    }

    fn history(path: &std::path::Path, budget: usize) -> Vec<Vec<u8>> {
        crate::chat_transcript::before(path, i64::MAX, budget, usize::MAX).lines
    }

    const INIT: &str = r#"{"type":"system","subtype":"init","session_id":"live-1","model":"claude-haiku-5-5","permissionMode":"default"}"#;
    const ECHO: &str = "{\"type\":\"user\",\"isReplay\":true,\"message\":{\"role\":\"user\",\"content\":\"  fix the\\tflaky   test in the gateway and then tell me what was wrong with it  \\nsecond line\"}}";
    const TOOL_USE: &str = r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"t1","name":"Write","input":{}}]}}"#;
    const RESULT: &str = r#"{"type":"result","subtype":"success","is_error":false}"#;

    fn ask(id: &str) -> Value {
        line(&r#"{"type":"control_request","request_id":"ID","request":{"subtype":"can_use_tool","tool_name":"Bash","input":{},"tool_use_id":"t-ID"}}"#.replace("ID", id))
    }

    fn answer(id: &str) -> Value {
        line(&r#"{"type":"control_response","response":{"subtype":"success","request_id":"ID","response":{"behavior":"allow","updatedInput":{}}}}"#.replace("ID", id))
    }

    fn rec(status: &str) -> HostRecord {
        HostRecord { agent_status: status.to_string(), ..HostRecord::default() }
    }

    #[test]
    fn a_turn_reads_as_busy_then_idle_and_names_the_session_and_the_model() {
        let mut record = HostRecord { agent_status: "idle".into(), status_at: Some(t0()), ..HostRecord::default() };
        let mut chat = ChatStream::new();
        let s = Duration::seconds;

        assert!(chat.apply(&line(INIT), &mut record, t0() + s(1)).record);
        assert_eq!(
            ("busy", "live-1", "claude-haiku-5-5"),
            (record.agent_status.as_str(), record.session_id.as_str(), record.model.as_str())
        );
        assert_eq!(Some(t0() + s(1)), record.status_at);

        assert!(chat.apply(&line(ECHO), &mut record, t0() + s(2)).record);
        assert_eq!(("UserPromptSubmit", ""), (record.last_event.as_str(), record.title.as_str()));
        assert_eq!(Some(t0() + s(1)), record.status_at);

        assert!(chat.apply(&line(TOOL_USE), &mut record, t0() + s(3)).record);
        assert_eq!("Write", record.last_tool);
        assert!(!chat.apply(&line(TOOL_USE), &mut record, t0() + s(4)).record);

        assert!(chat.apply(&line(RESULT), &mut record, t0() + s(5)).record);
        assert_eq!(("idle", "Stop"), (record.agent_status.as_str(), record.last_event.as_str()));
        assert_eq!(Some(t0() + s(5)), record.status_at);
    }

    #[test]
    fn the_tab_takes_the_name_the_cli_gives_the_session() {
        let mut record = HostRecord { title: "billing".into(), ..HostRecord::default() };
        let mut chat = ChatStream::new();
        assert!(
            chat.apply(&line(r#"{"type":"system","subtype":"session_title_changed","title":"billing rework"}"#), &mut record, t0())
                .record
        );
        assert_eq!("billing rework", record.title);
        assert!(
            !chat.apply(&line(r#"{"type":"system","subtype":"session_title_changed","title":""}"#), &mut record, t0()).record
        );
        assert_eq!("billing rework", record.title);
    }

    #[test]
    fn the_session_waits_while_any_permission_request_is_open() {
        let mut record = rec("busy");
        let mut chat = ChatStream::new();
        chat.apply(&ask("r1"), &mut record, t0());
        chat.apply(&ask("r2"), &mut record, t0());
        assert_eq!(
            ("waiting", "Bash", "PermissionRequest"),
            (record.agent_status.as_str(), record.last_tool.as_str(), record.last_event.as_str())
        );

        chat.apply(&answer("r1"), &mut record, t0());
        assert_eq!("waiting", record.agent_status);
        chat.apply(&line(TOOL_USE), &mut record, t0());
        assert_eq!("waiting", record.agent_status);

        chat.apply(&line(r#"{"type":"control_cancel_request","request_id":"r2"}"#), &mut record, t0());
        assert_eq!("busy", record.agent_status);

        chat.apply(&ask("r3"), &mut record, t0());
        chat.apply(&line(RESULT), &mut record, t0());
        assert_eq!("idle", record.agent_status);
        chat.apply(&line(INIT), &mut record, t0());
        assert_eq!("busy", record.agent_status);
    }

    #[test]
    fn an_answer_to_something_else_changes_nothing() {
        let mut record = rec("idle");
        assert!(!ChatStream::new().apply(&answer("interrupt-1"), &mut record, t0()).record);
        assert_eq!("idle", record.agent_status);
    }

    #[test]
    fn only_the_conversation_itself_is_kept_for_a_later_viewer() {
        let cases: &[(&str, bool)] = &[
            (r#"{"type":"stream_event","event":{"type":"content_block_delta"}}"#, false),
            (r#"{"type":"keep_alive"}"#, false),
            (INIT, false),
            (r#"{"type":"system","subtype":"status","status":"requesting"}"#, false),
            (r#"{"type":"system","subtype":"hook_response","hook_event":"SessionStart"}"#, false),
            (r#"{"type":"system","subtype":"session_title_changed","title":"x"}"#, false),
            (r#"{"type":"system","subtype":"compact_boundary"}"#, true),
            (ECHO, true),
            (TOOL_USE, true),
            (RESULT, true),
            (r#"{"type":"control_request","request_id":"r1","request":{"subtype":"can_use_tool"}}"#, true),
            (r#"{"type":"something_new"}"#, true),
            (r#"{"type":"system","subtype":"task_started","tool_use_id":"t1","description":"Count files"}"#, true),
            (r#"{"type":"system","subtype":"task_progress","tool_use_id":"t1","description":"Reading a.js"}"#, true),
            (r#"{"type":"system","subtype":"task_notification","tool_use_id":"t1","status":"completed"}"#, true),
            (r#"{"type":"control_response","response":{"subtype":"success","request_id":"sd-set-1","response":{"mode":"plan"}}}"#, false),
        ];
        for (json, kept) in cases {
            assert_eq!(*kept, ChatStream::new().durable(&line(json)), "{json}");
        }
    }

    #[test]
    fn an_answer_is_part_of_the_conversation_only_when_it_settles_a_permission_request() {
        let mut chat = ChatStream::new();
        let mut record = rec("busy");
        assert!(!chat.durable(&answer("r1")));
        chat.apply(&ask("r1"), &mut record, t0());
        assert!(chat.durable(&answer("r1")));
        chat.apply(&answer("r1"), &mut record, t0());
        assert!(!chat.durable(&answer("r1")));
    }

    const INTRODUCTION: &str = r#"
        {"type":"control_response","response":{"subtype":"success","request_id":"sd-initialize","response":{
          "current_permission_mode":"bypassPermissions","account":{"email":"someone@example.com"},
          "models":[
            {"value":"default","resolvedModel":"claude-opus-5-5","displayName":"Default (recommended)","description":"Use the default model","supportedEffortLevels":["low","medium","high"],"supportsFastMode":true},
            {"value":"haiku","resolvedModel":"claude-haiku-5-5","displayName":"Haiku","description":"Fast","supportedEffortLevels":[]},
            {"displayName":"no value"}],
          "commands":[
            {"name":"compact","description":"Clear history but keep a summary","argumentHint":"<optional instructions>","builtin":true},
            {"name":"__remote-workflow","description":"internal","argumentHint":""},
            {"name":"council","description":"LONG","argumentHint":""}]}}}
        "#;

    fn names(list: &Value, key: &str) -> Vec<String> {
        list.as_array().unwrap().iter().map(|v| v[key].as_str().unwrap().to_string()).collect()
    }

    #[test]
    fn the_cli_introduces_itself_once_and_viewers_get_its_models_and_commands_cut_to_what_they_show() {
        let mut chat = ChatStream::new();
        let mut record = HostRecord::default();
        assert_eq!("", chat.catalog_frame());
        let introduction = line(&INTRODUCTION.replace("LONG", &"x".repeat(400)));
        assert!(ChatStream::answers_the_host(&introduction));
        assert!(ChatStream::introduces(&introduction));
        assert!(!introduces(&line(
            r#"{"type":"result","subtype":"error_during_execution","is_error":true,"errors":["No conversation found with session ID: x"]}"#
        )));
        assert!(!introduces(&line(
            r#"{"type":"control_response","response":{"subtype":"error","request_id":"sd-initialize","error":"no"}}"#
        )));
        assert!(!introduces(&line(
            r#"{"type":"control_response","response":{"subtype":"success","request_id":"sd-settings","response":{}}}"#
        )));
        assert!(!chat.durable(&introduction));
        let change = chat.apply(&introduction, &mut record, t0());
        assert_eq!((true, true, true, false), (change.record, change.catalog, change.settings, change.refresh));
        assert_eq!("bypassPermissions", record.permission_mode);

        let catalog = line(&chat.catalog_frame());
        assert_eq!("catalog", catalog["type"]);
        let models = &catalog["models"];
        assert_eq!(vec!["default", "haiku"], names(models, "value"));
        assert_eq!(
            ("claude-opus-5-5", "Default (recommended)", "Use the default model"),
            (
                models[0]["resolved"].as_str().unwrap(),
                models[0]["name"].as_str().unwrap(),
                models[0]["description"].as_str().unwrap()
            )
        );
        assert_eq!(json!(["low", "medium", "high"]), models[0]["efforts"]);
        assert!(models[0].get("supportsFastMode").is_none());
        let commands = &catalog["commands"];
        assert_eq!(vec!["compact", "council"], names(commands, "name"));
        assert_eq!("<optional instructions>", commands[0]["hint"]);
        assert_eq!(240, utf16_len(commands[1]["description"].as_str().unwrap()));
        assert!(!chat.catalog_frame().contains("someone@example.com"));

        assert_eq!("bypassPermissions", line(&chat.settings_frame())["mode"]);
        assert!(!chat.apply(&introduction, &mut record, t0()).catalog);
    }

    fn settings_of(chat: &ChatStream) -> (String, String, String) {
        let f = line(&chat.settings_frame());
        (
            f["mode"].as_str().unwrap().to_string(),
            f["model"].as_str().unwrap().to_string(),
            f["effort"].as_str().unwrap().to_string(),
        )
    }

    fn triple(a: &str, b: &str, c: &str) -> (String, String, String) {
        (a.to_string(), b.to_string(), c.to_string())
    }

    #[test]
    fn the_settings_in_force_follow_the_cli_and_the_host_asks_again_when_they_may_have_moved() {
        let mut chat = ChatStream::new();
        let mut record = rec("idle");
        assert_eq!(triple("", "", ""), settings_of(&chat));

        let applied = line(
            r#"{"type":"control_response","response":{"subtype":"success","request_id":"sd-settings","response":{"effective":{"hooks":{}},"applied":{"model":"claude-haiku-5-5","effort":"medium"}}}}"#,
        );
        assert!(answers_the_host(&applied));
        let change = chat.apply(&applied, &mut record, t0());
        assert_eq!((true, false, true, false), (change.record, change.catalog, change.settings, change.refresh));
        assert_eq!(triple("", "claude-haiku-5-5", "medium"), settings_of(&chat));
        assert_eq!("claude-haiku-5-5", record.model);

        let set = line(r#"{"type":"control_response","response":{"subtype":"success","request_id":"sd-set-7","response":{"mode":"plan"}}}"#);
        assert!(!answers_the_host(&set));
        let change = chat.apply(&set, &mut record, t0());
        assert_eq!((true, true), (change.settings, change.refresh));
        assert_eq!("plan", settings_of(&chat).0);

        let change = chat.apply(
            &line(r#"{"type":"control_response","response":{"subtype":"error","request_id":"sd-set-8","error":"no such model"}}"#),
            &mut record,
            t0(),
        );
        assert_eq!((false, false), (change.settings, change.refresh));

        let change = chat.apply(
            &line(r#"{"type":"user","isReplay":true,"message":{"role":"user","content":"<local-command-stdout>Set model to `sonnet`</local-command-stdout>"}}"#),
            &mut record,
            t0(),
        );
        assert!(!change.record);
        assert_eq!("idle", record.agent_status);

        chat.apply(
            &line(r#"{"type":"system","subtype":"init","session_id":"s","model":"claude-sonnet-5-5","permissionMode":"acceptEdits"}"#),
            &mut record,
            t0(),
        );
        assert_eq!(triple("acceptEdits", "claude-sonnet-5-5", "medium"), settings_of(&chat));
        assert!(chat.apply(&line(RESULT), &mut record, t0()).refresh);
    }

    fn modes(chat: &ChatStream) -> (String, String) {
        let f = line(&chat.settings_frame());
        (f["mode"].as_str().unwrap().to_string(), f["resume"].as_str().unwrap().to_string())
    }

    fn pair(a: &str, b: &str) -> (String, String) {
        (a.to_string(), b.to_string())
    }

    #[test]
    fn a_plan_is_approved_back_into_the_mode_the_session_left_and_the_answer_itself_says_which() {
        let mut chat = ChatStream::new();
        let mut record = rec("idle");
        assert_eq!(pair("", ""), modes(&chat));

        chat.apply(
            &line(r#"{"type":"control_response","response":{"subtype":"success","request_id":"sd-initialize","response":{"current_permission_mode":"bypassPermissions","models":[],"commands":[]}}}"#),
            &mut record,
            t0(),
        );
        assert_eq!(pair("bypassPermissions", "bypassPermissions"), modes(&chat));

        assert!(
            chat.apply(
                &line(r#"{"type":"control_response","response":{"subtype":"success","request_id":"sd-set-1","response":{"mode":"plan"}}}"#),
                &mut record,
                t0()
            )
            .settings
        );
        assert_eq!(pair("plan", "bypassPermissions"), modes(&chat));
        chat.apply(&line(r#"{"type":"system","subtype":"init","session_id":"s","model":"m","permissionMode":"plan"}"#), &mut record, t0());
        assert_eq!(pair("plan", "bypassPermissions"), modes(&chat));

        chat.apply(
            &line(r#"{"type":"control_request","request_id":"p1","request":{"subtype":"can_use_tool","tool_name":"ExitPlanMode","input":{"plan":"x"},"tool_use_id":"t1"}}"#),
            &mut record,
            t0(),
        );
        let approved = chat.apply(
            &line(r#"{"type":"control_response","response":{"subtype":"success","request_id":"p1","response":{"behavior":"allow","updatedInput":{"plan":"x"},"updatedPermissions":[{"type":"setMode","mode":"acceptEdits","destination":"session"}]}}}"#),
            &mut record,
            t0(),
        );
        assert!(approved.settings);
        assert_eq!(pair("acceptEdits", "acceptEdits"), modes(&chat));

        chat.apply(&ask("r2"), &mut record, t0());
        assert!(!chat.apply(&answer("r2"), &mut record, t0()).settings);
        chat.apply(&ask("r3"), &mut record, t0());
        assert!(
            !chat
                .apply(
                    &line(r#"{"type":"control_response","response":{"subtype":"success","request_id":"r3","response":{"behavior":"allow","updatedInput":{},"updatedPermissions":[{"type":"addRules","rules":[{"toolName":"Bash"}],"behavior":"allow","destination":"session"}]}}}"#),
                    &mut record,
                    t0()
                )
                .settings
        );
        assert!(
            !chat
                .apply(
                    &line(r#"{"type":"control_response","response":{"subtype":"success","request_id":"p1","response":{"behavior":"allow","updatedPermissions":[{"type":"setMode","mode":"default","destination":"session"}]}}}"#),
                    &mut record,
                    t0()
                )
                .settings
        );
        assert_eq!(pair("acceptEdits", "acceptEdits"), modes(&chat));
    }

    #[test]
    fn an_images_bytes_stay_out_of_the_scrollback_and_everything_else_is_left_as_it_was() {
        let data = "A".repeat(5000);
        let typed = r#"{"type":"user","isReplay":true,"message":{"role":"user","content":[{"type":"text","text":"what is this \"base64\" thing"},{"type":"image","source":{"type":"base64","media_type":"image/png","data":"DATA"}}]}}"#.replace("DATA", &data);
        let stripped = bytes_line(&without_image_data(typed.as_bytes()));
        let content = &stripped["message"]["content"];
        assert_eq!("what is this \"base64\" thing", content[0]["text"]);
        assert_eq!(("", 5000, "image/png"), (
            content[1]["source"]["data"].as_str().unwrap(),
            content[1]["source"]["omitted"].as_i64().unwrap(),
            content[1]["source"]["media_type"].as_str().unwrap()
        ));
        assert_eq!(Some(true), stripped["isReplay"].as_bool());
        assert!(without_image_data(typed.as_bytes()).len() < 400);
        let source_keys: Vec<&String> = content[1]["source"].as_object().unwrap().keys().collect();
        assert_eq!(vec!["type", "media_type", "data", "omitted"], source_keys);

        let returned = r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","content":[{"type":"image","source":{"type":"base64","media_type":"image/jpeg","data":"DATA"}}]}]}}"#.replace("DATA", &data);
        assert!(!String::from_utf8(without_image_data(returned.as_bytes())).unwrap().contains(&data));

        assert_eq!(ECHO.as_bytes(), without_image_data(ECHO.as_bytes()).as_slice());
        let mention = br#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"the \"base64\" encoding"}]}}"#;
        assert_eq!(mention.as_slice(), without_image_data(mention).as_slice());
        let broken = b"{\"base64\" not json";
        assert_eq!(broken.as_slice(), without_image_data(broken).as_slice());

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("with-image.jsonl");
        std::fs::write(&path, typed.replace("\"isReplay\":true,", "") + "\n").unwrap();
        let lines = history(&path, 1 << 20);
        assert_eq!(1, lines.len());
        assert!(lines[0].len() < 400);
        assert_eq!(5000, bytes_line(&lines[0])["message"]["content"][1]["source"]["omitted"].as_i64().unwrap());

        let pdf = r#"{"type":"user","isReplay":true,"message":{"role":"user","content":[{"type":"text","text":"summarize"},{"type":"document","title":"report.pdf","source":{"type":"base64","media_type":"application/pdf","data":"DATA"}}]}}"#.replace("DATA", &data);
        let stripped_pdf = bytes_line(&without_image_data(pdf.as_bytes()));
        let block = &stripped_pdf["message"]["content"][1];
        assert_eq!(("document", "report.pdf", "", 5000, "application/pdf"), (
            block["type"].as_str().unwrap(),
            block["title"].as_str().unwrap(),
            block["source"]["data"].as_str().unwrap(),
            block["source"]["omitted"].as_i64().unwrap(),
            block["source"]["media_type"].as_str().unwrap()
        ));
        assert!(without_image_data(pdf.as_bytes()).len() < 450);
    }

    #[test]
    fn a_request_nobody_can_answer_is_declined_and_a_permission_request_is_left_for_the_person() {
        assert!(ChatStream::decline(&ask("r1")).is_none());
        assert!(decline(&line(RESULT)).is_none());

        let declined = line(&decline(&line(r#"{"type":"control_request","request_id":"m1","request":{"subtype":"mcp_message"}}"#)).unwrap());
        assert_eq!("control_response", declined["type"]);
        assert_eq!("error", declined["response"]["subtype"]);
        assert_eq!("m1", declined["response"]["request_id"]);
        assert!(declined["response"]["error"].as_str().unwrap().contains("mcp_message"));
    }

    #[test]
    fn input_reaches_the_cli_only_as_whole_json_objects() {
        let lines = ChatStream::input_lines(
            "{\"type\":\"user\"}\r\nnot json\n\n[1,2]\n\"text\"\n  {\"type\":\"control_response\"}  \n{\"broken\":",
        );
        assert_eq!(vec!["{\"type\":\"user\"}", "{\"type\":\"control_response\"}"], lines);

        let typed = line(&user_line("he said \"hi\"\nthen left"));
        assert_eq!("user", typed["type"]);
        assert_eq!("he said \"hi\"\nthen left", typed["message"]["content"]);
        assert!(typed["parent_tool_use_id"].is_null());
        assert!(!user_line("a\nb").contains('\n'));
    }

    #[test]
    fn a_live_line_is_wrapped_whole_and_a_host_line_carries_any_text() {
        let frame = bytes_line(&live_frame(INIT.as_bytes()));
        assert_eq!("live", frame["type"]);
        assert_eq!("live-1", frame["line"]["session_id"]);

        let host = bytes_line(&host_line("stderr", "can't \"log in\"\nline two"));
        assert_eq!(
            ("host", "stderr", "can't \"log in\"\nline two"),
            (host["type"].as_str().unwrap(), host["subtype"].as_str().unwrap(), host["text"].as_str().unwrap())
        );
    }

    #[test]
    fn a_resumed_session_shows_what_was_said_before_and_nothing_that_was_not_part_of_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.jsonl");
        let lines = [
            r#"{"type":"queue-operation","operation":"enqueue"}"#,
            r#"{"type":"user","uuid":"u1","timestamp":"2026-11-12T12:00:00Z","message":{"role":"user","content":"first question"}}"#,
            r#"{"type":"user","uuid":"u2","isMeta":true,"message":{"role":"user","content":"caveat for the model"}}"#,
            r#"{"type":"attachment","uuid":"a1","attachment":{}}"#,
            r#"{"type":"assistant","uuid":"x1","message":{"role":"assistant","content":[{"type":"tool_use","id":"t1","name":"Read","input":{"file_path":"a"}}]}}"#,
            r#"{"type":"user","uuid":"u3","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","content":"hello"}]}}"#,
            r#"{"type":"assistant","uuid":"s1","isSidechain":true,"message":{"role":"assistant","content":[{"type":"text","text":"inside a subagent"}]}}"#,
            r#"{"type":"user","uuid":"u4","isCompactSummary":true,"message":{"role":"user","content":"summary of earlier"}}"#,
            r#"{"type":"assistant","uuid":"x2","message":{"role":"assistant","content":[{"type":"text","text":"first answer"}]}}"#,
            "not json at all",
            "",
        ];
        std::fs::write(&path, lines.iter().map(|l| format!("{l}\r\n")).collect::<String>()).unwrap();

        let raw = history(&path, 1 << 20);
        let lines: Vec<Value> = raw.iter().map(|b| bytes_line(b)).collect();
        let types: Vec<&str> = lines.iter().map(|l| l["type"].as_str().unwrap()).collect();
        assert_eq!(vec!["user", "assistant", "user", "user", "assistant"], types);
        assert!(lines.iter().all(|l| l["history"] == Value::Bool(true)));
        assert_eq!("first question", lines[0]["message"]["content"]);
        assert_eq!("2026-11-12T12:00:00Z", lines[0]["timestamp"]);
        assert_eq!("t1", lines[2]["message"]["content"][0]["tool_use_id"]);
        assert_eq!(Some(true), lines[3]["compactSummary"].as_bool());
        assert_eq!("u1", lines[0]["uuid"]);
        assert!(lines[0]["at"].as_i64().unwrap() > 0);
        let places: Vec<i64> = lines.iter().map(|l| l["at"].as_i64().unwrap()).collect();
        let mut sorted = places.clone();
        sorted.sort_unstable();
        assert_eq!(sorted, places);
        assert!(lines[0].get("parentUuid").is_none());
        assert!(raw.iter().all(|b| !b.contains(&b'\n')));

        let one = history_line(r#"{"type":"user","uuid":"u1","message":{"role":"user","content":"hi"}}"#).unwrap();
        let one = bytes_line(&one);
        assert!(one.get("at").is_none());
        assert_eq!(Some(true), one["history"].as_bool());
    }

    #[test]
    fn history_larger_than_its_share_of_the_scrollback_keeps_the_newest_and_a_missing_transcript_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("big.jsonl");
        let body: String = (1..=50)
            .map(|i| {
                format!(
                    "{{\"type\":\"user\",\"message\":{{\"role\":\"user\",\"content\":\"message number {i:02} padded out to a fixed width\"}}}}\r\n"
                )
            })
            .collect();
        std::fs::write(&path, body).unwrap();
        let kept: Vec<String> = history(&path, 600)
            .iter()
            .map(|b| bytes_line(b)["message"]["content"].as_str().unwrap().to_string())
            .collect();
        assert!((2..=10).contains(&kept.len()));
        assert!(kept.last().unwrap().ends_with("50 padded out to a fixed width"));
        let mut sorted = kept.clone();
        sorted.sort();
        assert_eq!(sorted, kept);
        assert!(history(&path, 600).iter().map(|b| b.len() + 1).sum::<usize>() <= 600);

        assert!(history(&dir.path().join("nowhere.jsonl"), 1 << 20).is_empty());
        assert!(history(std::path::Path::new(""), 1 << 20).is_empty());
    }

    #[test]
    fn a_chat_is_launched_on_the_protocol_flags() {
        assert!(PROTOCOL_FLAGS.contains("--input-format stream-json --output-format stream-json"));
        assert!(PROTOCOL_FLAGS.contains("--permission-prompt-tool stdio"));
        assert!(!PROTOCOL_FLAGS.contains("--settings"));
        assert_eq!("chat", KIND);
        assert_eq!(11, REVISION);
    }

    #[test]
    fn a_chat_record_says_it_is_a_chat() {
        let chat = HostRecord { kind: KIND.into(), ..HostRecord::default() };
        assert!(chat.is_chat());
        assert!(!HostRecord::default().is_chat());
    }

    #[test]
    fn a_rename_is_the_clis_own_request_made_as_the_host_for_the_session_open_now() {
        let l = line(&rename_line("sd-rename-3", "ship the thing", "75f4a45c-5341-4c06-9d2f-fc0b5d6465e7"));
        let request = &l["request"];
        assert_eq!(("control_request", "sd-rename-3"), (l["type"].as_str().unwrap(), l["request_id"].as_str().unwrap()));
        assert_eq!(
            ("rename_session", "ship the thing", "host", "75f4a45c-5341-4c06-9d2f-fc0b5d6465e7"),
            (
                request["subtype"].as_str().unwrap(),
                request["title"].as_str().unwrap(),
                request["source"].as_str().unwrap(),
                request["session_id"].as_str().unwrap()
            )
        );
        assert!(line(&rename_line("sd-rename-4", "no session yet", ""))["request"].get("session_id").is_none());
    }

    #[test]
    fn the_clis_answer_to_a_rename_is_told_from_every_other_line() {
        let cases: &[(&str, bool, &str, &str)] = &[
            (r#"{"type":"control_response","response":{"subtype":"success","request_id":"sd-rename-1"}}"#, true, "sd-rename-1", ""),
            (
                r#"{"type":"control_response","response":{"subtype":"error","request_id":"sd-rename-2","error":"title must be non-empty"}}"#,
                true,
                "sd-rename-2",
                "title must be non-empty",
            ),
            (
                r#"{"type":"control_response","response":{"subtype":"error","request_id":"sd-rename-3"}}"#,
                true,
                "sd-rename-3",
                "The session was not renamed.",
            ),
            (r#"{"type":"control_response","response":{"subtype":"success","request_id":"sd-set-1"}}"#, false, "", ""),
            (r#"{"type":"control_response","response":{"subtype":"success","request_id":"sd-initialize"}}"#, false, "", ""),
            (r#"{"type":"system","subtype":"session_title_changed","title":"sd-rename-1"}"#, false, "", ""),
        ];
        for (json, answers, id, error) in cases {
            let got = rename_answer(&line(json));
            assert_eq!(*answers, got.is_some(), "{json}");
            if let Some(got) = got {
                assert_eq!((*id, *error), (got.id.as_str(), got.error.as_str()));
            }
        }
    }

    const BG_AGENT: &str = r#"{"type":"system","subtype":"background_tasks_changed","tasks":[{"task_id":"ae6a03bbd520cfd00","run_id":"0mwfukfuz-b42d5d49","task_type":"local_agent","subagent_type":"general-purpose","description":"Sleep 40 seconds"}],"session_id":"s"}"#;
    const BG_AGENT_AND_SHELL: &str = r#"{"type":"system","subtype":"background_tasks_changed","tasks":[{"task_id":"ae6a03bbd520cfd00","task_type":"local_agent","subagent_type":"general-purpose","description":"Sleep 40 seconds"},{"task_id":"bb4v8y8zb","task_type":"local_bash","description":"Sleep for 40 seconds in background","parent_task_id":"ae6a03bbd520cfd00"}],"session_id":"s"}"#;
    const BG_SHELL_ONLY: &str = r#"{"type":"system","subtype":"background_tasks_changed","tasks":[{"task_id":"bb4v8y8zb","task_type":"local_bash","description":"Sleep for 40 seconds in background","parent_task_id":"ae6a03bbd520cfd00"}],"session_id":"s"}"#;
    const BG_AMBIENT_AGENT: &str = r#"{"type":"system","subtype":"background_tasks_changed","tasks":[{"task_id":"x1","task_type":"local_agent","ambient":true,"description":"memory"}],"session_id":"s"}"#;
    const BG_NONE: &str = r#"{"type":"system","subtype":"background_tasks_changed","tasks":[],"session_id":"s"}"#;
    const SUBAGENT_TOOL: &str = r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"t2","name":"Bash","input":{"command":"sleep 40"}}]},"parent_tool_use_id":"toolu_01FffDatGoBgtU2m8GPNTjKK","session_id":"s"}"#;
    const TURN_OVER: &str = r#"{"type":"result","subtype":"success","is_error":false,"result":"launched","session_id":"s"}"#;

    #[test]
    fn a_turn_that_leaves_a_background_agent_running_is_scheduled_until_the_agent_is_done() {
        let mut chat = ChatStream::new();
        let mut record = HostRecord::default();
        let s = Duration::seconds;
        chat.apply(&line(INIT), &mut record, t0());
        assert_eq!("busy", record.agent_status);
        chat.apply(&line(BG_AGENT), &mut record, t0() + s(1));
        chat.apply(&line(TURN_OVER), &mut record, t0() + s(2));
        assert_eq!("scheduled", record.agent_status);

        chat.apply(&line(SUBAGENT_TOOL), &mut record, t0() + s(3));
        assert_eq!("scheduled", record.agent_status);
        chat.apply(&line(BG_AGENT_AND_SHELL), &mut record, t0() + s(4));
        assert_eq!("scheduled", record.agent_status);

        chat.apply(&line(BG_SHELL_ONLY), &mut record, t0() + s(5));
        assert_eq!("idle", record.agent_status);
        chat.apply(&line(BG_AGENT), &mut record, t0() + s(6));
        assert_eq!("scheduled", record.agent_status);
        chat.apply(&line(BG_NONE), &mut record, t0() + s(7));
        assert_eq!("idle", record.agent_status);

        chat.apply(&line(BG_AGENT), &mut record, t0() + s(8));
        chat.apply(&line(INIT), &mut record, t0() + s(9));
        assert_eq!("busy", record.agent_status);
        chat.apply(&line(BG_NONE), &mut record, t0() + s(10));
        assert_eq!("busy", record.agent_status);
        chat.apply(&line(TURN_OVER), &mut record, t0() + s(11));
        assert_eq!("idle", record.agent_status);

        chat.apply(&line(BG_AMBIENT_AGENT), &mut record, t0() + s(12));
        assert_eq!("idle", record.agent_status);
    }

    #[test]
    fn a_cli_that_starts_again_has_no_background_agents_until_it_says_so() {
        let mut chat = ChatStream::new();
        let mut record = HostRecord::default();
        let s = Duration::seconds;
        chat.apply(&line(INIT), &mut record, t0());
        chat.apply(&line(BG_AGENT), &mut record, t0() + s(1));
        chat.apply(
            &line(r#"{"type":"control_response","response":{"subtype":"success","request_id":"sd-initialize","response":{"current_permission_mode":"default"}}}"#),
            &mut record,
            t0() + s(2),
        );
        chat.apply(&line(INIT), &mut record, t0() + s(3));
        chat.apply(&line(TURN_OVER), &mut record, t0() + s(4));
        assert_eq!("idle", record.agent_status);
    }

    #[test]
    fn a_new_conversation_forgets_open_requests_and_tasks_but_keeps_settings() {
        let mut chat = ChatStream::new();
        let mut record = HostRecord::default();
        chat.apply(&line(INIT), &mut record, t0());
        chat.apply(&line(BG_AGENT), &mut record, t0());
        chat.apply(&ask("r1"), &mut record, t0());
        assert!(chat.durable(&answer("r1")));
        assert!(!chat.tasks_frame().is_empty());
        chat.new_conversation();
        assert!(!chat.durable(&answer("r1")));
        assert_eq!("", chat.tasks_frame());
        assert_eq!("default", modes(&chat).0);
    }

    #[test]
    fn reload_plugins_and_commands_changed_refresh_claude_catalog_preserving_models() {
        let mut chat = ChatStream::new();
        let mut record = HostRecord::default();
        chat.apply(
            &line(r#"{"type":"control_response","response":{"subtype":"success","request_id":"sd-initialize","response":{"current_permission_mode":"default","models":[{"value":"opus","resolvedModel":"claude-opus-4-6","displayName":"Opus","description":"Deep","supportedEffortLevels":["high"]}],"commands":[{"name":"compact","description":"Compact","argumentHint":""}]}}}"#),
            &mut record,
            t0(),
        );
        let initial = line(&chat.catalog_frame());
        assert_eq!(Some(true), initial["reload"].as_bool());
        assert_eq!(vec!["compact"], names(&initial["commands"], "name"));

        let pushed = line(r#"{"type":"system","subtype":"commands_changed","commands":[{"name":"compact","description":"Compact","argumentHint":""},{"name":"ship","description":"Ship release","argumentHint":"<ver>"}]}"#);
        assert!(!chat.durable(&pushed));
        let change = chat.apply(&pushed, &mut record, t0() + Duration::seconds(1));
        assert!(change.catalog);
        let after = line(&chat.catalog_frame());
        assert_eq!(vec!["opus"], names(&after["models"], "value"));
        assert_eq!(vec!["compact", "ship"], names(&after["commands"], "name"));

        let req = line(&reload_plugins_line("sd-reload-1"));
        assert_eq!(
            ("control_request", "sd-reload-1", "reload_plugins"),
            (req["type"].as_str().unwrap(), req["request_id"].as_str().unwrap(), req["request"]["subtype"].as_str().unwrap())
        );
        let ans = reload_answer(&line(r#"{"type":"control_response","response":{"subtype":"success","request_id":"sd-reload-1","response":{"commands":[{"name":"ship","description":"Updated","argumentHint":""}]}}}"#)).unwrap();
        assert_eq!(("sd-reload-1", ""), (ans.id.as_str(), ans.error.as_str()));
        assert!(chat.update_commands(&ans.answer["commands"]));
        assert_eq!("Updated", chat.command_descriptions()["ship"]);

        let failed = reload_answer(&line(r#"{"type":"control_response","response":{"subtype":"error","request_id":"sd-reload-2","error":"busy"}}"#)).unwrap();
        assert_eq!(("sd-reload-2", "busy"), (failed.id.as_str(), failed.error.as_str()));
    }

    #[test]
    fn claude_mcp_requests_and_elicitation_requests_are_handled_and_never_auto_declined() {
        let mut chat = ChatStream::new();
        let mut record = HostRecord::default();

        let elicit = line(r#"{"type":"control_request","request_id":"req-e1","request":{"subtype":"elicitation","mcp_server_name":"github","message":"Pick repo","mode":"form","requested_schema":{"type":"object","properties":{"repo":{"type":"string","enum":["a","b"]}}}}}"#);
        assert!(decline(&elicit).is_none());
        chat.apply(&elicit, &mut record, t0());
        assert_eq!(("waiting", "MCP:github"), (record.agent_status.as_str(), record.last_tool.as_str()));

        let st = line(&mcp_status_line("sd-mcp-1"));
        assert_eq!("mcp_status", st["request"]["subtype"]);
        let tg = line(&mcp_toggle_line("sd-mcp-2", "github", false));
        assert_eq!(
            ("mcp_toggle", "github", false),
            (tg["request"]["subtype"].as_str().unwrap(), tg["request"]["serverName"].as_str().unwrap(), tg["request"]["enabled"].as_bool().unwrap())
        );
        let rc = line(&mcp_reconnect_line("sd-mcp-3", "github"));
        assert_eq!(("mcp_reconnect", "github"), (rc["request"]["subtype"].as_str().unwrap(), rc["request"]["serverName"].as_str().unwrap()));

        let ans = mcp_answer(&line(r#"{"type":"control_response","response":{"subtype":"success","request_id":"sd-mcp-1","response":{"mcpServers":[{"name":"github","status":"connected","config":{"type":"http","url":"https://api.github.com/mcp"},"tools":[{"name":"search","description":"Search"}]}]}}}"#)).unwrap();
        assert_eq!(("sd-mcp-1", ""), (ans.id.as_str(), ans.error.as_str()));
        let frame = bytes_line(&claude_mcp_frame("m1", &ans.answer));
        assert_eq!(
            ("mcp", "m1", true, "Claude"),
            (frame["type"].as_str().unwrap(), frame["request"].as_str().unwrap(), frame["ok"].as_bool().unwrap(), frame["agent"].as_str().unwrap())
        );
        let srv = &frame["servers"][0];
        assert_eq!(
            ("github", "http", true, true),
            (srv["name"].as_str().unwrap(), srv["transport"].as_str().unwrap(), srv["canToggle"].as_bool().unwrap(), srv["canReconnect"].as_bool().unwrap())
        );
        assert_eq!(("session", true, "search", "Search"), (
            srv["scope"].as_str().unwrap(),
            srv["connected"].as_bool().unwrap(),
            srv["tools"][0]["name"].as_str().unwrap(),
            srv["tools"][0]["description"].as_str().unwrap()
        ));

        let bare = bytes_line(&claude_mcp_frame("m2", &json!([{"name":"local","status":"Needs-Auth","config":{"url":"http://x"},"tools":["a",""]},{"status":"connected"}])));
        let local = &bare["servers"][0];
        assert_eq!(1, bare["servers"].as_array().unwrap().len());
        assert_eq!(("http", true, "a", ""), (
            local["transport"].as_str().unwrap(),
            local["needsAuth"].as_bool().unwrap(),
            local["tools"][0]["name"].as_str().unwrap(),
            local["tools"][0]["description"].as_str().unwrap()
        ));
        assert_eq!(1, local["tools"].as_array().unwrap().len());

        let failed = mcp_answer(&line(r#"{"type":"control_response","response":{"subtype":"error","request_id":"sd-mcp-4"}}"#)).unwrap();
        assert_eq!(("MCP request failed.", true), (failed.error.as_str(), failed.answer.is_null()));
    }

    #[test]
    fn claude_rewind_files_request_and_response_parse_cleanly() {
        let l = line(&rewind_files_line("sd-rewind-1", "u-12", true));
        assert_eq!(
            ("control_request", "sd-rewind-1", "rewind_files", "u-12", true),
            (
                l["type"].as_str().unwrap(),
                l["request_id"].as_str().unwrap(),
                l["request"]["subtype"].as_str().unwrap(),
                l["request"]["user_message_id"].as_str().unwrap(),
                l["request"]["dry_run"].as_bool().unwrap()
            )
        );
        let ans = rewind_answer(&line(r#"{"type":"control_response","response":{"subtype":"success","request_id":"sd-rewind-1","response":{"canRewind":true,"filesChanged":["a.cs"],"insertions":1,"deletions":4}}}"#)).unwrap();
        assert_eq!(("sd-rewind-1", "", Some(true)), (ans.id.as_str(), ans.error.as_str(), ans.answer["canRewind"].as_bool()));
        let refused = rewind_answer(&line(r#"{"type":"control_response","response":{"subtype":"error","request_id":"sd-rewind-2"}}"#)).unwrap();
        assert_eq!("Could not rewind files.", refused.error);
    }

    #[test]
    fn background_tasks_frame_task_controls_set_cwd_and_per_turn_effort_work_cleanly() {
        let mut chat = ChatStream::new();
        let mut record = HostRecord::default();

        let bg = line(r#"{"type":"system","subtype":"background_tasks_changed","tasks":[{"task_id":"t1","task_type":"local_bash","description":"pytest","start_time":1700000000000},{"task_id":"t2","task_type":"local_agent","ambient":true,"description":"memory"}]}"#);
        assert!(!chat.durable(&bg));
        let ch = chat.apply(&bg, &mut record, t0());
        assert!(ch.tasks);
        let tf = line(&chat.tasks_frame());
        assert_eq!("bg_tasks", tf["type"]);
        assert_eq!(1, tf["tasks"].as_array().unwrap().len());
        assert_eq!(("t1", true), (tf["tasks"][0]["id"].as_str().unwrap(), tf["tasks"][0]["canOutput"].as_bool().unwrap()));
        assert_eq!(1_700_000_000_000, tf["tasks"][0]["startTime"].as_i64().unwrap());
        let keys: Vec<&String> = tf["tasks"][0].as_object().unwrap().keys().collect();
        assert_eq!(vec!["id", "type", "subagent", "description", "startTime", "canOutput"], keys);
        assert!(!chat.apply(&bg, &mut record, t0()).tasks);

        assert!(!chat.durable(&line(r#"{"type":"system","subtype":"per_turn_effort_changed","per_turn_effort_active":false}"#)));
        assert!(chat.durable(&line(r#"{"type":"system","subtype":"scheduled_task_fire","content":"Check deploy"}"#)));

        assert_eq!("stop_task", line(&stop_task_line("sd-task-1", "t1"))["request"]["subtype"]);
        assert_eq!("background_tasks", line(&background_tasks_line("sd-task-2", ""))["request"]["subtype"]);
        assert!(line(&background_tasks_line("sd-task-2", ""))["request"].get("tool_use_id").is_none());
        assert_eq!("tu-1", line(&background_tasks_line("sd-task-2", "tu-1"))["request"]["tool_use_id"]);
        assert_eq!("get_task_output", line(&get_task_output_line("sd-task-3", "t1"))["request"]["subtype"]);
        let cd = line(&set_cwd_line("sd-cwd-1", r"C:\work"));
        assert_eq!(
            ("set_cwd", r"C:\work", true),
            (cd["request"]["subtype"].as_str().unwrap(), cd["request"]["path"].as_str().unwrap(), cd["request"]["trust_accepted"].as_bool().unwrap())
        );

        let task = task_control_answer(&line(r#"{"type":"control_response","response":{"subtype":"error","request_id":"sd-task-1"}}"#)).unwrap();
        assert_eq!("Task request failed.", task.error);
        let moved = cwd_answer(&line(r#"{"type":"control_response","response":{"subtype":"success","request_id":"sd-cwd-1","response":{"cwd":"C:\\work"}}}"#)).unwrap();
        assert_eq!(("", "C:\\work"), (moved.error.as_str(), moved.answer["cwd"].as_str().unwrap()));
        assert!(cwd_answer(&line(r#"{"type":"control_response","response":{"subtype":"success","request_id":"sd-task-1"}}"#)).is_none());
    }

    #[test]
    fn side_question_control_request_and_response_parse_with_optional_history() {
        let req = line(&side_question_line("sd-btw-1", "what branch is this?", &[("hi".to_string(), "hello".to_string())]));
        assert_eq!(
            ("control_request", "sd-btw-1", "side_question", "what branch is this?", true),
            (
                req["type"].as_str().unwrap(),
                req["request_id"].as_str().unwrap(),
                req["request"]["subtype"].as_str().unwrap(),
                req["request"]["question"].as_str().unwrap(),
                req["request"]["can_read"].as_bool().unwrap()
            )
        );
        assert_eq!(1, req["request"]["history"].as_array().unwrap().len());
        assert_eq!(("hi", "hello"), (req["request"]["history"][0]["question"].as_str().unwrap(), req["request"]["history"][0]["response"].as_str().unwrap()));
        assert!(line(&side_question_line("sd-btw-2", "q", &[]))["request"].get("history").is_none());

        let ans = btw_answer(&line(r#"{"type":"control_response","response":{"subtype":"success","request_id":"sd-btw-1","response":{"response":"main"}}}"#)).unwrap();
        assert_eq!(("sd-btw-1", "", "main"), (ans.id.as_str(), ans.error.as_str(), ans.answer["response"].as_str().unwrap()));
    }

    #[test]
    fn a_restart_puts_the_mode_and_effort_back() {
        let both: Vec<Value> = restore_lines("plan", "low").iter().map(|l| line(l)).collect();
        assert_eq!(2, both.len());
        assert_eq!(
            ("set_permission_mode", "plan"),
            (both[0]["request"]["subtype"].as_str().unwrap(), both[0]["request"]["mode"].as_str().unwrap())
        );
        assert_eq!(
            ("apply_flag_settings", "low"),
            (both[1]["request"]["subtype"].as_str().unwrap(), both[1]["request"]["settings"]["effortLevel"].as_str().unwrap())
        );
        assert!(both.iter().all(|l| l["request_id"].as_str().unwrap().starts_with(SET_PREFIX)));
        assert!(restore_lines("", "").is_empty());
        assert_eq!(1, restore_lines("", "high").len());

        let mut chat = ChatStream::new();
        let mut record = HostRecord::default();
        chat.apply(
            &line(r#"{"type":"control_response","response":{"subtype":"success","request_id":"sd-set-1","response":{"mode":"plan"}}}"#),
            &mut record,
            Utc::now(),
        );
        let change = chat.apply(
            &line(r#"{"type":"control_response","response":{"subtype":"success","request_id":"sd-settings","response":{"applied":{"model":"m","effort":"high"}}}}"#),
            &mut record,
            Utc::now(),
        );
        assert!(change.record);
        assert_eq!(triple("plan", "high", "m"), (record.permission_mode.clone(), record.effort.clone(), record.model.clone()));
    }

    #[test]
    fn the_host_asks_its_own_questions_by_their_ids() {
        let init = line(&initialize_line());
        assert_eq!(("control_request", "sd-initialize", "initialize"), (
            init["type"].as_str().unwrap(),
            init["request_id"].as_str().unwrap(),
            init["request"]["subtype"].as_str().unwrap()
        ));
        let settings = line(&settings_line());
        assert_eq!(("sd-settings", "get_settings"), (settings["request_id"].as_str().unwrap(), settings["request"]["subtype"].as_str().unwrap()));
    }

    #[test]
    fn the_signature_carries_status_time_in_dotnet_ticks() {
        let record = HostRecord {
            agent_status: "busy".into(),
            status_at: Some(Utc.with_ymd_and_hms(2026, 11, 12, 12, 0, 0).unwrap() + Duration::nanoseconds(1_234_567_800)),
            ..HostRecord::default()
        };
        assert!(signature(&record).starts_with("busy|639300816012345678|"));
        assert!(ChatStream::signature(&HostRecord::default()).starts_with("||"));
    }

    #[test]
    fn a_lone_surrogate_escape_is_read_as_a_replacement_character_and_pairs_are_left_alone() {
        let cut = br#"{"text":"cut \ud83d","low":"\udc00 x","pair":"\ud83d\ude00","esc":"\\ud83d","tail":"\ud83d\n"}"#;
        assert!(serde_json::from_slice::<Value>(cut).is_err());
        let read = parse_json(cut).unwrap();
        assert_eq!(("cut \u{fffd}", "\u{fffd} x", "😀", r"\ud83d", "\u{fffd}\n"), (
            read["text"].as_str().unwrap(),
            read["low"].as_str().unwrap(),
            read["pair"].as_str().unwrap(),
            read["esc"].as_str().unwrap(),
            read["tail"].as_str().unwrap()
        ));
        assert!(without_lone_surrogates(br#"{"pair":"\ud83d\ude00","plain":"\u0041\\"}"#).is_none());
        assert!(parse_json(b"{\"broken\":").is_none());

        let tool = br#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t","content":"x"}]},"tool_use_result":{"stdout":"cut \ud83d"}}"#;
        let kept = for_ring(tool);
        assert!(serde_json::from_slice::<Value>(&kept).unwrap().get("tool_use_result").is_none());
    }

    #[test]
    fn long_texts_are_cut_by_utf16_units_on_a_char_boundary() {
        assert_eq!("ab", utf16_prefix("ab😀", 3));
        assert_eq!("ab😀", utf16_prefix("ab😀", 4));
        assert_eq!(4, utf16_len("ab😀"));
    }

    mod chat_lines_tests {
        use crate::chat_lines::{stamped, stamped_now};
        use chrono::{DateTime, Local, TimeZone, Utc};
        use serde_json::Value;

        fn at() -> DateTime<Utc> {
            Utc.with_ymd_and_hms(2026, 11, 17, 20, 5, 9).unwrap() + chrono::Duration::milliseconds(123)
        }

        #[test]
        fn a_message_with_no_time_gets_one_and_keeps_everything_else() {
            for json in [
                r#"{"type":"user","uuid":"u1","message":{"role":"user","content":"hi"},"parent_tool_use_id":null}"#,
                r#"{"type":"assistant","uuid":"a1","message":{"role":"assistant","content":[{"type":"text","text":"h\u00e9llo \"q\""}]},"parent_tool_use_id":null}"#,
            ] {
                let stamped = stamped(json.as_bytes(), at());
                let before: Value = serde_json::from_str(json).unwrap();
                let after: Value = serde_json::from_slice(&stamped).unwrap();
                assert_eq!("2026-11-17T20:05:09.123Z", after["timestamp"]);
                let parsed = DateTime::parse_from_rfc3339(after["timestamp"].as_str().unwrap()).unwrap();
                assert_eq!(at(), parsed.with_timezone(&Utc));
                for (key, value) in before.as_object().unwrap() {
                    assert_eq!(value, &after[key], "{key}");
                }
                assert_eq!(before.as_object().unwrap().len() + 1, after.as_object().unwrap().len());
            }
        }

        #[test]
        fn a_line_that_has_a_time_or_is_not_a_message_is_left_exactly_as_it_was() {
            for given in [
                r#"{"type":"user","timestamp":"2026-01-02T03:04:05.000Z","message":{"role":"user","content":"hi"}}"#,
                r#"{"type":"result","subtype":"success"}"#,
                r#"{"type":"system","subtype":"init"}"#,
                r#"{"type":"control_request","request_id":"r1"}"#,
                r#"{"message":"no type"}"#,
                r#"{"type":7}"#,
                r#"["user"]"#,
                "not json",
                "",
            ] {
                assert_eq!(given.as_bytes(), stamped(given.as_bytes(), at()).as_slice(), "{given}");
                assert_eq!(given.as_bytes(), stamped_now(given.as_bytes(), at()).as_slice(), "{given}");
            }
        }

        #[test]
        fn a_line_read_back_from_an_earlier_conversation_is_not_given_the_time_it_is_now() {
            let replayed = br#"{"type":"user","uuid":"u1","message":{"role":"user","content":"long ago"},"history":true}"#;
            assert_eq!(replayed.as_slice(), stamped_now(replayed, at()).as_slice());
            let kept = String::from_utf8(stamped(replayed, at())).unwrap();
            assert!(kept.contains("\"timestamp\":\"2026-11-17T20:05:09.123Z\""));
            let now = String::from_utf8(stamped_now(br#"{"type":"assistant","history":false,"message":{}}"#, at())).unwrap();
            assert!(now.contains("\"timestamp\""));
        }

        #[test]
        fn now_is_written_in_utc_whatever_kind_of_clock_it_came_from() {
            let line = br#"{"type":"assistant","message":{"role":"assistant","content":[]}}"#;
            let utc = at();
            let local = utc.with_timezone(&Local);
            for now in [utc, local.with_timezone(&Utc)] {
                let s = String::from_utf8(stamped_now(line, now)).unwrap();
                assert!(s.contains("\"timestamp\":\"2026-11-17T20:05:09.123Z\""));
            }
        }
    }

    mod chat_names_tests {
        use crate::chat_names::{ChatNameStore, FileChatNames, LONGEST, MemoryChatNames, clean};

        #[test]
        fn a_name_is_one_line_with_single_spaces() {
            for (typed, kept) in [
                ("  my   name  ", "my name"),
                ("line one\r\nline two\ttabbed", "line one line two tabbed"),
                ("bell\u{0007}rung", "bell rung"),
                ("", ""),
                (" \r\n\t ", ""),
            ] {
                assert_eq!(kept, clean(typed), "{typed:?}");
            }
        }

        #[test]
        fn a_name_is_cut_at_the_limit_and_never_through_a_pair() {
            let x = |n: usize| "x".repeat(n);
            assert_eq!(x(LONGEST), clean(&x(LONGEST + 60)));
            assert_eq!(x(LONGEST - 2) + "😀", clean(&(x(LONGEST - 2) + "😀 and more")));
            assert_eq!(x(LONGEST - 1), clean(&(x(LONGEST - 1) + "😀")));
            assert_eq!(x(LONGEST - 1), clean(&(x(LONGEST - 1) + "   y")));
        }

        #[test]
        fn a_name_is_kept_by_conversation_and_by_agent_and_the_last_one_given_stands() {
            let dir = tempfile::tempdir().unwrap();
            let mut agy = FileChatNames::new(dir.path(), "Agy");
            assert_eq!("", agy.of("c81acbc4-0d63-4f5f-884a-83b14e885742"));
            assert!(agy.set("c81acbc4-0d63-4f5f-884a-83b14e885742", "first name"));
            assert!(agy.set("c81acbc4-0d63-4f5f-884a-83b14e885742", "second name"));
            assert!(agy.set("50ed58d2-7396-408d-90df-76d5fbc8a101", "another one"));

            let again = FileChatNames::new(dir.path(), "Agy");
            assert_eq!(
                ("second name".to_string(), "another one".to_string(), String::new()),
                (
                    again.of("c81acbc4-0d63-4f5f-884a-83b14e885742"),
                    again.of("50ed58d2-7396-408d-90df-76d5fbc8a101"),
                    again.of("never-named")
                )
            );
            assert_eq!("", FileChatNames::new(dir.path(), "OpenCode").of("c81acbc4-0d63-4f5f-884a-83b14e885742"));
            let temps = std::fs::read_dir(dir.path().join("chat-names"))
                .unwrap()
                .flatten()
                .filter(|e| e.path().extension().is_some_and(|x| x == "tmp"))
                .count();
            assert_eq!(0, temps);
        }

        #[test]
        fn an_id_the_agent_chose_never_names_the_file() {
            for session in ["..", r"..\..\outside", "a/b:c*d?", "CON"] {
                let dir = tempfile::tempdir().unwrap();
                let mut names = FileChatNames::new(dir.path(), "OpenCode");
                assert!(names.set(session, "named"));
                assert_eq!("named", names.of(session));
                let files: Vec<_> = std::fs::read_dir(dir.path().join("chat-names")).unwrap().flatten().map(|e| e.path()).collect();
                assert_eq!(vec![names.path_of(session)], files);
                let file_name = files[0].file_name().unwrap().to_string_lossy().into_owned();
                assert_eq!(36, file_name.len());
                assert!(file_name.ends_with(".txt"));
                assert!(file_name[..32].bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)));
            }
        }

        #[test]
        fn a_name_that_cannot_be_kept_is_said_to_be_so() {
            let dir = tempfile::tempdir().unwrap();
            let blocked = dir.path().join("a-file-where-the-folder-would-go");
            std::fs::write(&blocked, "").unwrap();
            let mut names = FileChatNames::new(&blocked, "Agy");
            assert!(!names.set("c81acbc4-0d63-4f5f-884a-83b14e885742", "named"));
            assert_eq!("", names.of("c81acbc4-0d63-4f5f-884a-83b14e885742"));
            assert!(!FileChatNames::new(dir.path(), "Agy").set("", "nobody"));
        }

        #[test]
        fn names_given_nowhere_to_be_kept_last_as_long_as_the_translator() {
            let mut names = MemoryChatNames::default();
            assert_eq!("", names.of("ses_1"));
            assert!(names.set("ses_1", "kept in memory"));
            assert_eq!(("kept in memory".to_string(), String::new()), (names.of("ses_1"), names.of("ses_2")));
        }
    }
}
