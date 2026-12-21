//! A chat with an agent that speaks the Agent Client Protocol (`Host/AcpChat.cs`): JSON-RPC 2.0 over
//! the agent's stdio, one object per line (`agy acp`, `opencode acp`). It turns the agent's session
//! updates into the lines a chat viewer already reads from Claude, and a viewer's lines into ACP
//! requests, so the pane is one pane for every agent. Measured against Antigravity 1.5.8 and OpenCode 2.2.6.
//!
//! A turn is one `session/prompt` request answered when the turn ends, with `session/update`
//! notifications in between; text arrives in chunks with no end mark, so a message is whole when
//! something else follows it; a past conversation is reopened with `session/load`, which replays all
//! of it as updates before answering, so an earlier page is read from what is kept here; the model,
//! effort and mode are `configOptions` the agent lists and the client sets; Antigravity accepts a
//! second `session/prompt` mid-turn to steer a running turn, while OpenCode waits for the current
//! turn to end.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;

use chrono::{DateTime, TimeDelta, Utc};
use serde_json::{Map, Value, json};

use crate::agy_disk::{AgentDisk, AgyStep, NoAgentDisk, eq_ignore_case, file_name, millis, parse_utc, text, utf16_len, utf16_prefix};
use crate::agy_swarm::{AgyMember, AgyPost, AgySwarmNews, WORKING};
use crate::agy_times;
use crate::agy_watch::AgyNews;
use crate::chat_agent::{ChatAgent, ChatEffect, ChatEffectKind, ChatSeed};
use crate::chat_attachments;
use crate::chat_frames::{self, HistoryPage, SessionEntry};
use crate::chat_lines;
use crate::chat_names::{ChatNameStore, MemoryChatNames};
use crate::spec::HostRecord;

/// The providers whose chat is this translator, by the name the host record carries.
pub fn speaks(provider: &str) -> bool {
    provider == "Agy" || provider == "OpenCode"
}

/// What the pane calls the agent ("Message …").
pub fn name_of(provider: &str) -> &str {
    if provider == "Agy" { "Antigravity" } else { provider }
}

const REQUEST_PREFIX: &str = "acp-";
const ELICIT_PREFIX: &str = "acp-e-";
const ASK_TOOL: &str = "ask_question";
/// Antigravity's call that starts a subagent.
const SPAWN: &str = "invoke_subagent";
const WORKFLOW: &str = "run_workflow";
/// What a subagent with no role of its own is called.
const NO_ROLE: &str = "Subagent";
const KILLED: &str = "SUBAGENT_STATE_KILLED";
const COMMAND_OUTPUT: &str = "\nCommand output:\n";
const NEVER: DateTime<Utc> = DateTime::<Utc>::MIN_UTC;

/// How long a pause makes what the agent said unasked a message of the conversation.
pub(crate) const SAID_QUIET: TimeDelta = TimeDelta::seconds(2);
/// How long with nothing heard and no call running before work nobody asked for is taken to be over.
pub(crate) const WORK_QUIET: TimeDelta = TimeDelta::seconds(30);
/// How long work nobody asked for goes on with nothing heard when the agent still owes its words
/// (measured: 5 min 24 s while it compacted its context).
pub(crate) const STILL_QUIET: TimeDelta = TimeDelta::seconds(10 * 60);
/// How long a command left running is waited on.
pub(crate) const CALL_MOST: TimeDelta = TimeDelta::seconds(2 * 60 * 60);
/// A call that ends this soon after its turn did crossed with the end of the turn: nothing follows from it.
pub(crate) const CROSSED: TimeDelta = TimeDelta::seconds(2);
/// Antigravity answers `session/load` before a long replay is over (measured, 1.5.13); this much quiet ends it.
pub(crate) const REPLAY_QUIET: TimeDelta = TimeDelta::seconds(1);
/// How long a call and a subagent wait for each other (measured: the file is there 0.1 to 1.6 s after the call).
pub(crate) const SPAWN_WAIT: TimeDelta = TimeDelta::seconds(60);
/// How long a subagent that has not ended its turn is taken to be at work with nothing new on disk.
pub(crate) const HELPER_QUIET: TimeDelta = TimeDelta::seconds(30 * 60);
/// How many pages of conversations are asked for before the list is shown as it stands.
pub(crate) const LIST_PAGES: usize = 10;
pub(crate) const PAGE_BYTES: i64 = 256 * 1024;
pub(crate) const PAGE_LINES: usize = 400;

#[derive(Clone, Default)]
struct Pending {
    what: &'static str,
    request: String,
    tag: String,
    session: String,
    viewer_id: String,
    listed: Option<Vec<SessionEntry>>,
    page: usize,
}

impl Pending {
    fn of(what: &'static str) -> Self {
        Self { what, ..Self::default() }
    }
}

#[derive(Clone)]
struct Choice {
    value: String,
    name: String,
}

#[derive(Clone)]
struct ConfigOption {
    id: String,
    category: String,
    current: String,
    choices: Vec<Choice>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ElicitChoice {
    id: String,
    label: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ElicitQuestion {
    key: String,
    other_key: String,
    question: String,
    multi_select: bool,
    options: Vec<ElicitChoice>,
}

struct OpenRequest {
    id: Value,
    tool: String,
    options: Vec<(String, String)>,
    questions: Option<Vec<ElicitQuestion>>,
}

impl OpenRequest {
    fn is_elicit(&self) -> bool {
        self.questions.is_some()
    }
}

#[derive(Clone)]
struct Tool {
    id: String,
    title: String,
    kind: String,
    name: String,
    status: String,
    last_progress: String,
    last_streamed: String,
    input: Value,
    content: Value,
    output: Value,
    shown: bool,
    done: bool,
    /// When it was first shown, for one made by this process.
    at: DateTime<Utc>,
    /// A call that starts a subagent, counted once among those waiting for theirs to show up on disk.
    spawned: bool,
    /// Made by the process running now, not read back from an earlier one.
    live: bool,
}

impl Default for Tool {
    fn default() -> Self {
        Self {
            id: String::new(),
            title: String::new(),
            kind: String::new(),
            name: String::new(),
            status: String::new(),
            last_progress: String::new(),
            last_streamed: String::new(),
            input: Value::Null,
            content: Value::Null,
            output: Value::Null,
            shown: false,
            done: false,
            at: NEVER,
            spawned: false,
            live: false,
        }
    }
}

/// The calls of a conversation in the order they were first heard of: the ids a turn leaves running are said in that order.
#[derive(Clone, Default)]
struct Tools {
    list: Vec<Tool>,
    index: HashMap<String, usize>,
}

impl Tools {
    fn get(&self, id: &str) -> Option<&Tool> {
        self.index.get(id).map(|&i| &self.list[i])
    }

    fn position(&self, id: &str) -> Option<usize> {
        self.index.get(id).copied()
    }

    fn entry(&mut self, id: &str) -> usize {
        if let Some(&i) = self.index.get(id) {
            return i;
        }
        self.list.push(Tool { id: id.to_string(), ..Tool::default() });
        self.index.insert(id.to_string(), self.list.len() - 1);
        self.list.len() - 1
    }

    fn clear(&mut self) {
        self.list.clear();
        self.index.clear();
    }
}

/// A subagent the open conversation started in this process, under the call that started it.
/// Its file never says it is done (it stays alive to be spoken to again), so it is over when its
/// last step is words with no call: the end of a turn.
#[derive(Clone)]
struct Helper {
    id: String,
    call: String,
    tag: String,
    role: String,
    last: String,
    uses: i64,
    made: i64,
    /// Its turn has ended, or it was killed.
    over: bool,
    /// Viewers have been told it is at work, and not yet that it stopped.
    told: bool,
    from_workflow: bool,
    heard_at: DateTime<Utc>,
    open: VecDeque<String>,
}

impl Helper {
    fn new(id: &str, call: &str, role: &str, heard_at: DateTime<Utc>) -> Self {
        Self {
            id: id.to_string(),
            call: call.to_string(),
            tag: format!("sub-{}", id.get(..8).unwrap_or(id)),
            role: if role.is_empty() { NO_ROLE.to_string() } else { role.to_string() },
            last: String::new(),
            uses: 0,
            made: 0,
            over: false,
            told: false,
            from_workflow: false,
            heard_at,
            open: VecDeque::new(),
        }
    }
}

struct Unclaimed {
    subagent: crate::agy_disk::AgySubagent,
    steps: Vec<AgyStep>,
    at: DateTime<Utc>,
}

#[derive(Clone)]
struct PlacedPost {
    at: Option<DateTime<Utc>>,
    line: Vec<u8>,
}

struct SwarmLate {
    roster: Option<Vec<u8>>,
    posts: Vec<PlacedPost>,
    call: String,
}

struct PlacedLines {
    with: Vec<Vec<u8>>,
    roster: Option<Vec<u8>>,
    posts: Vec<PlacedPost>,
    call: String,
}

struct Reload {
    request: String,
    tag: String,
    before: HashMap<String, String>,
}

// ---- lines ----

fn bytes(v: &Value) -> Vec<u8> {
    serde_json::to_vec(v).unwrap_or_default()
}

fn durable(v: Value) -> ChatEffect {
    ChatEffect::durable(bytes(&v))
}

fn live(v: Value) -> ChatEffect {
    ChatEffect::live(bytes(&v))
}

fn frame(json: &str) -> ChatEffect {
    ChatEffect::frame(json.as_bytes().to_vec())
}

fn notify(method: &str, params: Value) -> ChatEffect {
    ChatEffect::to_cli(bytes(&json!({ "jsonrpc": "2.0", "method": method, "params": params })))
}

fn answer(id: &Value, result: Value) -> ChatEffect {
    ChatEffect::to_cli(bytes(&json!({ "jsonrpc": "2.0", "id": id, "result": result })))
}

fn cancelled() -> Value {
    json!({ "outcome": { "outcome": "cancelled" } })
}

fn line(mut v: Value, history: bool) -> Vec<u8> {
    if history && let Value::Object(map) = &mut v {
        map.insert("history".to_string(), Value::Bool(true));
    }
    bytes(&v)
}

fn assistant(id: &str, block: Value, history: bool, parent: Option<&str>) -> Vec<u8> {
    line(
        json!({ "type": "assistant", "uuid": id, "message": { "role": "assistant", "content": [block] }, "parent_tool_use_id": parent }),
        history,
    )
}

fn status(record: &mut HostRecord, status: &str, now: DateTime<Utc>) {
    if record.agent_status == status {
        return;
    }
    record.agent_status = status.to_string();
    record.status_at = Some(now);
}

/// The request id as a viewer names it: its raw JSON with the quotes of a string id trimmed.
fn raw_id(id: &Value) -> String {
    serde_json::to_string(id).unwrap_or_default().trim_matches('"').to_string()
}

fn obj(pairs: Vec<(&str, Value)>) -> Map<String, Value> {
    pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect()
}

/// A line's id, the call it is under (a subagent's line, or word of the subagent's task), and whether it is a message of the conversation itself.
fn shape(line: &[u8]) -> (String, String, bool) {
    let Ok(root) = serde_json::from_slice::<Value>(line) else {
        return (String::new(), String::new(), false);
    };
    let kind = text(&root, "type");
    let mut under = text(&root, "parent_tool_use_id");
    if under.is_empty() && kind == "system" {
        under = text(&root, "tool_use_id");
    }
    (text(&root, "uuid").to_string(), under.to_string(), (kind == "user" || kind == "assistant") && under.is_empty())
}

/// `Uri.EscapeDataString`: every byte outside the unreserved set as `%XX`.
fn escape_data_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// `Uri.UnescapeDataString`: `%XX` decoded where it makes text, anything else left as written.
fn unescape_data_string(s: &str) -> String {
    let raw = s.as_bytes();
    let mut out = Vec::with_capacity(raw.len());
    let mut i = 0;
    while i < raw.len() {
        if raw[i] == b'%'
            && i + 2 < raw.len()
            && let (Some(h), Some(l)) = ((raw[i + 1] as char).to_digit(16), (raw[i + 2] as char).to_digit(16))
        {
            out.push((h * 16 + l) as u8);
            i += 3;
            continue;
        }
        out.push(raw[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| s.to_string())
}

fn resource_name(uri: &str) -> String {
    if uri.trim().is_empty() {
        return String::new();
    }
    let tail = uri.rfind('/').map_or(uri, |slash| &uri[slash + 1..]);
    unescape_data_string(tail)
}

/// What was said to the agent, as a viewer reads it: the words, and pictures, documents, or audio without their bytes.
fn user_line(id: &str, prompt: &Value, history: bool) -> Vec<u8> {
    let mut blocks: Vec<Value> = Vec::new();
    let mut said = String::new();
    for block in prompt.as_array().into_iter().flatten() {
        match text(block, "type") {
            "text" => {
                let (clean, docs) = chat_attachments::extract_references(text(block, "text"));
                if !clean.is_empty() {
                    if !said.is_empty() {
                        said.push('\n');
                    }
                    said.push_str(&clean);
                }
                for name in docs {
                    blocks.push(json!({ "type": "document", "title": name, "source": { "type": "base64", "media_type": "application/pdf", "data": "", "omitted": 1 } }));
                }
            }
            kind @ ("image" | "audio") => blocks.push(json!({
                "type": kind,
                "source": { "type": "base64", "media_type": text(block, "mimeType"), "data": "", "omitted": utf16_len(text(block, "data")) },
            })),
            "resource" => {
                let Some(res) = block.get("resource") else { continue };
                let name = resource_name(text(res, "uri"));
                let mime = text(res, "mimeType");
                blocks.push(json!({
                    "type": "document",
                    "title": if name.is_empty() { "document.pdf" } else { name.as_str() },
                    "source": { "type": "base64", "media_type": if mime.is_empty() { "application/pdf" } else { mime }, "data": "", "omitted": utf16_len(text(res, "blob")) },
                }));
            }
            _ => {}
        }
    }
    let content = if blocks.is_empty() {
        Value::String(said)
    } else {
        if !said.is_empty() {
            blocks.insert(0, json!({ "type": "text", "text": said }));
        }
        Value::Array(blocks)
    };
    line(json!({ "type": "user", "uuid": id, "isReplay": true, "message": { "role": "user", "content": content }, "parent_tool_use_id": null }), history)
}

fn short(said: &str) -> String {
    let line = chat_frames::one_line(said);
    if utf16_len(&line) > 60 { format!("{}…", utf16_prefix(&line, 59).trim_end()) } else { line }
}

fn first_text(prompt: &Value) -> String {
    let mut fallback: Option<String> = None;
    for block in prompt.as_array().into_iter().flatten() {
        let kind = text(block, "type");
        if kind == "text" && !text(block, "text").is_empty() {
            let (clean, docs) = chat_attachments::extract_references(text(block, "text"));
            if !clean.is_empty() {
                return clean;
            }
            if fallback.is_none() && !docs.is_empty() {
                fallback = Some(docs[0].clone());
            }
        } else if kind == "resource"
            && fallback.is_none()
            && let Some(res) = block.get("resource")
        {
            let name = resource_name(text(res, "uri"));
            if !name.is_empty() {
                fallback = Some(name);
            }
        }
    }
    fallback.unwrap_or_default()
}

/// What was first said in replayed lines, for a conversation the agent gave no name.
fn first_said(lines: &[Vec<u8>]) -> String {
    for l in lines {
        let Ok(root) = serde_json::from_slice::<Value>(l) else { continue };
        if text(&root, "type") != "user" {
            continue;
        }
        let Some(content) = root.get("message").and_then(|m| m.get("content")) else { continue };
        if let Some(said) = content.as_str() {
            return said.to_string();
        }
        if let Some(blocks) = content.as_array() {
            for block in blocks {
                if text(block, "type") == "text" && !text(block, "text").is_empty() {
                    return text(block, "text").to_string();
                }
            }
        }
    }
    String::new()
}

// ---- tool calls ----

/// The agent's own name for a call is its implementation's ("run_command", "shell"); the protocol's kind says what it is to a reader.
fn name_of_tool(tool: &Tool) -> String {
    match tool.name.as_str() {
        SPAWN => return "Agent".to_string(),
        WORKFLOW => return "Workflow".to_string(),
        ASK_TOOL => return "AskUserQuestion".to_string(),
        _ => {}
    }
    let known = match tool.kind.as_str() {
        "execute" => "Shell",
        "edit" => "Edit",
        "read" => "Read",
        "search" => "Search",
        "delete" => "Delete",
        "move" => "Move",
        "fetch" => "Fetch",
        "think" => "Think",
        _ => "",
    };
    if !known.is_empty() {
        return known.to_string();
    }
    let mut chars = tool.name.chars();
    match chars.next() {
        Some(first) => {
            let mut upper = first.to_uppercase();
            let head = if upper.len() == 1 { upper.next().unwrap_or(first) } else { first };
            format!("{head}{}", chars.as_str().replace('_', " "))
        }
        None if !tool.title.is_empty() => tool.title.clone(),
        None => "Tool".to_string(),
    }
}

fn raw_of<'a>(input: &'a Value, names: &[&str]) -> &'a str {
    let Some(o) = input.as_object() else { return "" };
    o.iter()
        .find(|(k, v)| v.is_string() && names.iter().any(|n| eq_ignore_case(k, n)))
        .and_then(|(_, v)| v.as_str())
        .unwrap_or("")
}

fn has_of(input: &Value, names: &[&str]) -> bool {
    input.as_object().is_some_and(|o| o.iter().any(|(k, v)| v.is_string() && names.iter().any(|n| eq_ignore_case(k, n))))
}

/// What the call was given, under the names the pane reads. Each agent names its tools' inputs its
/// own way, so they are read by meaning, and an edit the agent describes only as a diff is read from the diff.
fn input_of(tool: &Tool) -> Map<String, Value> {
    let raw = |names: &[&str]| raw_of(&tool.input, names).to_string();
    if tool.name == SPAWN {
        let role = raw(&["Role"]);
        return obj(vec![
            ("description", json!(if role.is_empty() { NO_ROLE.to_string() } else { role })),
            ("prompt", json!(raw(&["Prompt"]))),
            ("subagent_type", json!(raw(&["TypeName"]))),
        ]);
    }
    if tool.name == WORKFLOW {
        let description = raw(&["Description"]);
        let mut wf = obj(vec![("description", json!(if description.is_empty() { tool.title.clone() } else { description }))]);
        let script = raw(&["ScriptPath"]);
        if !script.is_empty() {
            wf.insert("file_path".to_string(), json!(script));
        }
        return wf;
    }
    if tool.name == ASK_TOOL
        && let Some(asked) = ask_input(&tool.input)
    {
        return asked;
    }
    let command = raw(&["command", "CommandLine", "cmd"]);
    let path = raw(&["path", "file_path", "filePath", "AbsolutePath", "TargetFile", "file"]);
    if !command.is_empty() {
        let summary = raw(&["toolSummary"]).trim().to_string();
        return if summary.is_empty() {
            obj(vec![("command", json!(command))])
        } else {
            obj(vec![("command", json!(command)), ("summary", json!(summary))])
        };
    }
    let old_names = ["oldString", "old_string", "Target", "oldText"];
    let new_names = ["newString", "new_string", "Replacement", "newText"];
    if has_of(&tool.input, &old_names) && has_of(&tool.input, &new_names) {
        return obj(vec![("file_path", json!(path)), ("old_string", json!(raw(&old_names))), ("new_string", json!(raw(&new_names)))]);
    }
    let content_names = ["content", "CodeContent", "text"];
    if !path.is_empty() && has_of(&tool.input, &content_names) {
        return obj(vec![("file_path", json!(path)), ("content", json!(raw(&content_names)))]);
    }
    for part in tool.content.as_array().into_iter().flatten() {
        if text(part, "type") == "diff" {
            let changed = text(part, "path");
            return obj(vec![
                ("file_path", json!(if changed.is_empty() { path.as_str() } else { changed })),
                ("old_string", json!(text(part, "oldText"))),
                ("new_string", json!(text(part, "newText"))),
            ]);
        }
    }
    if !path.is_empty() {
        return obj(vec![("file_path", json!(path))]);
    }
    let pattern = raw(&["pattern", "query", "Query", "SearchPattern"]);
    if !pattern.is_empty() {
        return obj(vec![("pattern", json!(pattern))]);
    }
    let url = raw(&["url", "Url"]);
    if !url.is_empty() {
        return obj(vec![("url", json!(url))]);
    }
    obj(vec![("description", json!(tool.title))])
}

/// What the call came back with: its text content, else whatever the agent calls its output.
fn result_of(tool: &Tool) -> String {
    let parts: Vec<&str> = tool
        .content
        .as_array()
        .into_iter()
        .flatten()
        .filter(|part| text(part, "type") == "content")
        .filter_map(|part| part.get("content").map(|inner| text(inner, "text")))
        .filter(|t| !t.is_empty())
        .collect();
    let output = if !parts.is_empty() {
        parts.join("\n")
    } else if let Some(said) = tool.output.as_str() {
        said.to_string()
    } else {
        text(&tool.output, "output").to_string()
    };
    if output.starts_with("Created At:")
        && let Some(at) = output.find(COMMAND_OUTPUT)
    {
        return output[at + COMMAND_OUTPUT.len()..].to_string();
    }
    output
}

fn int32(v: &Value) -> Option<i32> {
    v.as_i64().and_then(|n| i32::try_from(n).ok())
}

/// A call the agent calls finished can still have failed: a command says so by how it exited.
fn failed(tool: &Tool) -> bool {
    if tool.status == "failed" {
        return true;
    }
    let Some(output) = tool.output.as_object() else { return false };
    for name in ["exit_code", "exitCode"] {
        if let Some(exit) = output.get(name).and_then(int32) {
            return exit != 0;
        }
    }
    output.get("metadata").and_then(|m| m.get("exit")).and_then(int32).is_some_and(|left| left != 0)
}

fn content_text(content: &Value) -> String {
    let mut parts = Vec::new();
    for part in content.as_array().into_iter().flatten() {
        if text(part, "type") == "content"
            && let Some(inner) = part.get("content")
            && text(inner, "type") == "text"
            && !text(inner, "text").is_empty()
        {
            parts.push(text(inner, "text"));
        } else if text(part, "type") == "text" && !text(part, "text").is_empty() {
            parts.push(text(part, "text"));
        }
    }
    parts.join("\n")
}

fn emit_live_tool_progress(tool: &mut Tool, effects: &mut Vec<ChatEffect>) {
    if !tool.title.is_empty() && tool.title != tool.last_progress {
        tool.last_progress = tool.title.clone();
        effects.push(live(json!({ "type": "system", "subtype": "tool_progress", "tool_use_id": tool.id, "message": tool.title })));
    }
    let said = content_text(&tool.content);
    if !said.is_empty() && said != tool.last_streamed {
        let delta = match said.strip_prefix(tool.last_streamed.as_str()) {
            Some(rest) if !tool.last_streamed.is_empty() => rest.to_string(),
            _ => said.clone(),
        };
        tool.last_streamed = said;
        if !delta.is_empty() {
            effects.push(live(json!({ "type": "system", "subtype": "tool_output_delta", "tool_use_id": tool.id, "delta": delta })));
        }
    }
}

/// The option that says what the viewer chose: the agent names its own options, each of a known kind.
fn chosen(options: &[(String, String)], allow: bool, always: bool) -> Value {
    let kinds: [&str; 2] = if allow {
        if always { ["allow_always", "allow_once"] } else { ["allow_once", "allow_always"] }
    } else {
        ["reject_once", "reject_always"]
    };
    for kind in kinds {
        if let Some((id, _)) = options.iter().find(|(_, k)| k == kind)
            && !id.is_empty()
        {
            return json!({ "outcome": { "outcome": "selected", "optionId": id } });
        }
    }
    cancelled()
}

// ---- questions ----

/// An agent's `ask_question` call input turned into the `AskUserQuestion` shape the pane renders.
fn ask_input(raw: &Value) -> Option<Map<String, Value>> {
    let list = raw.as_object()?.get("questions")?.as_array()?;
    let mut questions = Vec::new();
    for item in list {
        if !item.is_object() {
            continue;
        }
        let q = text(item, "question");
        let multi = item.get("is_multi_select") == Some(&Value::Bool(true)) || item.get("multiSelect") == Some(&Value::Bool(true));
        let mut options = Vec::new();
        for opt in item.get("options").and_then(Value::as_array).into_iter().flatten() {
            if let Some(label) = opt.as_str() {
                if !label.is_empty() {
                    options.push(json!({ "label": label, "description": "" }));
                }
            } else if opt.is_object() && !text(opt, "label").is_empty() {
                options.push(json!({ "label": text(opt, "label"), "description": text(opt, "description") }));
            }
        }
        if !q.is_empty() || !options.is_empty() {
            questions.push(json!({ "question": q, "multiSelect": multi, "options": options }));
        }
    }
    if questions.is_empty() { None } else { Some(obj(vec![("questions", Value::Array(questions))])) }
}

/// Whether a schema key names a numbered question (`q3`), its number, and whether it is a write-in field (`…_other`).
fn question_index(key: &str) -> (bool, i32, bool) {
    if key.len() < 2 || !key.starts_with('q') {
        return (false, 0, false);
    }
    let mut rest = &key[1..];
    let other = rest.ends_with("_other");
    if other {
        rest = &rest[..rest.len() - "_other".len()];
    }
    let index = if !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()) { rest.parse::<i32>().ok() } else { None };
    (index.is_some(), index.unwrap_or(0), other)
}

fn read_choices(array: &[Value], into: &mut Vec<ElicitChoice>) {
    for item in array {
        if !item.is_object() {
            continue;
        }
        let mut id = text(item, "const").to_string();
        let mut label = text(item, "title").to_string();
        if label.is_empty() {
            label = id.clone();
        }
        if id.is_empty() {
            id = label.clone();
        }
        if !id.is_empty() {
            into.push(ElicitChoice { id, label });
        }
    }
}

fn read_enum(array: &[Value], into: &mut Vec<ElicitChoice>) {
    for item in array {
        if let Some(val) = item.as_str()
            && !val.is_empty()
        {
            into.push(ElicitChoice { id: val.to_string(), label: val.to_string() });
        }
    }
}

const OTHER_PREFIX: &str = "Optional free-form answer to: ";

fn parse_elicitation(p: &Value) -> Vec<ElicitQuestion> {
    let Some(props) = p.get("requestedSchema").filter(|s| s.is_object()).and_then(|s| s.get("properties")).and_then(Value::as_object) else {
        return Vec::new();
    };
    let paired: HashSet<&str> = props
        .keys()
        .filter(|name| name.strip_suffix("_other").is_some_and(|stem| props.contains_key(stem)))
        .map(String::as_str)
        .collect();
    let mut numbered: Vec<(i32, ElicitQuestion)> = Vec::new();
    let mut extra = Vec::new();
    for (name, prop) in props {
        if paired.contains(name.as_str()) || !prop.is_object() {
            continue;
        }
        let (is_numbered, index, standalone_other) = question_index(name);
        let paired_key = format!("{name}_other");
        let other_key = if standalone_other {
            name.clone()
        } else if props.contains_key(&paired_key) {
            paired_key
        } else {
            String::new()
        };
        let key = if standalone_other { String::new() } else { name.clone() };
        let title = text(prop, "title");
        let desc = text(prop, "description");
        let question = if standalone_other {
            if let Some(rest) = desc.strip_prefix(OTHER_PREFIX) {
                rest.trim().to_string()
            } else if !title.is_empty() && !eq_ignore_case(title, "Other") {
                title.to_string()
            } else if !desc.is_empty() {
                desc.to_string()
            } else {
                name.clone()
            }
        } else if !title.is_empty() {
            title.to_string()
        } else if !desc.is_empty() {
            desc.to_string()
        } else {
            name.clone()
        };
        let mut multi = text(prop, "type") == "array";
        let mut choices = Vec::new();
        if !standalone_other {
            if let Some(Value::Array(one_of)) = prop.get("oneOf") {
                read_choices(one_of, &mut choices);
            } else if let Some(items) = prop.get("items").filter(|i| i.is_object()) {
                multi = true;
                if let Some(Value::Array(any_of)) = items.get("anyOf") {
                    read_choices(any_of, &mut choices);
                } else if let Some(Value::Array(one_of)) = items.get("oneOf") {
                    read_choices(one_of, &mut choices);
                } else if let Some(Value::Array(listed)) = items.get("enum") {
                    read_enum(listed, &mut choices);
                }
            } else if let Some(Value::Array(listed)) = prop.get("enum") {
                read_enum(listed, &mut choices);
            }
        }
        let q = ElicitQuestion { key, other_key, question, multi_select: multi, options: choices };
        if is_numbered {
            numbered.push((index, q));
        } else {
            extra.push(q);
        }
    }
    numbered.sort_by_key(|(index, _)| *index);
    numbered.into_iter().map(|(_, q)| q).chain(extra).collect()
}

fn resolve_option_id(options: &[ElicitChoice], value: &str) -> String {
    options.iter().find(|o| o.id == value || o.label == value).map_or_else(|| value.to_string(), |o| o.id.clone())
}

fn starts_with_option(said: &str, candidate: &str) -> bool {
    !candidate.is_empty() && said.starts_with(candidate) && (said.len() == candidate.len() || said[candidate.len()..].starts_with(", "))
}

/// Turn a viewer's `AskUserQuestion` answer back into an ACP `CreateElicitationResult`.
fn elicit_accept(questions: &[ElicitQuestion], answer: &Value) -> Value {
    let mut content = Map::new();
    let Some(updated) = answer.get("updatedInput").filter(|u| u.is_object()) else {
        return json!({ "action": "accept", "content": content });
    };
    if let Some(elicit) = updated.get("elicit").filter(|e| e.is_object()) {
        for q in questions {
            if !q.key.is_empty()
                && let Some(picked) = elicit.get(&q.key)
            {
                if q.multi_select && picked.is_array() {
                    let ids: Vec<String> = picked
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_str)
                        .filter(|v| !v.is_empty())
                        .map(|v| resolve_option_id(&q.options, v))
                        .collect();
                    if !ids.is_empty() {
                        content.insert(q.key.clone(), json!(ids));
                    }
                } else if !q.multi_select
                    && let Some(single) = picked.as_str()
                    && !single.is_empty()
                {
                    let value = if q.options.is_empty() { single.trim().to_string() } else { resolve_option_id(&q.options, single) };
                    content.insert(q.key.clone(), json!(value));
                }
            }
            if !q.other_key.is_empty()
                && let Some(other) = elicit.get(&q.other_key).and_then(Value::as_str)
                && !other.trim().is_empty()
            {
                content.insert(q.other_key.clone(), json!(other.trim()));
            }
        }
        return json!({ "action": "accept", "content": content });
    }
    if let Some(answers) = updated.get("answers").filter(|a| a.is_object()) {
        for q in questions {
            let raw = text(answers, &q.question).trim();
            if raw.is_empty() {
                continue;
            }
            if q.options.is_empty() {
                let target = if q.other_key.is_empty() { &q.key } else { &q.other_key };
                if !target.is_empty() {
                    content.insert(target.clone(), json!(raw));
                }
                continue;
            }
            if !q.multi_select {
                if let Some(hit) = q.options.iter().find(|o| o.label == raw || o.id == raw)
                    && !q.key.is_empty()
                {
                    content.insert(q.key.clone(), json!(hit.id));
                } else if !q.other_key.is_empty() {
                    content.insert(q.other_key.clone(), json!(raw));
                } else if !q.key.is_empty() {
                    content.insert(q.key.clone(), json!(raw));
                }
                continue;
            }
            let mut ids = Vec::new();
            let mut other_text = String::new();
            let mut by_length: Vec<&ElicitChoice> = q.options.iter().collect();
            by_length.sort_by_key(|o| std::cmp::Reverse(utf16_len(&o.label)));
            let mut rest = raw;
            while !rest.is_empty() {
                let mut hit: Option<(&ElicitChoice, usize)> = None;
                for opt in &by_length {
                    if starts_with_option(rest, &opt.label) {
                        hit = Some((opt, opt.label.len()));
                        break;
                    }
                    if starts_with_option(rest, &opt.id) {
                        hit = Some((opt, opt.id.len()));
                        break;
                    }
                }
                let Some((opt, length)) = hit else {
                    other_text = rest.trim().to_string();
                    break;
                };
                ids.push(opt.id.clone());
                rest = &rest[length..];
                match rest.strip_prefix(", ") {
                    Some(after) => rest = after,
                    None => break,
                }
            }
            if !ids.is_empty() && !q.key.is_empty() {
                content.insert(q.key.clone(), json!(ids));
            }
            if !other_text.is_empty() && !q.other_key.is_empty() {
                content.insert(q.other_key.clone(), json!(other_text));
            }
        }
    }
    json!({ "action": "accept", "content": content })
}

// ---- subagents ----

/// The names Antigravity's transcript gives its tools, as kinds the protocol would have said. Only the ones measured.
fn kind_of(name: &str) -> &'static str {
    match name {
        "run_command" => "execute",
        "write_file" | "edit_file" => "edit",
        _ => "other",
    }
}

/// The one thing a call was given that says what it is about.
fn brief(input: &Map<String, Value>) -> String {
    for name in ["summary", "command", "file_path", "pattern", "url", "description"] {
        if let Some(said) = input.get(name).and_then(Value::as_str)
            && !said.is_empty()
        {
            return utf16_prefix(said, 80).to_string();
        }
    }
    String::new()
}

/// What a step came back with, without the lines Antigravity heads it with (when it began and ended, repeated).
fn unwrapped(content: &str) -> String {
    if content.starts_with("Created At:")
        && let Some(at) = content.find(COMMAND_OUTPUT)
    {
        return content[at + COMMAND_OUTPUT.len()..].to_string();
    }
    let mut start = 0;
    while start < content.len() {
        let end = content[start..].find('\n').map(|i| start + i);
        let said = match end {
            Some(e) => &content[start..e],
            None => &content[start..],
        };
        if !said.starts_with("Created At:") && !said.starts_with("Completed At:") {
            break;
        }
        start = end.map_or(content.len(), |e| e + 1);
    }
    content[start..].to_string()
}

fn task_line(helper: &Helper, subtype: &str, history: bool, more: Value) -> Vec<u8> {
    let mut l = obj(vec![
        ("type", json!("system")),
        ("subtype", json!(subtype)),
        ("tool_use_id", json!(helper.call)),
        ("task_id", json!(helper.id)),
    ]);
    if let Value::Object(more) = more {
        for (name, value) in more {
            l.insert(name, value);
        }
    }
    line(Value::Object(l), history)
}

/// A subagent's steps as lines under the call that started it, with the task lines that say it is
/// at work, how far along, and that it has stopped. Its thinking and the messages it is sent are not shown.
fn walked(helper: &mut Helper, steps: &[AgyStep], state: &str, now: DateTime<Utc>, history: bool) -> Vec<Vec<u8>> {
    let mut lines = Vec::new();
    let mut moved = false;
    for step in steps {
        helper.heard_at = now;
        let at = |l: Vec<u8>| match step.at {
            Some(when) if history => chat_lines::stamped(&l, when),
            _ => l,
        };
        if step.kind == AgyStep::PLANNER {
            let said = !step.content.trim().is_empty();
            helper.open.clear();
            if said {
                helper.made += 1;
                let id = format!("{}-{}", helper.tag, helper.made);
                lines.push(at(assistant(&id, json!({ "type": "text", "text": step.content }), history, Some(&helper.call))));
            }
            for made in &step.calls {
                let about = made.args.iter().map(|(_, v)| v.as_str()).find(|v| !v.is_empty()).unwrap_or("");
                helper.made += 1;
                let args: Map<String, Value> = made.args.iter().map(|(k, v)| (k.clone(), json!(v))).collect();
                let tool = Tool {
                    id: format!("{}-{}", helper.tag, helper.made),
                    name: made.name.clone(),
                    title: utf16_prefix(about, 120).to_string(),
                    kind: kind_of(&made.name).to_string(),
                    input: Value::Object(args),
                    ..Tool::default()
                };
                let input = input_of(&tool);
                helper.open.push_back(tool.id.clone());
                helper.uses += 1;
                let step_brief = format!("{} {}", name_of_tool(&tool), brief(&input)).trim().to_string();
                helper.last = if helper.from_workflow { format!("{}: {step_brief}", helper.role) } else { step_brief };
                lines.push(at(assistant(
                    &tool.id,
                    json!({ "type": "tool_use", "id": tool.id, "name": name_of_tool(&tool), "input": input }),
                    history,
                    Some(&helper.call),
                )));
                moved = true;
            }
            helper.over = said && step.calls.is_empty();
        } else {
            helper.over = false;
            if step.kind != AgyStep::OUTCOME {
                continue;
            }
            let Some(id) = helper.open.pop_front() else { continue };
            lines.push(at(line(
                json!({
                    "type": "user",
                    "uuid": format!("{id}:r"),
                    "message": { "role": "user", "content": [{ "type": "tool_result", "tool_use_id": id, "content": unwrapped(&step.content), "is_error": false }] },
                    "parent_tool_use_id": helper.call,
                }),
                history,
            )));
            moved = true;
        }
    }
    if state == KILLED {
        helper.over = true;
    }
    if !helper.told && (!helper.over || !lines.is_empty()) {
        helper.told = true;
        lines.insert(0, task_line(helper, "task_started", history, json!({ "description": helper.role, "is_backgrounded": true })));
    }
    if moved && helper.told {
        lines.push(task_line(helper, "task_progress", history, json!({ "description": helper.last, "usage": { "tool_uses": helper.uses } })));
    }
    if helper.over && helper.told {
        helper.told = false;
        lines.push(task_line(helper, "task_notification", history, json!({ "status": if state == KILLED { "stopped" } else { "completed" } })));
    }
    lines
}

// ---- swarm ----

fn roster_of(title: &str, members: &[AgyMember]) -> Value {
    let members: Vec<Value> = members
        .iter()
        .map(|m| json!({ "name": m.name, "role": m.role, "state": m.state, "activity": m.activity, "steps": m.steps, "failed": m.failed }))
        .collect();
    json!({ "type": "system", "subtype": "swarm_roster", "title": title, "members": members })
}

fn post_line(post: &AgyPost, history: bool) -> Vec<u8> {
    let mut l = obj(vec![
        ("type", json!("system")),
        ("subtype", json!("swarm_post")),
        ("seq", json!(post.seq)),
        ("agent", json!(post.agent)),
        ("text", json!(post.text)),
    ]);
    if let Some(at) = post.at {
        l.insert("timestamp".to_string(), json!(millis(at)));
    }
    line(Value::Object(l), history)
}

/// The swarm's roster and posts put among a conversation's lines: the roster where the swarm was set
/// up, each post ahead of the first message of the conversation said after it. Unless `keep_end`,
/// what would go after the last line is handed back instead of placed.
fn placed(lines: Vec<Vec<u8>>, roster: Option<Vec<u8>>, posts: Vec<PlacedPost>, call: &str, keep_end: bool) -> PlacedLines {
    let mut call = call.to_string();
    let mut shapes: Vec<(bool, Option<DateTime<Utc>>)> = Vec::with_capacity(lines.len());
    let mut set_up: Option<usize> = None;
    for (i, l) in lines.iter().enumerate() {
        let root = serde_json::from_slice::<Value>(l).unwrap_or(Value::Null);
        let (id, _, top) = shape(l);
        shapes.push((top, parse_utc(text(&root, "timestamp"))));
        if set_up.is_some() {
            continue;
        }
        if !call.is_empty() {
            set_up = Some(if id == format!("{call}:r") { i + 1 } else { i });
            continue;
        }
        if top
            && text(&root, "type") == "assistant"
            && let Some(Value::Array(content)) = root.get("message").and_then(|m| m.get("content"))
        {
            for block in content {
                if call.is_empty() && text(block, "type") == "tool_use" && text(block, "name") == "Swarm" {
                    call = text(block, "id").to_string();
                }
            }
        }
    }
    let count = lines.len();
    if set_up.is_none() && !call.is_empty() {
        set_up = Some(count);
    }
    let mut slots: Vec<Vec<Vec<u8>>> = vec![Vec::new(); count + 1];
    let mut places = Vec::with_capacity(posts.len());
    let mut from = set_up.unwrap_or(0);
    for post in &posts {
        let mut i = from;
        match post.at {
            Some(said) => {
                while i < count && !(shapes[i].0 && shapes[i].1.is_some_and(|at| at > said)) {
                    i += 1;
                }
            }
            None => i = count,
        }
        from = i;
        places.push(i);
    }
    let mut roster_left = None;
    if let Some(roster) = roster {
        let at = set_up.or_else(|| places.first().copied()).unwrap_or(count);
        if at == count && !keep_end {
            roster_left = Some(roster);
        } else {
            slots[at].push(roster);
        }
    }
    let mut posts_left = Vec::new();
    for (post, at) in posts.into_iter().zip(places) {
        if at == count && !keep_end {
            posts_left.push(post);
        } else {
            slots[at].push(post.line);
        }
    }
    let mut with = Vec::with_capacity(count + slots.iter().map(Vec::len).sum::<usize>());
    let mut lines = lines.into_iter();
    for slot in slots {
        with.extend(slot);
        if let Some(l) = lines.next() {
            with.push(l);
        }
    }
    PlacedLines { with, roster: roster_left, posts: posts_left, call }
}

/// The translator for one chat host: a pure state machine that turns lines into effects.
pub struct AcpChat {
    provider: String,
    cwd: String,
    attachments_dir: Option<PathBuf>,
    budget: usize,
    pending: HashMap<i64, Pending>,
    open: Vec<(String, OpenRequest)>,
    deferred_elicit: Vec<(Value, Value)>,
    /// A viewer asked for the turn to stop, and the agent has not yet said it did.
    stopping: bool,
    /// The agent would not open a session, and has not been asked again.
    unopened: bool,
    tools: Tools,
    titles: HashMap<String, String>,
    waiting: Vec<Value>,
    replay: Vec<Vec<u8>>,
    run: String,
    options: Vec<ConfigOption>,
    commands: Value,
    next: i64,
    made: i64,
    session: String,
    resume_id: String,
    catalog: String,
    run_kind: String,
    run_id: String,
    want_model: String,
    want_effort: String,
    want_mode: String,
    /// The conversation being reopened: until the agent answers, its updates are the past being replayed.
    loading: Option<String>,
    prompts: i32,
    configuring: i32,
    can_list: bool,
    can_load: bool,
    can_audio: bool,
    can_embedded: bool,
    can_fork: bool,
    titled: bool,
    /// The agent can be attached to a conversation again without replaying it (`session/resume`).
    can_resume: bool,
    /// The open conversation is being attached to again and the agent has not answered.
    resuming: bool,
    reload: Option<Reload>,
    replay_used: i64,
    replay_window: i64,
    heard_at: DateTime<Utc>,
    /// The agent is working with no turn of ours running (measured, Antigravity 1.5.13: calls and a
    /// closing message 20 s to minutes after `end_turn`).
    unasked: bool,
    /// The agent has yet to speak: it made a call or was thinking, and has said nothing since.
    owes: bool,
    turn_ended: DateTime<Utc>,
    names: Box<dyn ChatNameStore>,
    /// The name given to the conversation open now, or empty: nothing the agent calls it replaces one.
    given: String,
    disk: Box<dyn AgentDisk>,
    /// The open conversation's calls, while another conversation is being read to move to.
    held: Option<Tools>,
    /// More of a just-opened conversation's past may still be arriving (see `REPLAY_QUIET`).
    tailing: bool,
    tail_at: DateTime<Utc>,
    tail: Vec<Vec<u8>>,
    /// What was replayed before the answer, and how many lines it made once given its times.
    first: Option<Vec<Vec<u8>>>,
    first_timed: usize,
    line_ids: HashSet<String>,
    /// Every line of the open conversation, oldest first: what an earlier page is read from.
    log: Vec<Vec<u8>>,
    log_shape: Vec<(String, String, bool)>,
    log_bytes: i64,
    opening: Option<Vec<Vec<u8>>>,
    /// The most the log holds. Past it the oldest lines go, and there is no page before them.
    pub(crate) log_most: i64,
    spawns: Vec<(String, DateTime<Utc>)>,
    workflows: Vec<String>,
    unclaimed: Vec<Unclaimed>,
    strangers: HashSet<String>,
    helpers: HashMap<String, Helper>,
    posted: i64,
    roster: String,
    members: Vec<AgyMember>,
    swarm_late: Option<SwarmLate>,
}

impl AcpChat {
    pub fn new(provider: &str, cwd: &str, session: &str, model: &str, effort: &str, mode: &str) -> Self {
        Self {
            provider: provider.to_string(),
            cwd: cwd.to_string(),
            attachments_dir: None,
            budget: 2 * 1024 * 1024,
            pending: HashMap::new(),
            open: Vec::new(),
            deferred_elicit: Vec::new(),
            stopping: false,
            unopened: false,
            tools: Tools::default(),
            titles: HashMap::new(),
            waiting: Vec::new(),
            replay: Vec::new(),
            run: String::new(),
            options: Vec::new(),
            commands: Value::Array(Vec::new()),
            next: 1,
            made: 0,
            session: String::new(),
            resume_id: session.to_string(),
            catalog: String::new(),
            run_kind: String::new(),
            run_id: String::new(),
            want_model: model.to_string(),
            want_effort: effort.to_string(),
            want_mode: mode.to_string(),
            loading: None,
            prompts: 0,
            configuring: 0,
            can_list: false,
            can_load: false,
            can_audio: false,
            can_embedded: false,
            can_fork: false,
            titled: false,
            can_resume: false,
            resuming: false,
            reload: None,
            replay_used: 0,
            replay_window: 0,
            heard_at: NEVER,
            unasked: false,
            owes: false,
            turn_ended: NEVER,
            names: Box::new(MemoryChatNames::default()),
            given: String::new(),
            disk: Box::new(NoAgentDisk),
            held: None,
            tailing: false,
            tail_at: NEVER,
            tail: Vec::new(),
            first: None,
            first_timed: 0,
            line_ids: HashSet::new(),
            log: Vec::new(),
            log_shape: Vec::new(),
            log_bytes: 0,
            opening: None,
            log_most: 64 * 1024 * 1024,
            spawns: Vec::new(),
            workflows: Vec::new(),
            unclaimed: Vec::new(),
            strangers: HashSet::new(),
            helpers: HashMap::new(),
            posted: i64::MIN,
            roster: String::new(),
            members: Vec::new(),
            swarm_late: None,
        }
    }

    /// The most of the conversation the scrollback holds, in bytes.
    pub fn with_budget(mut self, budget: usize) -> Self {
        self.budget = budget;
        self
    }

    /// Where the names given to conversations are kept: the protocol has no rename.
    pub fn with_names(mut self, names: Box<dyn ChatNameStore>) -> Self {
        self.names = names;
        self
    }

    /// What the agent keeps on disk about a conversation, where its protocol does not say it.
    pub fn with_disk(mut self, disk: Box<dyn AgentDisk>) -> Self {
        self.disk = disk;
        self
    }

    /// Where a PDF is saved for an agent that cannot take one inline.
    pub fn with_attachments_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.attachments_dir = Some(dir.into());
        self
    }

    pub fn speaks(provider: &str) -> bool {
        speaks(provider)
    }

    pub fn name_of(provider: &str) -> &str {
        name_of(provider)
    }

    /// Whether attaching to the open conversation again makes the agent read its commands and skills
    /// from disk and say them. Measured: Antigravity 1.5.13 does; OpenCode 2.2.6 answers with the list it already had.
    pub(crate) fn rereads_commands(provider: &str) -> bool {
        provider == "Agy"
    }

    /// Whether two spellings name one folder: agents write a Windows path as given, lower-cased, or as `/C:/…`.
    pub(crate) fn same_folder(a: &str, b: &str) -> bool {
        eq_ignore_case(&folder(a), &folder(b))
    }

    /// A session id as an agent may write one (a UUID for Antigravity, `ses_…` for OpenCode): short and plain, since it goes back to the agent as is.
    pub(crate) fn is_session_id(id: &str) -> bool {
        !id.is_empty() && id.len() <= 128 && id.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    }

    /// What the open conversation's subagents and swarm wrote to disk since the last look.
    pub fn outside(&mut self, news: AgyNews, record: &mut HostRecord, now: DateTime<Utc>) -> Vec<ChatEffect> {
        let effects = self.seen(news, record, now);
        self.logged(effects, now)
    }

    fn prompting(&self) -> bool {
        self.prompts > 0
    }

    fn native_pdf(&self) -> bool {
        self.provider == "Agy" && self.can_audio && self.can_embedded
    }

    fn can_steer(&self) -> bool {
        self.provider == "Agy"
    }

    fn can_reload(&self) -> bool {
        self.can_resume && Self::rereads_commands(&self.provider)
    }

    fn can_send_now(&self) -> bool {
        !self.session.is_empty()
            && self.loading.is_none()
            && !self.tailing
            && !self.resuming
            && self.configuring == 0
            && self.open.is_empty()
            && (!self.prompting() || (self.can_steer() && !self.stopping))
    }

    fn option_of(&self, category: &str) -> Option<&ConfigOption> {
        self.options.iter().find(|o| o.category == category)
    }

    fn current(&self, category: &str) -> String {
        self.option_of(category).map(|o| o.current.clone()).unwrap_or_default()
    }

    fn open_remove(&mut self, key: &str) -> Option<OpenRequest> {
        let at = self.open.iter().position(|(k, _)| k == key)?;
        Some(self.open.remove(at).1)
    }

    fn open_insert(&mut self, key: String, request: OpenRequest) {
        match self.open.iter_mut().find(|(k, _)| *k == key) {
            Some(slot) => slot.1 = request,
            None => self.open.push((key, request)),
        }
    }

    /// The call an agent leaves running to come back by itself: Antigravity's `schedule`, its timer
    /// and its wait on a background task both (measured, 1.5.13). One read back from an earlier process waits on nothing.
    fn waking(&self) -> bool {
        self.tools.list.iter().any(|t| t.live && t.shown && !t.done && t.name == "schedule")
    }

    /// The calls still going with no turn running: commands the agent sent to the background.
    fn going(&self, now: DateTime<Utc>) -> bool {
        self.tools.list.iter().any(|t| t.live && t.shown && !t.done && t.name != "schedule" && now - t.at < CALL_MOST)
    }

    /// The ids of every call a turn leaves running, timers too: said in the line that ends it, so a pane does not show them as cut off.
    fn left_running(&self, now: DateTime<Utc>) -> Vec<String> {
        self.tools
            .list
            .iter()
            .filter(|t| t.live && t.shown && !t.done && (t.name == "schedule" || now - t.at < CALL_MOST))
            .map(|t| t.id.clone())
            .collect()
    }

    fn over(&self, now: DateTime<Utc>) -> Value {
        let running = self.left_running(now);
        if running.is_empty() {
            json!({ "type": "result", "subtype": "success", "is_error": false, "result": "" })
        } else {
            json!({ "type": "result", "subtype": "success", "is_error": false, "result": "", "running": running })
        }
    }

    fn helping(&self, now: DateTime<Utc>) -> bool {
        self.helpers.values().any(|h| !h.over && now - h.heard_at < HELPER_QUIET)
    }

    /// Only a member this process has seen write: after a restart a member's transcript still ends mid-turn.
    fn swarming(&self, now: DateTime<Utc>) -> bool {
        self.members.iter().any(|m| m.state == WORKING && m.heard_at.is_some_and(|heard| now - heard < HELPER_QUIET))
    }

    /// What a session with no turn running is: waiting for the person, or for a timer or a subagent of its own.
    fn rest(&self, now: DateTime<Utc>) -> &'static str {
        if self.waking() || self.going(now) || self.helping(now) || self.swarming(now) { "scheduled" } else { "idle" }
    }

    fn settle(&self, record: &mut HostRecord, now: DateTime<Utc>) {
        if record.agent_status == "idle" || record.agent_status == "scheduled" {
            status(record, self.rest(now), now);
        }
    }

    fn working(&self) -> ChatEffect {
        live(json!({ "type": "system", "subtype": "init", "session_id": self.session, "model": self.current("model"), "permissionMode": self.current("mode") }))
    }

    fn settings(&self) -> String {
        json!({ "type": "settings", "mode": self.current("mode"), "model": self.current("model"), "effort": self.current("thought_level"), "resume": "" }).to_string()
    }

    fn call(&mut self, method: &str, params: Value, pending: Pending) -> ChatEffect {
        let id = self.next;
        self.next += 1;
        self.pending.insert(id, pending);
        ChatEffect::to_cli(bytes(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })))
    }

    /// The agent said or did something that is happening now. Outside a turn that is work of its own: the session is busy again.
    fn heard(&mut self, kind: &str, update: &Value, record: &mut HostRecord, now: DateTime<Utc>, effects: &mut Vec<ChatEffect>) {
        let said = (kind == "agent_message_chunk" || kind == "agent_thought_chunk") && update.get("content").is_some_and(|c| !text(c, "text").is_empty());
        let state = text(update, "status");
        let mut began = kind == "tool_call" || (kind == "tool_call_update" && (state == "pending" || state == "in_progress"));
        // A timer that fires, or a command left running that ends, is the agent starting on what comes of it: it speaks
        // a few seconds later (measured). One that ends within a moment of its turn only crossed with the turn's end.
        if kind == "tool_call_update"
            && (state == "completed" || state == "failed")
            && let Some(left) = self.tools.get(text(update, "toolCallId"))
            && left.live
            && !left.done
            && (left.name == "schedule" || now - self.turn_ended >= CROSSED)
        {
            began = true;
        }
        if !said && !began && kind != "tool_call_update" {
            return;
        }
        self.heard_at = now;
        if kind == "tool_call" || (kind == "agent_thought_chunk" && said) {
            self.owes = true;
        } else if kind == "agent_message_chunk" && said {
            self.owes = false;
        }
        if !(said || began) || self.prompting() || self.unasked {
            return;
        }
        self.unasked = true;
        effects.push(self.working());
        status(record, "busy", now);
    }

    /// What an agent says outside a turn has no end mark, so a pause makes it a line; a longer one,
    /// with no call running, ends the work as the end of a turn does.
    fn ticked(&mut self, record: &mut HostRecord, now: DateTime<Utc>) -> Vec<ChatEffect> {
        let mut effects = Vec::new();
        self.end_tail(record, now, &mut effects, false);
        if self.prompting() || self.loading.is_some() || self.tailing || self.session.is_empty() || !self.open.is_empty() {
            return effects;
        }
        let quiet = now - self.heard_at;
        if !self.run_kind.is_empty() && quiet >= SAID_QUIET {
            self.flush(false, &mut effects);
        }
        if !self.unasked && self.run_kind.is_empty() {
            self.settle(record, now);
        }
        if !self.unasked || !self.run_kind.is_empty() || quiet < WORK_QUIET {
            return effects;
        }
        // Its work is over when it has spoken and said no more. After anything else it has yet to speak, however long it takes.
        if self.owes && quiet < STILL_QUIET {
            return effects;
        }
        self.unasked = false;
        self.owes = false;
        self.turn_ended = now;
        effects.push(durable(self.over(now)));
        record.last_event = "Stop".to_string();
        status(record, self.rest(now), now);
        effects
    }

    /// The replay is over once nothing has come for a while: what arrived late is kept, and a message that waited is sent.
    fn end_tail(&mut self, record: &mut HostRecord, now: DateTime<Utc>, effects: &mut Vec<ChatEffect>, force: bool) {
        if !self.tailing || (!force && now - self.tail_at < REPLAY_QUIET) {
            return;
        }
        self.flush(true, effects);
        self.tailing = false;
        let mut late = std::mem::take(&mut self.tail);
        if !late.is_empty() {
            // Times are found going forward through the conversation, so the late lines are timed after the first ones.
            let mut together = self.first.clone().unwrap_or_default();
            together.extend(late.iter().cloned());
            let session = self.session.clone();
            let all = self.timed(together, &session);
            if self.first.is_some() && all.len() >= self.first_timed {
                late = all[self.first_timed..].to_vec();
            }
        }
        if let Some(left) = self.swarm_late.take() {
            late = placed(late, left.roster.clone(), left.posts, &left.call, true).with;
            // An unchanged roster is never said again: one followed by more than the scrollback keeps is said once more at the end.
            if let Some(roster) = left.roster
                && let Some(at) = late.iter().position(|l| *l == roster)
                && late[at + 1..].iter().map(|l| l.len() as i64 + 1).sum::<i64>() > self.budget as i64
            {
                late.push(roster);
            }
        }
        for l in late {
            effects.push(ChatEffect::durable(l));
        }
        self.first = None;
        self.next_prompt(record, now, effects);
    }

    /// What is about to be kept is given its time and remembered, in the order it is kept.
    fn logged(&mut self, mut effects: Vec<ChatEffect>, now: DateTime<Utc>) -> Vec<ChatEffect> {
        for effect in &mut effects {
            match effect.kind {
                ChatEffectKind::Reset => {
                    self.log.clear();
                    self.log_shape.clear();
                    self.log_bytes = 0;
                    let lines = match self.opening.take() {
                        Some(lines) => lines,
                        None => effect.seed.as_ref().map(|s| s.lines.clone()).unwrap_or_default(),
                    };
                    for l in lines {
                        self.remember(l);
                    }
                }
                ChatEffectKind::Durable => {
                    let stamped = chat_lines::stamped_now(&effect.data, now);
                    effect.data = stamped.clone();
                    self.remember(stamped);
                }
                _ => {}
            }
        }
        effects
    }

    fn remember(&mut self, l: Vec<u8>) {
        self.log_bytes += l.len() as i64;
        self.log_shape.push(shape(&l));
        self.log.push(l);
        let mut gone = 0;
        while self.log_bytes > self.log_most && gone + 1 < self.log.len() {
            self.log_bytes -= self.log[gone].len() as i64;
            gone += 1;
        }
        if gone > 0 {
            self.log.drain(..gone);
            self.log_shape.drain(..gone);
        }
    }

    /// Where a page that was to start at `start` has to start for a viewer to use it: at a message of
    /// the conversation itself, holding the call of every subagent line in it.
    fn whole(&self, mut start: usize, before: usize) -> usize {
        let mut moved = true;
        while moved && start > 0 {
            moved = false;
            let here: HashSet<&str> = (start..before).map(|i| self.log_shape[i].0.as_str()).collect();
            let mut asked: HashSet<&str> = HashSet::new();
            for i in start..before {
                let under = self.log_shape[i].1.as_str();
                if under.is_empty() || here.contains(under) || !asked.insert(under) {
                    continue;
                }
                let Some(call) = (0..start).rev().find(|&j| self.log_shape[j].0 == under) else { continue };
                start = call;
                moved = true;
                break;
            }
            while start > 0 && !self.log_shape[start].2 {
                start -= 1;
                moved = true;
            }
        }
        start
    }

    fn told(&mut self, msg: &Value, record: &mut HostRecord, now: DateTime<Utc>) -> Vec<ChatEffect> {
        let mut effects = Vec::new();
        self.end_tail(record, now, &mut effects, false);
        if !msg.is_object() {
            return effects;
        }
        let id = msg.get("id").filter(|v| v.is_number() || v.is_string()).cloned();
        let method = text(msg, "method");
        let p = msg.get("params").cloned().unwrap_or(Value::Null);
        if method.is_empty() {
            if let Some(Value::Number(n)) = &id
                && let Some(answered) = n.as_i64()
                && let Some(pending) = self.pending.remove(&answered)
            {
                self.answered(pending, msg, record, now, &mut effects);
            }
            return effects;
        }
        if let Some(id) = id {
            if method == "session/request_permission" && text(&p, "sessionId") == self.session {
                self.asked(&id, &p, record, now, &mut effects);
            } else if method == "session/request_permission" {
                // About a conversation that is not the one shown here (OpenCode's child sessions): nobody to put it to.
                effects.push(answer(&id, cancelled()));
            } else if method == "elicitation/create" && text(&p, "mode") == "form" {
                let sid = text(&p, "sessionId");
                if self.loading.as_deref() == Some(sid) {
                    self.deferred_elicit.push((id, p.clone()));
                } else if sid == self.session {
                    self.elicited(&id, &p, record, now, &mut effects);
                } else {
                    effects.push(answer(&id, json!({ "action": "cancel" })));
                }
            } else {
                // Anything else the agent asks of its client (a file to read, a terminal to run, URL elicitation) was never offered.
                effects.push(ChatEffect::to_cli(bytes(&json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": { "code": -32601, "message": format!("Session Deck does not handle {method}") },
                }))));
            }
            return effects;
        }
        if method != "session/update" {
            return effects;
        }
        let Some(update) = p.get("update") else { return effects };
        let about = text(&p, "sessionId");
        let mut replay = self.loading.as_deref() == Some(about);
        if !replay && about != self.session {
            return effects;
        }
        // Only the conversation itself is replayed: its name, its settings and its context use are said as they are now.
        if !replay
            && self.tailing
            && matches!(
                text(update, "sessionUpdate"),
                "agent_message_chunk" | "agent_thought_chunk" | "user_message_chunk" | "tool_call" | "tool_call_update" | "plan"
            )
        {
            self.tail_at = now;
            replay = true;
        }
        self.update(update, replay, record, now, &mut effects);
        effects
    }

    fn update(&mut self, update: &Value, replay: bool, record: &mut HostRecord, now: DateTime<Utc>, effects: &mut Vec<ChatEffect>) {
        let kind = text(update, "sessionUpdate");
        if !replay {
            self.heard(kind, update, record, now, effects);
        }
        match kind {
            "agent_message_chunk" => self.chunk("text", update, replay, effects),
            "agent_thought_chunk" => self.chunk("thinking", update, replay, effects),
            // What was said to the agent is shown when it is sent; said back, it is only news while the past is replayed.
            "user_message_chunk" => {
                if replay {
                    self.chunk("user", update, replay, effects);
                }
            }
            "tool_call" | "tool_call_update" => {
                self.flush(replay, effects);
                self.tooled(update, replay, record, now, effects);
            }
            "plan" => {
                self.flush(replay, effects);
                if let Some(Value::Array(entries)) = update.get("entries") {
                    let mut steps = Vec::new();
                    for entry in entries {
                        let mut step_title = text(entry, "content");
                        if step_title.is_empty() {
                            step_title = text(entry, "title");
                        }
                        if step_title.is_empty() {
                            continue;
                        }
                        let state = match text(entry, "status") {
                            "in_progress" | "inProgress" => "in_progress",
                            "completed" | "done" => "done",
                            "failed" => "failed",
                            "skipped" => "skipped",
                            _ => "pending",
                        };
                        steps.push(json!({ "title": step_title, "status": state }));
                    }
                    let l = line(json!({ "type": "system", "subtype": "plan_steps", "explanation": "", "steps": steps }), replay);
                    self.keep(l, replay, effects);
                }
            }
            "available_commands_update" => {
                let Some(Value::Array(commands)) = update.get("availableCommands") else { return };
                self.commands = Value::Array(
                    commands
                        .iter()
                        .filter(|c| !text(c, "name").is_empty())
                        .map(|c| {
                            json!({
                                "name": text(c, "name"),
                                "description": text(c, "description"),
                                "hint": c.get("input").map_or("", |i| text(i, "hint")),
                            })
                        })
                        .collect(),
                );
                self.catalog_now(effects);
                if let Some(asked) = self.reload.take() {
                    let known = self.described();
                    let mut added: Vec<String> = known.keys().filter(|n| !asked.before.contains_key(*n)).cloned().collect();
                    let mut removed: Vec<String> = asked.before.keys().filter(|n| !known.contains_key(*n)).cloned().collect();
                    let mut changed: Vec<String> =
                        known.iter().filter(|(n, v)| asked.before.get(*n).is_some_and(|was| was != *v)).map(|(n, _)| n.clone()).collect();
                    added.sort();
                    removed.sort();
                    changed.sort();
                    effects.push(ChatEffect::reply(
                        asked.tag,
                        chat_frames::commands_frame(&asked.request, known.len(), &added, &removed, &changed),
                    ));
                }
            }
            "usage_update" => {
                // How full the context is, as the agent counts it (Antigravity and OpenCode both say `used` of `size`).
                let Some(used) = update.get("used").and_then(Value::as_i64).filter(|&u| u >= 0) else { return };
                let size = update.get("size").and_then(Value::as_i64).filter(|&all| all > 0).unwrap_or(0);
                // Said while a conversation is replayed, it is about the one being opened, not the one still shown.
                if replay {
                    (self.replay_used, self.replay_window) = (used, size);
                } else {
                    (record.context_tokens, record.context_window) = (used, size);
                }
            }
            "session_info_update" => {
                let title = text(update, "title");
                if title.is_empty() {
                    return;
                }
                if replay {
                    if let Some(loading) = &self.loading {
                        self.titles.insert(loading.clone(), title.to_string());
                    }
                } else if self.given.is_empty() {
                    self.titled = true;
                    self.title(title, record, effects);
                } else {
                    self.titles.insert(self.session.clone(), title.to_string());
                }
            }
            "config_option_update" => {
                if let Some(options) = update.get("configOptions") {
                    self.configure(options, record);
                    self.catalog_now(effects);
                    effects.push(frame(&self.settings()));
                }
            }
            "current_mode_update" => {
                let mode = text(update, "currentModeId");
                if let Some(option) = self.options.iter_mut().find(|o| o.category == "mode")
                    && !mode.is_empty()
                {
                    option.current = mode.to_string();
                    record.permission_mode = mode.to_string();
                    effects.push(frame(&self.settings()));
                }
            }
            _ => {}
        }
    }

    /// A replayed conversation with the times its messages were said, where the agent keeps them:
    /// Antigravity replays none and writes one for every step to disk (`agy_times`).
    fn timed(&self, lines: Vec<Vec<u8>>, session: &str) -> Vec<Vec<u8>> {
        if self.provider != "Agy" || lines.is_empty() {
            return lines;
        }
        agy_times::stamp(&lines, &self.disk.steps(session))
    }

    // ---- text: chunks with no end mark ----

    fn chunk(&mut self, kind: &str, update: &Value, replay: bool, effects: &mut Vec<ChatEffect>) {
        let said = update.get("content").map_or("", |c| text(c, "text")).to_string();
        let id = text(update, "messageId");
        // A message is whole when something else follows it: another kind of thing, or a chunk of another message.
        if !self.run_kind.is_empty() && (self.run_kind != kind || (!id.is_empty() && !self.run_id.is_empty() && id != self.run_id)) {
            self.flush(replay, effects);
        }
        if self.run_kind.is_empty() {
            self.run_kind = kind.to_string();
            self.run_id = id.to_string();
            if !replay {
                effects.push(live(json!({
                    "type": "stream_event",
                    "event": { "type": "content_block_start", "content_block": { "type": kind } },
                    "parent_tool_use_id": null,
                })));
            }
        }
        if said.is_empty() {
            return;
        }
        self.run.push_str(&said);
        if replay {
            return;
        }
        let delta = if kind == "text" { json!({ "type": "text_delta", "text": said }) } else { json!({ "type": "thinking_delta", "thinking": said }) };
        effects.push(live(json!({ "type": "stream_event", "event": { "type": "content_block_delta", "delta": delta }, "parent_tool_use_id": null })));
    }

    fn end_run(&mut self) {
        self.run.clear();
        self.run_kind.clear();
        self.run_id.clear();
    }

    /// What has been said so far becomes a line of the conversation.
    fn flush(&mut self, replay: bool, effects: &mut Vec<ChatEffect>) {
        if self.run_kind.is_empty() {
            return;
        }
        let given = !self.run_id.is_empty();
        let kind = self.run_kind.clone();
        let said = std::mem::take(&mut self.run);
        let mut id = if given {
            format!("{}{}", self.run_id, if kind == "thinking" { ":t" } else { "" })
        } else {
            self.made += 1;
            format!("{}{}", if kind == "user" { "u-" } else { "a-" }, self.made)
        };
        self.end_run();
        // Said now, even nothing at all is kept: viewers were told a message began, and only a line ends it for them.
        if said.trim().is_empty() && replay {
            return;
        }
        // A message the agent gave an id can be kept in two parts (said, a pause, said on).
        if given && !self.line_ids.insert(id.clone()) {
            self.made += 1;
            id = format!("{id}.{}", self.made);
        }
        let l = match kind.as_str() {
            "user" => user_line(&id, &json!([{ "type": "text", "text": said }]), replay),
            "thinking" => assistant(&id, json!({ "type": "thinking", "thinking": said.trim() }), replay, None),
            _ => assistant(&id, json!({ "type": "text", "text": said }), replay, None),
        };
        self.keep(l, replay, effects);
    }

    fn keep(&mut self, l: Vec<u8>, replay: bool, effects: &mut Vec<ChatEffect>) {
        if !replay {
            effects.push(ChatEffect::durable(l));
        } else if self.loading.is_none() && self.tailing {
            self.tail.push(l);
        } else {
            self.replay.push(l);
        }
    }

    // ---- subagents ----

    /// The open conversation's subagents are no longer followed: it is another conversation now, or none.
    fn alone(&mut self) {
        self.helpers.clear();
        self.spawns.clear();
        self.workflows.clear();
        self.unclaimed.clear();
        self.strangers.clear();
        self.posted = i64::MIN;
        self.roster.clear();
        self.members.clear();
    }

    fn seen(&mut self, news: AgyNews, record: &mut HostRecord, now: DateTime<Utc>) -> Vec<ChatEffect> {
        let mut effects = Vec::new();
        if news.conversation != self.session {
            return effects;
        }
        let mut reported = false;
        for one in news.subagents {
            if let Some(helper) = self.helpers.get_mut(&one.subagent.id) {
                let was = helper.over;
                for l in walked(helper, &one.steps, &one.subagent.state, now, false) {
                    effects.push(ChatEffect::durable(l));
                }
                reported |= !was && helper.over && one.subagent.state != KILLED;
                continue;
            }
            if self.strangers.contains(&one.subagent.id) {
                continue;
            }
            match self.unclaimed.iter_mut().find(|u| u.subagent.id == one.subagent.id) {
                Some(waiting) => {
                    waiting.steps.extend(one.steps);
                    waiting.subagent = one.subagent;
                }
                None => self.unclaimed.push(Unclaimed { subagent: one.subagent, steps: one.steps, at: now }),
            }
        }
        self.claim(now, &mut effects);
        if let Some(swarm) = news.swarm {
            for l in self.swarmed(&swarm, false) {
                effects.push(ChatEffect::durable(l));
            }
        }
        // A subagent that has had its say has reported to the agent, which goes on from there (measured: it speaks
        // within seconds, and can be a second behind the subagent's last words): the session is at work, not done.
        if reported && !self.prompting() && !self.unasked {
            self.unasked = true;
            self.heard_at = now;
            effects.push(self.working());
            status(record, "busy", now);
        }
        self.settle(record, now);
        effects
    }

    /// Puts each subagent seen on disk under the call that started it: the oldest call still without
    /// one, since the agent starts them in the order it calls for them. A call that names a role is
    /// only given a subagent of that role.
    fn claim(&mut self, now: DateTime<Utc>, effects: &mut Vec<ChatEffect>) {
        self.spawns.retain(|(_, at)| now - *at <= SPAWN_WAIT);
        let mut i = 0;
        while i < self.unclaimed.len() {
            if now - self.unclaimed[i].at > SPAWN_WAIT {
                let stranger = self.unclaimed.remove(i);
                self.strangers.insert(stranger.subagent.id);
                continue;
            }
            let role = self.unclaimed[i].subagent.role.clone();
            let tools = &self.tools;
            let call = self.spawns.iter().position(|(call, _)| {
                tools.get(call).is_some_and(|tool| {
                    let wanted = role_of(tool);
                    tool.shown && (wanted.is_empty() || role.is_empty() || wanted == role)
                })
            });
            let (parent, from_workflow) = match call {
                Some(at) => (self.spawns.remove(at).0, false),
                None => {
                    let workflow = self.active_workflow();
                    if workflow.is_empty() {
                        i += 1;
                        continue;
                    }
                    (workflow, true)
                }
            };
            let found = self.unclaimed.remove(i);
            let mut helper = Helper::new(&found.subagent.id, &parent, &found.subagent.role, now);
            helper.from_workflow = from_workflow;
            for l in walked(&mut helper, &found.steps, &found.subagent.state, now, false) {
                effects.push(ChatEffect::durable(l));
            }
            self.helpers.insert(found.subagent.id, helper);
        }
    }

    fn active_workflow(&mut self) -> String {
        while let Some(id) = self.workflows.last() {
            if self.tools.get(id).is_some_and(|t| t.shown && !t.done) {
                return id.clone();
            }
            self.workflows.pop();
        }
        String::new()
    }

    /// A replayed conversation with what its subagents did put under the calls that started them,
    /// read from disk. Only when every such call has its subagent and each is of the role its call
    /// named: otherwise which belongs to which is a guess, and the replay stays as it came.
    fn helped(&self, lines: Vec<Vec<u8>>, session: &str) -> Vec<Vec<u8>> {
        if self.provider != "Agy" || lines.is_empty() {
            return lines;
        }
        let subagents = self.disk.subagents(session);
        if subagents.is_empty() {
            return lines;
        }
        let mut calls: Vec<(usize, String, String)> = Vec::new();
        let mut ids = Vec::with_capacity(lines.len());
        for (i, l) in lines.iter().enumerate() {
            let Ok(root) = serde_json::from_slice::<Value>(l) else { return lines };
            ids.push(text(&root, "uuid").to_string());
            if text(&root, "type") != "assistant" {
                continue;
            }
            let Some(Value::Array(content)) = root.get("message").and_then(|m| m.get("content")) else { continue };
            for block in content {
                if text(block, "type") == "tool_use" && text(block, "name") == "Agent" && !text(block, "id").is_empty() {
                    calls.push((i, text(block, "id").to_string(), block.get("input").map_or("", |input| text(input, "description")).to_string()));
                }
            }
        }
        if calls.len() != subagents.len() {
            return lines;
        }
        for (call, subagent) in calls.iter().zip(&subagents) {
            if !subagent.role.is_empty() && call.2 != NO_ROLE && call.2 != subagent.role {
                return lines;
            }
        }
        let mut after: HashMap<usize, usize> = HashMap::new();
        for (k, call) in calls.iter().enumerate() {
            let mut at = call.0;
            let result = format!("{}:r", call.1);
            for j in call.0 + 1..lines.len().min(call.0 + 65) {
                if ids[j] == result {
                    at = j;
                    break;
                }
            }
            after.insert(at, k);
        }
        let mut with = Vec::with_capacity(lines.len());
        for (i, l) in lines.into_iter().enumerate() {
            with.push(l);
            let Some(&which) = after.get(&i) else { continue };
            let subagent = &subagents[which];
            let mut helper = Helper::new(&subagent.id, &calls[which].1, &subagent.role, NEVER);
            with.extend(walked(&mut helper, &self.disk.steps(&subagent.id), &subagent.state, NEVER, true));
            if helper.told {
                with.push(task_line(&helper, "task_notification", true, json!({ "status": "stopped" })));
            }
        }
        with
    }

    fn swarmed(&mut self, swarm: &AgySwarmNews, history: bool) -> Vec<Vec<u8>> {
        let mut lines = Vec::new();
        if let Some(members) = &swarm.members {
            self.members = members.clone();
            let roster = roster_of(&swarm.title, members);
            let shown = roster.to_string();
            if shown != self.roster {
                self.roster = shown;
                lines.push(line(roster, history));
            }
        }
        let mut posts: Vec<&AgyPost> = swarm.posts.iter().collect();
        posts.sort_by_key(|p| p.seq);
        for post in posts {
            if post.seq <= self.posted {
                continue;
            }
            self.posted = post.seq;
            lines.push(post_line(post, history));
        }
        lines
    }

    /// A reopened conversation with its swarm's posts and latest roster read from disk, and the
    /// roster line when it was placed among them.
    fn with_swarm(&mut self, lines: Vec<Vec<u8>>, session: &str) -> (Vec<Vec<u8>>, Option<Vec<u8>>) {
        self.swarm_late = None;
        if self.provider != "Agy" {
            return (lines, None);
        }
        let Some(swarm) = self.disk.swarm(session) else { return (lines, None) };
        let mut seen = HashSet::new();
        let mut posts: Vec<&AgyPost> = swarm.posts.iter().filter(|p| seen.insert(p.seq)).collect();
        posts.sort_by_key(|p| p.seq);
        if let Some(last) = posts.last() {
            self.posted = last.seq;
        }
        let mut roster_line = None;
        if let Some(members) = &swarm.members {
            self.members = members.clone();
            let roster = roster_of(&swarm.title, members);
            self.roster = roster.to_string();
            roster_line = Some(line(roster, true));
        }
        if posts.is_empty() && roster_line.is_none() {
            return (lines, None);
        }
        let posts = posts.into_iter().map(|p| PlacedPost { at: p.at, line: post_line(p, true) }).collect();
        let put = placed(lines, roster_line.clone(), posts, "", false);
        if put.roster.is_some() || !put.posts.is_empty() {
            self.swarm_late = Some(SwarmLate { roster: put.roster.clone(), posts: put.posts, call: put.call });
        }
        let roster = if put.roster.is_none() { roster_line } else { None };
        (put.with, roster)
    }

    // ---- tool calls ----

    fn tool_of(&mut self, call: &Value) -> usize {
        let i = self.tools.entry(text(call, "toolCallId"));
        let tool = &mut self.tools.list[i];
        for (name, slot) in [("title", &mut tool.title), ("kind", &mut tool.kind), ("name", &mut tool.name), ("status", &mut tool.status)] {
            let said = text(call, name);
            if !said.is_empty() {
                *slot = said.to_string();
            }
        }
        // An update carries what changed: an empty input does not take back the one already given.
        if let Some(input) = call.get("rawInput").filter(|v| v.as_object().is_some_and(|o| !o.is_empty())) {
            tool.input = input.clone();
        }
        if let Some(content) = call.get("content").filter(|v| v.as_array().is_some_and(|a| !a.is_empty())) {
            tool.content = content.clone();
        }
        if let Some(output) = call.get("rawOutput").filter(|v| v.is_object() || v.is_string()) {
            tool.output = output.clone();
        }
        i
    }

    fn tooled(&mut self, call: &Value, replay: bool, record: &mut HostRecord, now: DateTime<Utc>, effects: &mut Vec<ChatEffect>) {
        if text(call, "toolCallId").is_empty() {
            return;
        }
        let i = self.tool_of(call);
        if !replay {
            self.tools.list[i].live = true;
        }
        let id = self.tools.list[i].id.clone();
        let name = self.tools.list[i].name.clone();
        if !replay && name == SPAWN && !self.tools.list[i].spawned {
            self.tools.list[i].spawned = true;
            self.spawns.push((id.clone(), now));
        }
        if !replay && name == WORKFLOW && !self.workflows.contains(&id) {
            self.workflows.push(id.clone());
        }
        let state = self.tools.list[i].status.clone();
        let ended = state == "completed" || state == "failed";
        // OpenCode announces a call before it knows what the call is ("shell", no command yet): it is shown once it runs.
        if !self.tools.list[i].shown && (ended || state == "in_progress") {
            self.show(i, replay, record, effects);
        }
        if !replay && self.tools.list[i].shown && !ended {
            emit_live_tool_progress(&mut self.tools.list[i], effects);
        }
        let spawned = self.tools.list[i].spawned;
        // A call that failed started nothing: the next subagent to show up is not its.
        if ended && spawned && failed(&self.tools.list[i]) {
            self.spawns.retain(|(call, _)| *call != id);
        }
        if ended && name == WORKFLOW {
            self.workflows.retain(|w| *w != id);
        }
        if !replay && (spawned || name == WORKFLOW) && !self.unclaimed.is_empty() {
            self.claim(now, effects);
        }
        if !ended || self.tools.list[i].done {
            return;
        }
        self.tools.list[i].done = true;
        // With no work going on, a command or timer that was being waited on and is over changes what the session is.
        if !replay && !self.prompting() && !self.unasked {
            self.settle(record, now);
        }
        // OpenCode runs a call it was waiting to ask about once an "always" given meanwhile covers it, and never
        // takes the question back: the card would stay up over a call that is over.
        let covered: Vec<String> = self.open.iter().filter(|(_, o)| o.tool == id).map(|(k, _)| k.clone()).collect();
        for key in covered {
            let Some(asked) = self.open_remove(&key) else { continue };
            let reply = if asked.is_elicit() {
                json!({ "action": "cancel" })
            } else if failed(&self.tools.list[i]) {
                cancelled()
            } else {
                chosen(&asked.options, true, false)
            };
            effects.push(answer(&asked.id, reply));
            effects.push(durable(json!({ "type": "control_cancel_request", "request_id": key })));
            if self.open.is_empty() {
                if self.prompting() || self.unasked {
                    status(record, "busy", now);
                }
                self.next_prompt(record, now, effects);
            }
        }
        let tool = &self.tools.list[i];
        // Not the call's own id: a viewer names the oldest line it shows to ask for the page before it.
        let l = line(
            json!({
                "type": "user",
                "uuid": format!("{id}:r"),
                "message": { "role": "user", "content": [{ "type": "tool_result", "tool_use_id": id, "content": result_of(tool), "is_error": failed(tool) }] },
                "parent_tool_use_id": null,
            }),
            replay,
        );
        self.keep(l, replay, effects);
    }

    fn show(&mut self, i: usize, replay: bool, record: &mut HostRecord, effects: &mut Vec<ChatEffect>) {
        let heard = self.heard_at;
        let tool = &mut self.tools.list[i];
        tool.shown = true;
        tool.last_progress = tool.title.clone();
        if !replay {
            tool.at = match record.status_at {
                Some(since) if heard < since => since,
                _ => heard,
            };
            record.last_tool = name_of_tool(tool);
        }
        let l = assistant(
            &tool.id,
            json!({ "type": "tool_use", "id": tool.id, "name": name_of_tool(tool), "input": input_of(tool) }),
            replay,
            None,
        );
        self.keep(l, replay, effects);
    }

    fn asked(&mut self, id: &Value, p: &Value, record: &mut HostRecord, now: DateTime<Utc>, effects: &mut Vec<ChatEffect>) {
        let Some(call) = p.get("toolCall").filter(|c| !text(c, "toolCallId").is_empty()) else {
            effects.push(answer(id, cancelled()));
            return;
        };
        self.flush(false, effects);
        let i = self.tool_of(call);
        if !self.tools.list[i].shown {
            self.show(i, false, record, effects);
        }
        let mut options = Vec::new();
        let mut always = false;
        for option in p.get("options").and_then(Value::as_array).into_iter().flatten() {
            options.push((text(option, "optionId").to_string(), text(option, "kind").to_string()));
            always |= text(option, "kind") == "allow_always";
        }
        let key = format!("{REQUEST_PREFIX}{}", raw_id(id));
        let tool = &self.tools.list[i];
        let (tool_id, tool_name, input) = (tool.id.clone(), name_of_tool(tool), input_of(tool));
        self.open_insert(key.clone(), OpenRequest { id: id.clone(), tool: tool_id.clone(), options, questions: None });
        // "Always" is whatever the agent means by it, and the protocol does not say what it covers. OpenCode keeps it
        // for the folder, past the session (measured, 2.2.6: a new session there is not asked again).
        let remember = if always {
            json!([{
                "type": "addRules",
                "rules": [{ "toolName": "" }],
                "behavior": "allow",
                "destination": if self.provider == "OpenCode" { "localSettings" } else { "session" },
            }])
        } else {
            json!([])
        };
        effects.push(durable(json!({
            "type": "control_request",
            "request_id": key,
            "request": {
                "subtype": "can_use_tool",
                "tool_name": tool_name,
                "tool_use_id": tool_id,
                "description": "",
                "input": input,
                "permission_suggestions": remember,
            },
        })));
        record.last_tool = tool_name;
        record.last_event = "PermissionRequest".to_string();
        status(record, "waiting", now);
    }

    /// An ACP form elicitation (`elicitation/create`) translated into the pane's `AskUserQuestion` card.
    fn elicited(&mut self, id: &Value, p: &Value, record: &mut HostRecord, now: DateTime<Utc>, effects: &mut Vec<ChatEffect>) {
        let questions = parse_elicitation(p);
        if questions.is_empty() {
            effects.push(answer(id, json!({ "action": "cancel" })));
            return;
        }
        if !self.tail.is_empty() {
            self.end_tail(record, now, effects, true);
        }
        self.flush(false, effects);
        let mut key = format!("{ELICIT_PREFIX}{}", raw_id(id));
        if self.open.iter().any(|(k, _)| *k == key) {
            self.made += 1;
            key = format!("{key}-{}", self.made);
        }
        let mut tool_id = text(p, "toolCallId").to_string();
        let input = json!({
            "questions": questions.iter().map(|q| json!({
                "key": q.key,
                "otherKey": q.other_key,
                "question": q.question,
                "multiSelect": q.multi_select,
                "allowOther": !q.other_key.is_empty() || q.options.is_empty(),
                "options": q.options.iter().map(|o| json!({ "id": o.id, "label": o.label, "description": "" })).collect::<Vec<_>>(),
            })).collect::<Vec<_>>(),
        });
        if tool_id.is_empty() {
            tool_id = key.clone();
        } else if let Some(i) = self.tools.position(&tool_id) {
            let heard = self.heard_at;
            let tool = &mut self.tools.list[i];
            tool.name = ASK_TOOL.to_string();
            if !tool.shown {
                tool.shown = true;
                tool.at = match record.status_at {
                    Some(since) if heard < since => since,
                    _ => heard,
                };
                record.last_tool = "AskUserQuestion".to_string();
                let l = assistant(&tool.id, json!({ "type": "tool_use", "id": tool.id, "name": "AskUserQuestion", "input": input }), false, None);
                self.keep(l, false, effects);
            }
        }
        self.open_insert(key.clone(), OpenRequest { id: id.clone(), tool: tool_id.clone(), options: Vec::new(), questions: Some(questions) });
        effects.push(durable(json!({
            "type": "control_request",
            "request_id": key,
            "request": {
                "subtype": "can_use_tool",
                "tool_name": "AskUserQuestion",
                "tool_use_id": tool_id,
                "description": text(p, "message"),
                "input": input,
                "permission_suggestions": [],
            },
        })));
        record.last_tool = "AskUserQuestion".to_string();
        record.last_event = "PermissionRequest".to_string();
        status(record, "waiting", now);
    }

    // ---- from a viewer ----

    fn viewed(&mut self, msg: &Value, record: &mut HostRecord, now: DateTime<Utc>) -> Vec<ChatEffect> {
        let mut effects = Vec::new();
        self.end_tail(record, now, &mut effects, false);
        match text(msg, "type") {
            "user" => {
                let Some(content) = msg.get("message").and_then(|m| m.get("content")) else { return effects };
                let prompt = self.prompt_of(content);
                if prompt.as_array().is_none_or(Vec::is_empty) {
                    return effects;
                }
                if self.can_send_now() {
                    self.send(prompt, record, now, &mut effects);
                } else {
                    self.waiting.push(prompt);
                }
                // OpenCode's service can fail a session once and open it the next time: a message is reason to ask again.
                if self.unopened {
                    self.unopened = false;
                    let open = self.open_session();
                    effects.push(open);
                }
            }
            "control_response" => {
                let Some(response) = msg.get("response") else { return effects };
                let Some(asked) = self.open_remove(text(response, "request_id")) else { return effects };
                let given = response.get("response").cloned().unwrap_or(Value::Null);
                let allow = text(&given, "behavior") == "allow";
                let always = given.get("updatedPermissions").and_then(Value::as_array).is_some_and(|kept| !kept.is_empty());
                let reply = match &asked.questions {
                    Some(questions) if allow => elicit_accept(questions, &given),
                    Some(_) => json!({ "action": "decline" }),
                    None => chosen(&asked.options, allow, always),
                };
                effects.push(answer(&asked.id, reply));
                effects.push(ChatEffect::durable(bytes(msg)));
                if self.open.is_empty() {
                    if self.prompting() || self.unasked {
                        status(record, "busy", now);
                    }
                    self.next_prompt(record, now, &mut effects);
                }
            }
            "control_request" => {
                let id = text(msg, "request_id").to_string();
                let Some(request) = msg.get("request") else { return effects };
                let subtype = text(request, "subtype");
                if subtype == "interrupt" {
                    if self.prompting() || self.unasked || !self.open.is_empty() {
                        let working = self.prompting() || self.unasked;
                        if working {
                            self.stopping = true;
                        }
                        self.cancel_asked(&mut effects);
                        if working {
                            effects.push(notify("session/cancel", json!({ "sessionId": self.session })));
                        } else {
                            status(record, self.rest(now), now);
                        }
                    }
                    effects.push(live(json!({ "type": "control_response", "response": { "subtype": "success", "request_id": id } })));
                    return effects;
                }
                let (category, value) = match subtype {
                    "set_model" => ("model", text(request, "model")),
                    "set_permission_mode" => ("mode", text(request, "mode")),
                    "apply_flag_settings" => ("thought_level", request.get("settings").map_or("", |s| text(s, "effortLevel"))),
                    _ => ("", ""),
                };
                let option = self.option_of(category).filter(|o| o.choices.iter().any(|c| c.value == value)).map(|o| o.id.clone());
                match option {
                    Some(config) if !value.is_empty() && !self.session.is_empty() => {
                        let params = json!({ "sessionId": self.session, "configId": config, "value": value });
                        let call = self.call("session/set_config_option", params, Pending { what: "config", viewer_id: id, ..Pending::default() });
                        effects.push(call);
                    }
                    _ => effects.push(live(json!({
                        "type": "control_response",
                        "response": { "subtype": "error", "request_id": id, "error": format!("{} has no such setting", name_of(&self.provider)) },
                    }))),
                }
            }
            _ => {}
        }
        effects
    }

    /// Requests still waiting when the turn is stopped or over: answered as called off, as the protocol asks, and closed for the viewers.
    fn cancel_asked(&mut self, effects: &mut Vec<ChatEffect>) {
        for (key, asked) in self.open.drain(..) {
            effects.push(answer(&asked.id, if asked.is_elicit() { json!({ "action": "cancel" }) } else { cancelled() }));
            effects.push(durable(json!({ "type": "control_cancel_request", "request_id": key })));
        }
    }

    fn send(&mut self, prompt: Value, record: &mut HostRecord, now: DateTime<Utc>, effects: &mut Vec<ChatEffect>) {
        // What the agent was saying unasked comes before what is said to it now, as it did for anyone watching.
        self.flush(false, effects);
        self.unasked = false;
        self.prompts += 1;
        self.made += 1;
        // The agent does not have to say back what it was told (Antigravity does, OpenCode does not): the message is shown as sent.
        effects.push(ChatEffect::durable(user_line(&format!("u-{}", self.made), &prompt, false)));
        effects.push(self.working());
        let first = first_text(&prompt);
        let params = json!({ "sessionId": self.session, "prompt": prompt });
        let call = self.call("session/prompt", params, Pending::of("prompt"));
        effects.push(call);
        record.last_event = "UserPromptSubmit".to_string();
        status(record, "busy", now);
        if !self.titled && !first.is_empty() {
            self.titled = true;
            self.title(&short(&first), record, effects);
        }
    }

    /// A viewer's message as ACP content blocks: text, images, inline audio, and native embedded PDFs (or disk-saved fallback).
    fn prompt_of(&self, content: &Value) -> Value {
        let mut blocks = Vec::new();
        match content {
            Value::String(said) => {
                if !said.is_empty() {
                    blocks.push(json!({ "type": "text", "text": said }));
                }
            }
            Value::Array(given) => {
                for block in given {
                    let kind = text(block, "type");
                    let source = block.get("source");
                    let data = source.map_or("", |s| text(s, "data"));
                    let mime = source.map_or("", |s| text(s, "media_type"));
                    if kind == "text" && !text(block, "text").is_empty() {
                        blocks.push(json!({ "type": "text", "text": text(block, "text") }));
                    } else if kind == "image" && !data.is_empty() {
                        blocks.push(json!({ "type": "image", "mimeType": mime, "data": data }));
                    } else if kind == "audio" && self.can_audio && !data.is_empty() {
                        blocks.push(json!({ "type": "audio", "mimeType": if mime.is_empty() { "audio/mpeg" } else { mime }, "data": data }));
                    } else if kind == "document" && !data.is_empty() {
                        let mime = if mime.is_empty() { "application/pdf" } else { mime };
                        if self.native_pdf() {
                            let named = text(block, "title").replace('\\', "/");
                            let mut title = file_name(&named).to_string();
                            if title.trim().is_empty() {
                                title = "document.pdf".to_string();
                            }
                            blocks.push(json!({
                                "type": "resource",
                                "resource": { "uri": format!("file:///{}", escape_data_string(&title)), "mimeType": mime, "blob": data },
                            }));
                        } else if let Some(saved) = chat_attachments::save_pdf(Some(text(block, "title")), data, self.attachments_dir.as_deref()) {
                            blocks.push(json!({ "type": "text", "text": chat_attachments::format_reference(&saved.name, &saved.path) }));
                        }
                    }
                }
            }
            _ => {}
        }
        Value::Array(blocks)
    }

    fn open_session(&mut self) -> ChatEffect {
        if !self.resume_id.is_empty() && self.can_load {
            let session = self.resume_id.clone();
            self.loading = Some(session.clone());
            self.replay.clear();
            self.tools.clear();
            let params = json!({ "sessionId": session, "cwd": self.cwd, "mcpServers": [] });
            return self.call("session/load", params, Pending { what: "load", session, ..Pending::default() });
        }
        let params = json!({ "cwd": self.cwd, "mcpServers": [] });
        self.call("session/new", params, Pending::of("new"))
    }

    /// The commands the agent last said, each with what it says of it.
    fn described(&self) -> HashMap<String, String> {
        self.commands
            .as_array()
            .into_iter()
            .flatten()
            .map(|c| (text(c, "name").to_string(), format!("{}\n{}", text(c, "description"), text(c, "hint"))))
            .collect()
    }

    // ---- answers ----

    fn answered(&mut self, pending: Pending, msg: &Value, record: &mut HostRecord, now: DateTime<Utc>, effects: &mut Vec<ChatEffect>) {
        let result = msg.get("result").filter(|r| r.is_object()).cloned();
        let ok = result.is_some();
        let result = result.unwrap_or(Value::Null);
        let why = msg.get("error").map_or("", |e| text(e, "message")).to_string();
        let because = |prefix: &str| if why.is_empty() { format!("{prefix}.") } else { format!("{prefix}: {why}") };
        let agent = name_of(&self.provider).to_string();
        match pending.what {
            "initialize" => {
                if ok && let Some(can) = result.get("agentCapabilities") {
                    let sessions = can.get("sessionCapabilities");
                    self.can_load = can.get("loadSession") == Some(&Value::Bool(true));
                    self.can_list = sessions.and_then(|s| s.get("list")).is_some();
                    self.can_resume = sessions.and_then(|s| s.get("resume")).is_some();
                    self.can_fork = sessions.and_then(|s| s.get("fork")).is_some();
                    if let Some(pc) = can.get("promptCapabilities") {
                        self.can_audio = pc.get("audio") == Some(&Value::Bool(true));
                        self.can_embedded = pc.get("embeddedContext") == Some(&Value::Bool(true));
                    }
                }
                let open = self.open_session();
                effects.push(open);
            }
            "new" => {
                if !ok {
                    let note = if why.is_empty() { String::new() } else { format!(": {why}") };
                    effects.push(durable(json!({
                        "type": "host",
                        "subtype": "stderr",
                        "text": format!("{agent} could not start a conversation{}{} Send a message to try again.", note, if why.is_empty() { "." } else { "" }),
                    })));
                    self.unopened = true;
                    return;
                }
                self.session = text(&result, "sessionId").to_string();
                self.opened(&result, record, effects);
                record.session_id = self.session.clone();
                self.next_prompt(record, now, effects);
            }
            "fork" => {
                let forked = |ok: bool, more: (&str, &str)| {
                    let mut said = obj(vec![("type", json!("forked")), ("request", json!(pending.request)), ("ok", json!(ok))]);
                    said.insert(more.0.to_string(), json!(more.1));
                    ChatEffect::reply(pending.tag.clone(), bytes(&Value::Object(said)))
                };
                if !ok {
                    effects.push(forked(false, ("error", if why.is_empty() { "Could not fork conversation." } else { &why })));
                    return;
                }
                let forked_id = text(&result, "sessionId").to_string();
                if forked_id.is_empty() {
                    effects.push(forked(false, ("error", "Agent did not return a forked session id.")));
                    return;
                }
                effects.push(forked(true, ("session", &forked_id)));
                if self.can_load {
                    let moved = self.resume_to("", &forked_id, "");
                    effects.extend(moved);
                } else {
                    self.session = forked_id;
                    self.opened(&result, record, effects);
                    record.session_id = self.session.clone();
                }
            }
            "load" => self.loaded(pending, ok, &result, &because("Could not resume that conversation"), record, now, effects),
            "title" => {
                if !ok || !self.given.is_empty() {
                    return;
                }
                let Some(Value::Array(known)) = result.get("sessions") else { return };
                let theirs = known.iter().find(|e| text(e, "sessionId") == self.session && !text(e, "title").is_empty()).map(|e| text(e, "title").to_string());
                if let Some(theirs) = theirs {
                    self.titles.insert(self.session.clone(), theirs.clone());
                    self.titled = true;
                    self.title(&theirs, record, effects);
                }
            }
            "prompt" => {
                if self.prompts > 0 {
                    self.prompts -= 1;
                }
                if self.prompts > 0 {
                    if !ok {
                        let said = if why.is_empty() { format!("{agent} did not accept the message") } else { why.clone() };
                        effects.push(durable(json!({ "type": "host", "subtype": "note", "text": said })));
                    }
                    return;
                }
                self.flush(false, effects);
                self.cancel_asked(effects);
                let stop = if ok { text(&result, "stopReason") } else { "" };
                // OpenCode also ends a turn as cancelled when a call was declined: that one was not interrupted.
                if stop == "cancelled" && self.stopping {
                    effects.push(durable(json!({ "type": "user", "message": { "role": "user", "content": "[Request interrupted by user]" }, "parent_tool_use_id": null })));
                }
                self.stopping = false;
                let broke = !ok || stop == "refusal";
                self.turn_ended = now;
                self.owes = false;
                // A turn that was stopped or failed leaves nothing running: its calls were cut off.
                if broke || stop == "cancelled" {
                    for tool in self.tools.list.iter_mut().filter(|t| t.live && !t.done) {
                        tool.live = false;
                    }
                }
                let said = if !ok {
                    if why.is_empty() { format!("{agent} did not finish the turn") } else { why.clone() }
                } else if stop == "refusal" {
                    "The model declined to answer.".to_string()
                } else if stop == "max_tokens" {
                    "The reply was cut off at the model's length limit.".to_string()
                } else {
                    String::new()
                };
                let end = if broke || stop == "cancelled" || !said.is_empty() {
                    let subtype = if broke {
                        "error"
                    } else if stop == "cancelled" {
                        "error_during_execution"
                    } else {
                        "success"
                    };
                    json!({ "type": "result", "subtype": subtype, "is_error": broke, "result": said })
                } else {
                    self.over(now)
                };
                effects.push(durable(end));
                if !broke && !said.is_empty() {
                    effects.push(durable(json!({ "type": "host", "subtype": "note", "text": said })));
                }
                record.last_event = "Stop".to_string();
                status(record, self.rest(now), now);
                self.next_prompt(record, now, effects);
            }
            "commands" => {
                // The agent says its commands after this answer, and the asker is told then.
                self.resuming = false;
                if !ok && self.reload.as_ref().is_some_and(|r| r.request == pending.request) {
                    self.reload = None;
                    effects.push(ChatEffect::reply(
                        pending.tag.clone(),
                        chat_frames::no_commands_frame(&pending.request, &because(&format!("{agent} could not reload its skills"))),
                    ));
                }
                self.next_prompt(record, now, effects);
            }
            "config" => {
                if ok && let Some(options) = result.get("configOptions") {
                    self.configure(options, record);
                    self.catalog_now(effects);
                    effects.push(frame(&self.settings()));
                }
                if pending.viewer_id.is_empty() {
                    if self.configuring > 0 {
                        self.configuring -= 1;
                    }
                    if !self.want_effort.is_empty() {
                        if ok {
                            self.apply_wanted(effects);
                        } else {
                            self.want_effort.clear();
                        }
                    }
                    self.next_prompt(record, now, effects);
                } else {
                    effects.push(live(if ok {
                        json!({ "type": "control_response", "response": { "subtype": "success", "request_id": pending.viewer_id, "response": { "mode": self.current("mode") } } })
                    } else {
                        json!({
                            "type": "control_response",
                            "response": { "subtype": "error", "request_id": pending.viewer_id, "error": if why.is_empty() { "The setting was not changed" } else { why.as_str() } },
                        })
                    }));
                }
            }
            "sessions" => self.listed(pending, ok, &result, effects),
            _ => {}
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn loaded(&mut self, pending: Pending, ok: bool, result: &Value, note: &str, record: &mut HostRecord, now: DateTime<Utc>, effects: &mut Vec<ChatEffect>) {
        let session = pending.session.clone();
        let startup = pending.request.is_empty() && pending.tag.is_empty();
        self.loading = None;
        if !ok {
            for (id, _) in self.deferred_elicit.drain(..) {
                effects.push(answer(&id, json!({ "action": "cancel" })));
            }
            self.replay.clear();
            if let Some(held) = self.held.take() {
                self.tools = held;
            }
            self.end_run();
            if !startup {
                effects.push(ChatEffect::reply(pending.tag, chat_frames::refused_frame(&pending.request, note)));
                return;
            }
            // The conversation this session was started on is gone: a new one, and a line that says so.
            effects.push(durable(json!({ "type": "host", "subtype": "stderr", "text": format!("{note} A new one was started.") })));
            self.resume_id.clear();
            let open = self.open_session();
            effects.push(open);
            return;
        }
        self.flush(true, effects);
        self.session = session.clone();
        self.open.clear();
        self.held = None;
        self.alone();
        let first = std::mem::take(&mut self.replay);
        self.first = Some(first.clone());
        let timed = self.timed(first, &session);
        self.first_timed = timed.len();
        let helped = self.helped(timed, &session);
        let (mut lines, roster) = self.with_swarm(helped, &session);
        self.tail.clear();
        self.tailing = true;
        self.tail_at = now;
        self.opening = Some(lines.clone());
        let mut size: i64 = lines.iter().map(|l| l.len() as i64 + 1).sum();
        let mut drop = 0;
        while drop + 1 < lines.len() && size > self.budget as i64 {
            size -= lines[drop].len() as i64 + 1;
            drop += 1;
        }
        // What is shown begins at a message of the conversation itself: a subagent's lines stay with their call, in the page before.
        while drop + 1 < lines.len() && !shape(&lines[drop]).2 {
            drop += 1;
        }
        // An unchanged roster is never said again: one cut off with the start would leave what is shown without its card.
        let roster_cut = roster.as_ref().and_then(|r| lines.iter().position(|l| l == r)).is_some_and(|at| at < drop);
        lines.drain(..drop);
        if roster_cut && let Some(roster) = roster {
            let at = lines.len().min(1);
            lines.insert(at, roster);
        }
        self.given = self.names.of(&session);
        let mut title = if self.given.is_empty() { self.titles.get(&session).cloned().unwrap_or_default() } else { self.given.clone() };
        let named = !title.is_empty();
        if !named {
            title = short(&first_said(&lines));
        }
        self.titled = !title.is_empty();
        self.opened(result, record, effects);
        record.session_id = self.session.clone();
        // The conversation's own, or none: never the figure of the one that was open before.
        (record.context_tokens, record.context_window) = (self.replay_used, self.replay_window);
        record.title = title.clone();
        record.last_tool.clear();
        record.last_event.clear();
        status(record, "idle", now);
        effects.push(ChatEffect::reset(ChatSeed { session: self.session.clone(), title, path: String::new(), lines, earlier: drop > 0 }));
        for (id, p) in std::mem::take(&mut self.deferred_elicit) {
            self.elicited(&id, &p, record, now, effects);
        }
        // A conversation is replayed without its name: the agent's list has it.
        if !named && self.can_list {
            let params = json!({ "cwd": self.cwd });
            let call = self.call("session/list", params, Pending { what: "title", session: self.session.clone(), ..Pending::default() });
            effects.push(call);
        }
        self.next_prompt(record, now, effects);
    }

    fn listed(&mut self, pending: Pending, ok: bool, result: &Value, effects: &mut Vec<ChatEffect>) {
        let mut entries = pending.listed.clone().unwrap_or_default();
        let list = result.get("sessions").and_then(Value::as_array).filter(|_| ok);
        if let Some(list) = list {
            // Antigravity answers with every folder's conversations whatever folder was asked for, writes a folder
            // as /C:/…, and gives the ones it has no folder for its own (measured, 1.5.8: 250 of 469). Where an
            // agent writes any folder that way, only those so written are known to be where they say.
            let any_placed = list.iter().any(|s| is_placed(text(s, "cwd")));
            for s in list {
                let sid = text(s, "sessionId");
                if !Self::is_session_id(sid) {
                    continue;
                }
                let at = text(s, "cwd");
                if !at.is_empty() && (!Self::same_folder(at, &self.cwd) || (any_placed && !is_placed(at))) {
                    continue;
                }
                self.titles.insert(sid.to_string(), text(s, "title").to_string());
                if sid == self.session || entries.iter().any(|e| e.id == sid) {
                    continue;
                }
                let when = parse_utc(text(s, "updatedAt")).map_or(0, |w| w.timestamp_millis());
                let given = self.names.of(sid);
                let title = if given.is_empty() { chat_frames::one_line(text(s, "title")) } else { given };
                entries.push(SessionEntry { id: sid.to_string(), title, at: when, live: false });
            }
        }
        // OpenCode answers a hundred at a time, and names a next page even after the last.
        let cursor = text(result, "nextCursor");
        if ok && !cursor.is_empty() && pending.page + 1 < LIST_PAGES && list.is_some_and(|l| !l.is_empty()) {
            let params = json!({ "cwd": self.cwd, "cursor": cursor });
            let page = Pending { listed: Some(entries), page: pending.page + 1, ..pending };
            let call = self.call("session/list", params, page);
            effects.push(call);
            return;
        }
        entries.sort_by_key(|e| std::cmp::Reverse(e.at));
        effects.push(ChatEffect::reply(pending.tag, chat_frames::list_frame(&pending.request, &self.session, &entries)));
    }

    /// A session is open: what the agent offers, and what a restarted session is put back to.
    fn opened(&mut self, result: &Value, record: &mut HostRecord, effects: &mut Vec<ChatEffect>) {
        if let Some(options) = result.get("configOptions") {
            self.configure(options, record);
        }
        self.catalog_now(effects);
        effects.push(frame(&self.settings()));
        self.apply_wanted(effects);
    }

    fn set_option(&mut self, config: &str, value: &str, effects: &mut Vec<ChatEffect>) {
        self.configuring += 1;
        let params = json!({ "sessionId": self.session, "configId": config, "value": value });
        let call = self.call("session/set_config_option", params, Pending::of("config"));
        effects.push(call);
    }

    fn apply_wanted(&mut self, effects: &mut Vec<ChatEffect>) {
        let mut changing_model = false;
        if !self.want_model.is_empty() {
            let wanted = std::mem::take(&mut self.want_model);
            if let Some(option) = self.option_of("model").filter(|o| o.current != wanted && o.choices.iter().any(|c| c.value == wanted)) {
                let config = option.id.clone();
                self.set_option(&config, &wanted, effects);
                changing_model = true;
            }
        }
        if !self.want_effort.is_empty() {
            let wanted = self.want_effort.clone();
            match self.option_of("thought_level").filter(|o| o.choices.iter().any(|c| c.value == wanted)) {
                Some(option) => {
                    if option.current != wanted {
                        let config = option.id.clone();
                        self.set_option(&config, &wanted, effects);
                    }
                    self.want_effort.clear();
                }
                // A model being changed can bring the effort it offers with it: asked again once it has.
                None if !changing_model => self.want_effort.clear(),
                None => {}
            }
        }
        if !self.want_mode.is_empty() {
            let wanted = std::mem::take(&mut self.want_mode);
            if let Some(option) = self.option_of("mode").filter(|o| o.current != wanted && o.choices.iter().any(|c| c.value == wanted)) {
                let config = option.id.clone();
                self.set_option(&config, &wanted, effects);
            }
        }
    }

    fn configure(&mut self, options: &Value, record: &mut HostRecord) {
        let Some(list) = options.as_array() else { return };
        let mut parsed = Vec::new();
        for o in list {
            let choices = o
                .get("options")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter(|c| !text(c, "value").is_empty())
                .map(|c| {
                    let value = text(c, "value").to_string();
                    let name = text(c, "name");
                    Choice { name: if name.is_empty() { value.clone() } else { name.to_string() }, value }
                })
                .collect();
            if !text(o, "id").is_empty() {
                parsed.push(ConfigOption {
                    id: text(o, "id").to_string(),
                    category: text(o, "category").to_string(),
                    current: text(o, "currentValue").to_string(),
                    choices,
                });
            }
        }
        self.options = parsed;
        record.model = self.current("model");
        record.effort = self.current("thought_level");
        record.permission_mode = self.current("mode");
    }

    fn catalog_now(&mut self, effects: &mut Vec<ChatEffect>) {
        let values = |category: &str| -> Vec<Choice> { self.option_of(category).map(|o| o.choices.clone()).unwrap_or_default() };
        let efforts: Vec<String> = values("thought_level").into_iter().map(|c| c.value).collect();
        let models: Vec<Value> = values("model")
            .into_iter()
            .map(|c| json!({ "value": c.value, "resolved": c.value, "name": c.name, "description": "", "efforts": efforts }))
            .collect();
        let modes: Vec<Value> = values("mode").into_iter().map(|c| json!([c.value, c.name, c.name])).collect();
        self.catalog = json!({
            "type": "catalog",
            "agent": name_of(&self.provider),
            "models": models,
            "commands": self.commands,
            "modes": modes,
            "reload": self.can_reload(),
            "audio": self.can_audio,
            "fork": self.can_fork,
        })
        .to_string();
        effects.push(frame(&self.catalog));
    }

    /// What was typed while there was no turn to start: the next one, now that there is.
    fn next_prompt(&mut self, record: &mut HostRecord, now: DateTime<Utc>, effects: &mut Vec<ChatEffect>) {
        if !self.can_send_now() || self.waiting.is_empty() {
            return;
        }
        let prompt = self.waiting.remove(0);
        self.send(prompt, record, now, effects);
    }

    fn title(&self, title: &str, record: &mut HostRecord, effects: &mut Vec<ChatEffect>) {
        if title.is_empty() || record.title == title {
            return;
        }
        record.title = title.to_string();
        effects.push(frame(&json!({ "type": "title", "title": title }).to_string()));
    }

    fn resume_to(&mut self, request: &str, session: &str, tag: &str) -> Vec<ChatEffect> {
        let agent = name_of(&self.provider);
        let refusal = if !Self::is_session_id(session) {
            "That is not a conversation.".to_string()
        } else if session == self.session {
            "That conversation is the one open here.".to_string()
        } else if !self.can_load {
            format!("{agent} cannot reopen a conversation.")
        } else if self.prompting() || !self.open.is_empty() {
            "Stop the current turn first.".to_string()
        } else if self.loading.is_some() || self.resuming || self.session.is_empty() {
            "The session is already changing.".to_string()
        } else {
            String::new()
        };
        if !refusal.is_empty() {
            return vec![ChatEffect::reply(tag, chat_frames::refused_frame(request, &refusal))];
        }
        // Whatever of the open conversation's past was still arriving is not waited for: it is being left.
        self.tailing = false;
        self.tail.clear();
        self.first = None;
        self.loading = Some(session.to_string());
        self.reload = None;
        self.unasked = false;
        (self.replay_used, self.replay_window) = (0, 0);
        self.replay.clear();
        // The replay fills these with the other conversation's calls. Until that one is the one open, this one's
        // calls (its timers) are set aside, not forgotten, and its subagents are still followed.
        self.held = Some(std::mem::take(&mut self.tools));
        self.end_run();
        let params = json!({ "sessionId": session, "cwd": self.cwd, "mcpServers": [] });
        let pending = Pending { what: "load", request: request.to_string(), tag: tag.to_string(), session: session.to_string(), ..Pending::default() };
        vec![self.call("session/load", params, pending)]
    }

    fn history_page(&self, request: &str, uuid: &str, tag: &str) -> Vec<ChatEffect> {
        let before = if uuid.is_empty() { None } else { self.log_shape.iter().position(|s| s.0 == uuid) };
        let before = before.unwrap_or(0);
        let mut start = before;
        let mut size: i64 = 0;
        while start > 0 && before - start < PAGE_LINES && (start == before || size + self.log[start - 1].len() as i64 + 1 <= PAGE_BYTES) {
            start -= 1;
            size += self.log[start].len() as i64 + 1;
        }
        let start = self.whole(start, before);
        let lines = if before > 0 { self.log[start..before].to_vec() } else { Vec::new() };
        let next = if before > 0 && start > 0 { start as i64 } else { -1 };
        vec![ChatEffect::reply(tag, chat_frames::history_frame(&HistoryPage { lines, next }, request))]
    }
}

/// A folder written as a URL's path is (`/C:/Repos/x`).
fn is_placed(at: &str) -> bool {
    let b = at.as_bytes();
    b.len() > 2 && b[0] == b'/' && b[2] == b':'
}

fn folder(path: &str) -> String {
    let mut p = path.replace('/', "\\");
    let b = p.as_bytes();
    if b.len() >= 3 && b[0] == b'\\' && b[1].is_ascii_alphabetic() && b[2] == b':' {
        p.remove(0);
    }
    if utf16_len(&p) > 3 { p.trim_end_matches('\\').to_string() } else { p }
}

fn role_of(tool: &Tool) -> &str {
    tool.input.as_object().and_then(|o| o.get("Role")).and_then(Value::as_str).unwrap_or("")
}

impl ChatAgent for AcpChat {
    /// The client offers form elicitation so the agent sends structured multiple-choice prompts instead
    /// of numbered choices as plain text; files and terminals stay unoffered so the agent uses its own tools.
    fn start(&mut self) -> Vec<ChatEffect> {
        let params = json!({
            "protocolVersion": 1,
            "clientCapabilities": { "fs": { "readTextFile": false, "writeTextFile": false }, "terminal": false, "elicitation": { "form": {} } },
            "clientInfo": { "name": "session-deck", "title": "Session Deck", "version": "1" },
        });
        vec![self.call("initialize", params, Pending::of("initialize"))]
    }

    fn from_cli(&mut self, message: &Value, record: &mut HostRecord, now: DateTime<Utc>) -> Vec<ChatEffect> {
        let effects = self.told(message, record, now);
        self.logged(effects, now)
    }

    fn from_viewer(&mut self, line: &Value, record: &mut HostRecord, now: DateTime<Utc>) -> Vec<ChatEffect> {
        let effects = self.viewed(line, record, now);
        self.logged(effects, now)
    }

    fn tick(&mut self, record: &mut HostRecord, now: DateTime<Utc>) -> Vec<ChatEffect> {
        let effects = self.ticked(record, now);
        self.logged(effects, now)
    }

    /// The conversation before the message a viewer names (the oldest it shows), as much as makes a
    /// page. Nothing when the message is not known, or is the first there is.
    fn history(&mut self, request: &str, uuid: &str, tag: &str) -> Vec<ChatEffect> {
        self.history_page(request, uuid, tag)
    }

    fn sessions(&mut self, request: &str, tag: &str) -> Vec<ChatEffect> {
        if !self.can_list || self.session.is_empty() {
            return vec![ChatEffect::reply(tag, chat_frames::list_frame(request, &self.session, &[]))];
        }
        let params = json!({ "cwd": self.cwd });
        vec![self.call("session/list", params, Pending { what: "sessions", request: request.to_string(), tag: tag.to_string(), ..Pending::default() })]
    }

    fn resume(&mut self, request: &str, session: &str, tag: &str) -> Vec<ChatEffect> {
        self.resume_to(request, session, tag)
    }

    /// Read the agent's commands and skills from disk again. An agent that reads them whenever a
    /// conversation is attached to is attached to the one already open: it replays nothing, keeps the
    /// conversation and its settings, and then says its commands, which is when the asker is answered.
    fn commands(&mut self, request: &str, tag: &str) -> Vec<ChatEffect> {
        let refusal = if !self.can_reload() {
            format!("{} cannot reload its skills in a chat.", name_of(&self.provider))
        } else if self.session.is_empty() || self.loading.is_some() {
            "The session is still opening.".to_string()
        } else if self.prompting() {
            "Reload when the turn has finished.".to_string()
        } else if self.resuming {
            "The skills are already being reloaded.".to_string()
        } else {
            String::new()
        };
        if !refusal.is_empty() {
            return vec![ChatEffect::reply(tag, chat_frames::no_commands_frame(request, &refusal))];
        }
        self.reload = Some(Reload { request: request.to_string(), tag: tag.to_string(), before: self.described() });
        self.resuming = true;
        let params = json!({ "sessionId": self.session, "cwd": self.cwd, "mcpServers": [] });
        vec![self.call("session/resume", params, Pending { what: "commands", request: request.to_string(), tag: tag.to_string(), ..Pending::default() })]
    }

    /// The protocol has no rename, so the name is kept by the conversation here and wins over what the agent calls it.
    fn rename(&mut self, request: &str, name: &str, tag: &str, record: &mut HostRecord) -> Vec<ChatEffect> {
        let refusal = if self.session.is_empty() {
            "There is no conversation to name yet."
        } else if self.loading.is_some() {
            "The session is already changing."
        } else if !self.names.set(&self.session, name) {
            "The name could not be saved."
        } else {
            ""
        };
        if !refusal.is_empty() {
            return vec![ChatEffect::reply(tag, chat_frames::not_renamed_frame(request, refusal))];
        }
        let mut effects = Vec::new();
        self.given = name.to_string();
        self.titled = true;
        self.title(name, record, &mut effects);
        effects.push(ChatEffect::reply(tag, chat_frames::renamed_frame(request, name)));
        effects
    }

    fn catalog_frame(&self) -> String {
        self.catalog.clone()
    }

    fn settings_frame(&self) -> String {
        self.settings()
    }

    fn fork(&mut self, request: &str, message_id: &str, _turn_id: &str, tag: &str) -> Vec<ChatEffect> {
        let refusal = if !self.can_fork {
            format!("{} does not advertise session forking.", name_of(&self.provider))
        } else if self.session.is_empty() || self.loading.is_some() || self.resuming {
            "The session is still opening.".to_string()
        } else if self.prompting() || !self.open.is_empty() {
            "Stop the current turn first.".to_string()
        } else {
            String::new()
        };
        if !refusal.is_empty() {
            return vec![ChatEffect::reply(tag, bytes(&json!({ "type": "forked", "request": request, "ok": false, "error": refusal })))];
        }
        let mut params = obj(vec![("sessionId", json!(self.session)), ("cwd", json!(self.cwd))]);
        if !message_id.is_empty() {
            params.insert("_meta".to_string(), json!({ "jetbrains.air.fork": { "messageId": message_id } }));
        }
        let session = self.session.clone();
        vec![self.call("session/fork", Value::Object(params), Pending { what: "fork", request: request.to_string(), tag: tag.to_string(), session, ..Pending::default() })]
    }
}

/// The fixtures and helpers every port of `Tests/AcpChatTests.cs` shares; the tests themselves live in `tests_*` modules below.
#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::agy_disk::AgySubagent;
    use crate::agy_swarm::AgySwarmNews;
    use crate::agy_watch::AgySubagentNews;
    use chrono::TimeZone;
    use std::sync::{Arc, Mutex};

    pub(crate) const CWD: &str = r"C:\Temp\acplab\ws";
    pub(crate) const AGY_ID: &str = "2b0cd842-17f7-4199-9be1-89dfd0161b95";
    pub(crate) const OC_ID: &str = "ses_e2ae77411ffe3oE5bZaI08qWmI";
    pub(crate) const OC_OTHER: &str = "ses_e2ae90a72ffeXZVQSrnBMnRXK3";
    pub(crate) const OC_THIRD: &str = "ses_e2ad56e49ffedOuDrd140fy5xs";
    pub(crate) const AGY_OTHER: &str = "7c1d2e3f-4a5b-4c6d-8e7f-0a1b2c3d4e5f";
    pub(crate) const SUB1: &str = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";
    pub(crate) const SUB2: &str = "bbbbbbbb-cccc-4ddd-8eee-ffffffffffff";
    pub(crate) const ALIVE: &str = "SUBAGENT_STATE_ALIVE";

    pub(crate) const AGY_INIT: &str = r#"{"protocolVersion":1,"agentCapabilities":{"loadSession":true,"load_session":true,"promptCapabilities":{"image":true,"audio":false,"embeddedContext":true},"sessionCapabilities":{"resume":{},"close":{},"load":{},"list":{},"additionalDirectories":{}}},"agentInfo":{"name":"Antigravity ACP Server","version":"1.5.8"}}"#;
    pub(crate) const OC_INIT: &str = r#"{"protocolVersion":1,"agentCapabilities":{"loadSession":true,"mcpCapabilities":{"http":true,"sse":false},"promptCapabilities":{"embeddedContext":true,"image":true},"sessionCapabilities":{"additionalDirectories":{},"close":{},"delete":{},"fork":{},"list":{},"resume":{}}},"agentInfo":{"name":"OpenCode","version":"2.2.6"}}"#;
    pub(crate) const BARE_INIT: &str = r#"{"protocolVersion":1,"agentCapabilities":{"promptCapabilities":{"embeddedContext":true,"image":true},"sessionCapabilities":{"additionalDirectories":{},"close":{}}},"agentInfo":{"name":"OpenCode","version":"2.2.6"}}"#;
    pub(crate) const AGY_OPTIONS: &str = r#"[{"id":"model","name":"Model","category":"model","type":"select","currentValue":"gemini-4-carbon","options":[{"value":"gemini-4-carbon","name":"Gemini 4 Carbon"},{"value":"gemini-4-argon","name":"Gemini 4 Argon"}]},{"id":"thought_level","name":"Thinking Level","category":"thought_level","type":"select","currentValue":"medium","options":[{"value":"low","name":"Low"},{"value":"medium","name":"Medium"},{"value":"high","name":"High"}]},{"id":"mode","name":"Mode","category":"mode","type":"select","currentValue":"default","options":[{"value":"default","name":"Default","description":"Ask before edits and commands, per your permission settings."},{"value":"accept-edits","name":"Accept edits","description":"Approve file edits in the workspace without asking."},{"value":"plan","name":"Plan","description":"Plan carefully before executing a task."}]}]"#;

    pub(crate) fn agy_new() -> String {
        format!(r#"{{"sessionId":"{AGY_ID}","configOptions":{AGY_OPTIONS}}}"#)
    }

    pub(crate) fn agy_loaded() -> String {
        format!(r#"{{"configOptions":{AGY_OPTIONS}}}"#)
    }

    pub(crate) fn oc_options(model: &str, effort: &str, mode: &str) -> String {
        r#"[{"id":"model","name":"Model","category":"model","type":"select","currentValue":"@MODEL@","options":[{"value":"opencode/big-pickle","name":"opencode/Big Pickle"},{"value":"opencode/deepseek-v4.1-flash-free","name":"opencode/DeepSeek V4.1 Flash Free"},{"value":"opencode/gemini-4-hydrogen","name":"opencode/Gemini 4 Hydrogen"}]},{"id":"effort","name":"Effort","description":"Available effort levels for this model","category":"thought_level","type":"select","currentValue":"@EFFORT@","options":[{"value":"low","name":"Low"},{"value":"high","name":"High"},{"value":"max","name":"Max"},{"value":"default","name":"Default"}]},{"id":"mode","name":"Session Mode","category":"mode","type":"select","currentValue":"@MODE@","options":[{"value":"build","name":"Build","description":"The default agent. Executes tools based on configured permissions."},{"value":"plan","name":"Plan","description":"Read-only agent for exploring the codebase and planning work before implementation."}]}]"#
            .replace("@MODEL@", model)
            .replace("@EFFORT@", effort)
            .replace("@MODE@", mode)
    }

    pub(crate) fn oc_new() -> String {
        format!(r#"{{"sessionId":"{OC_ID}","configOptions":{}}}"#, oc_options("opencode/gemini-4-hydrogen", "default", "build"))
    }

    /// `OcConfig()` with its defaults; `oc_config_with` names each value.
    pub(crate) fn oc_config() -> String {
        oc_config_with("opencode/gemini-4-hydrogen", "default", "build")
    }

    pub(crate) fn oc_config_with(model: &str, effort: &str, mode: &str) -> String {
        format!(r#"{{"configOptions":{}}}"#, oc_options(model, effort, mode))
    }

    pub(crate) fn t0() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 11, 13, 13, 0, 0).unwrap()
    }

    /// `T0.AddSeconds(seconds)`.
    pub(crate) fn after(seconds: f64) -> DateTime<Utc> {
        t0() + TimeDelta::microseconds((seconds * 1_000_000.0).round() as i64)
    }

    pub(crate) fn j(json: &str) -> Value {
        serde_json::from_str(json).unwrap_or_else(|e| panic!("not JSON ({e}): {json}"))
    }

    pub(crate) fn l(line: &[u8]) -> Value {
        serde_json::from_slice(line).unwrap_or_else(|e| panic!("not JSON ({e}): {}", String::from_utf8_lossy(line)))
    }

    pub(crate) fn of(e: &ChatEffect) -> Value {
        l(&e.data)
    }

    pub(crate) fn ty(e: &Value) -> String {
        e.get("type").and_then(Value::as_str).unwrap_or("").to_string()
    }

    fn of_kind(effects: &[ChatEffect], kind: ChatEffectKind) -> Vec<Value> {
        effects.iter().filter(|e| e.kind == kind).map(of).collect()
    }

    pub(crate) fn sent(effects: &[ChatEffect]) -> Vec<Value> {
        of_kind(effects, ChatEffectKind::ToCli)
    }

    pub(crate) fn kept(effects: &[ChatEffect]) -> Vec<Value> {
        of_kind(effects, ChatEffectKind::Durable)
    }

    pub(crate) fn passed(effects: &[ChatEffect]) -> Vec<Value> {
        of_kind(effects, ChatEffectKind::Live)
    }

    pub(crate) fn frames(effects: &[ChatEffect]) -> Vec<Value> {
        of_kind(effects, ChatEffectKind::Frame)
    }

    /// The one element of a list, as `Enumerable.Single` insists.
    pub(crate) fn single<T: std::fmt::Debug>(mut items: Vec<T>) -> T {
        assert_eq!(items.len(), 1, "expected exactly one, got {items:?}");
        items.remove(0)
    }

    pub(crate) fn single_where<T: std::fmt::Debug>(items: Vec<T>, keep: impl Fn(&T) -> bool) -> T {
        single(items.into_iter().filter(|i| keep(i)).collect())
    }

    pub(crate) fn method(m: &Value) -> String {
        m.get("method").and_then(Value::as_str).unwrap_or("").to_string()
    }

    pub(crate) fn id(m: &Value) -> i64 {
        m["id"].as_i64().unwrap_or_else(|| panic!("no numeric id: {m}"))
    }

    pub(crate) fn params(m: &Value) -> Value {
        m.get("params").cloned().unwrap_or_else(|| panic!("no params: {m}"))
    }

    /// `GetProperty(name).GetString() ?? ""`: the property must be there; null reads as empty.
    pub(crate) fn s(e: &Value, name: &str) -> String {
        let v = e.get(name).unwrap_or_else(|| panic!("no {name} in {e}"));
        v.as_str().unwrap_or("").to_string()
    }

    pub(crate) fn block(line: &Value) -> Value {
        line["message"]["content"][0].clone()
    }

    pub(crate) fn said(line: &Value) -> String {
        match &line["message"]["content"] {
            Value::String(t) => t.clone(),
            _ => s(&block(line), "text"),
        }
    }

    pub(crate) fn response(id: i64, result: &str) -> String {
        format!(r#"{{"jsonrpc":"2.0","id":{id},"result":{result}}}"#)
    }

    pub(crate) fn failure(id: i64, message: &str) -> String {
        format!(r#"{{"jsonrpc":"2.0","id":{id},"error":{{"code":-32603,"message":"{message}"}}}}"#)
    }

    pub(crate) fn update(session: &str, update: &str) -> String {
        format!(r#"{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"{session}","update":{update}}}}}"#)
    }

    /// `ChatStream.UserLine`: one person's message, as the CLI reads it from its input.
    pub(crate) fn user_says(said: &str) -> String {
        json!({ "type": "user", "message": { "role": "user", "content": said }, "parent_tool_use_id": null, "session_id": "" }).to_string()
    }

    /// The C# `Answer(key, body)`: a viewer's answer to a request it was shown.
    pub(crate) fn reply_to(key: &str, body: &str) -> String {
        format!(r#"{{"type":"control_response","response":{{"subtype":"success","request_id":"{key}","response":{body}}}}}"#)
    }

    /// The C# `Set(id, body)`: a viewer's control request.
    pub(crate) fn set(id: &str, body: &str) -> String {
        format!(r#"{{"type":"control_request","request_id":"{id}","request":{body}}}"#)
    }

    pub(crate) fn interrupt(id: &str) -> String {
        set(id, r#"{"subtype":"interrupt"}"#)
    }

    pub(crate) fn stopped(reason: &str) -> String {
        format!(r#"{{"stopReason":"{reason}","usage":{{"inputTokens":8175,"outputTokens":25,"totalTokens":8200}}}}"#)
    }

    /// The C# `Text(kind, text, messageId)`: a chunk of words of one kind.
    pub(crate) fn chunk_of(kind: &str, said: &str, message_id: &str) -> String {
        let id = if message_id.is_empty() { String::new() } else { format!(r#","messageId":"{message_id}""#) };
        format!(r#"{{"sessionUpdate":"{kind}"{id},"content":{{"type":"text","text":{}}}}}"#, json!(said))
    }

    pub(crate) fn session_of(provider: &str) -> &'static str {
        if provider == "Agy" { AGY_ID } else { OC_ID }
    }

    pub(crate) fn init_of(provider: &str) -> &'static str {
        if provider == "Agy" { AGY_INIT } else { OC_INIT }
    }

    pub(crate) fn new_of(provider: &str) -> String {
        if provider == "Agy" { agy_new() } else { oc_new() }
    }

    /// `OpenWith`: a chat whose agent has answered `initialize` and `session/new`.
    pub(crate) fn open_with(provider: &str, model: &str, effort: &str, mode: &str, budget: usize) -> (AcpChat, HostRecord, Vec<ChatEffect>) {
        open_chat(AcpChat::new(provider, CWD, "", model, effort, mode).with_budget(budget))
    }

    pub(crate) fn open(provider: &str) -> (AcpChat, HostRecord, Vec<ChatEffect>) {
        open_with(provider, "", "", "", 2 * 1024 * 1024)
    }

    /// Takes a chat built any way through `initialize` and `session/new`.
    pub(crate) fn open_chat(mut chat: AcpChat) -> (AcpChat, HostRecord, Vec<ChatEffect>) {
        let provider = chat.provider.clone();
        let mut record = HostRecord::default();
        let hello = single(sent(&chat.start()));
        let create = single(sent(&chat.from_cli(&j(&response(id(&hello), init_of(&provider))), &mut record, t0())));
        assert_eq!("session/new", method(&create));
        let opened = chat.from_cli(&j(&response(id(&create), &new_of(&provider))), &mut record, t0());
        (chat, record, opened)
    }

    /// `Prompt`: what a viewer types, as the `session/prompt` it sends.
    pub(crate) fn prompt(chat: &mut AcpChat, record: &mut HostRecord, said: &str) -> Value {
        single_where(sent(&chat.from_viewer(&j(&user_says(said)), record, t0())), |m| method(m) == "session/prompt")
    }

    pub(crate) fn listed(id: &str, cwd: Option<&str>, title: &str, at: &str) -> String {
        let mut entry = Map::new();
        entry.insert("sessionId".into(), json!(id));
        if let Some(cwd) = cwd {
            entry.insert("cwd".into(), json!(cwd));
        }
        entry.insert("title".into(), json!(title));
        entry.insert("updatedAt".into(), json!(at));
        Value::Object(entry).to_string()
    }

    pub(crate) fn page(cursor: Option<&str>, entries: &[String]) -> String {
        let more = cursor.map_or(String::new(), |c| format!(r#","nextCursor":"{c}""#));
        format!(r#"{{"sessions":[{}]{more}}}"#, entries.join(","))
    }

    pub(crate) fn ms(at: &str) -> i64 {
        DateTime::parse_from_rfc3339(at).unwrap().timestamp_millis()
    }

    /// `AfterATurn`: a chat whose first turn has ended.
    pub(crate) fn after_a_turn(provider: &str) -> (AcpChat, HostRecord) {
        let (mut chat, mut record, _) = open(provider);
        let turn = prompt(&mut chat, &mut record, "make the diagrams");
        chat.from_cli(&j(&response(id(&turn), &stopped("end_turn"))), &mut record, t0());
        assert_eq!("idle", record.agent_status);
        (chat, record)
    }

    pub(crate) fn schedule(id: &str, status: &str, update: bool) -> String {
        format!(
            r#"{{"sessionUpdate":"{}","toolCallId":"{id}","name":"schedule","args":{{"DurationSeconds":60,"Prompt":"say it","TimerCondition":"any"}},"status":"{status}","kind":"other","title":"Run schedule","rawInput":{{"DurationSeconds":60,"Prompt":"say it"}}}}"#,
            if update { "tool_call_update" } else { "tool_call" }
        )
    }

    pub(crate) fn running(id: &str, status: &str, update: bool) -> String {
        format!(
            r#"{{"sessionUpdate":"{}","toolCallId":"{id}","name":"run_command","status":"{status}","kind":"execute","title":"a long job","rawInput":{{"CommandLine":"a long job"}}{}}}"#,
            if update { "tool_call_update" } else { "tool_call" },
            if status == "completed" { r#","rawOutput":{"output":"done","exit_code":0}"# } else { "" }
        )
    }

    pub(crate) fn still_running(result: &Value) -> Vec<String> {
        result.get("running").and_then(Value::as_array).map_or_else(Vec::new, |ids| ids.iter().map(|i| i.as_str().unwrap().to_string()).collect())
    }

    /// `Head`: kind, tag, type, request and ok of a reply.
    pub(crate) fn head(e: &ChatEffect) -> (ChatEffectKind, String, String, String, bool) {
        let v = of(e);
        (e.kind, e.tag.clone(), ty(&v), s(&v, "request"), v["ok"].as_bool().unwrap())
    }

    pub(crate) fn names_in(frame: &Value, list: &str) -> Vec<String> {
        frame[list].as_array().unwrap().iter().map(|n| n.as_str().unwrap_or("").to_string()).collect()
    }

    pub(crate) fn seeded(effects: &[ChatEffect]) -> ChatSeed {
        single(effects.iter().filter(|e| e.kind == ChatEffectKind::Reset).collect::<Vec<_>>()).seed.clone().unwrap()
    }

    pub(crate) fn earlier(chat: &mut AcpChat, before: &str) -> Value {
        of(&single(chat.history("h1", before, "viewer-a")))
    }

    pub(crate) fn when(line: &Value) -> Option<String> {
        line.get("timestamp").and_then(Value::as_str).map(String::from)
    }

    pub(crate) fn under(line: &Value) -> Option<String> {
        line.get("parent_tool_use_id").and_then(Value::as_str).map(String::from)
    }

    pub(crate) fn parent(line: &Value) -> Option<String> {
        assert!(line.get("parent_tool_use_id").is_some(), "no parent_tool_use_id in {line}");
        under(line)
    }

    pub(crate) fn top(line: &Value) -> bool {
        let kind = ty(line);
        (kind == "user" || kind == "assistant") && under(line).is_none()
    }

    pub(crate) fn sub(line: &Value) -> Option<String> {
        if ty(line) == "system" { Some(s(line, "subtype")) } else { None }
    }

    pub(crate) fn seq(line: &Value) -> i64 {
        line["seq"].as_i64().unwrap()
    }

    /// A store of names a test can read after handing it to a chat.
    #[derive(Clone, Default)]
    pub(crate) struct SharedNames(pub Arc<Mutex<MemoryChatNames>>);

    impl ChatNameStore for SharedNames {
        fn of(&self, session: &str) -> String {
            self.0.lock().unwrap().of(session)
        }

        fn set(&mut self, session: &str, name: &str) -> bool {
            self.0.lock().unwrap().set(session, name)
        }
    }

    pub(crate) struct NoRoomForNames;

    impl ChatNameStore for NoRoomForNames {
        fn of(&self, _session: &str) -> String {
            String::new()
        }

        fn set(&mut self, _session: &str, _name: &str) -> bool {
            false
        }
    }

    #[derive(Default)]
    pub(crate) struct DiskState {
        pub kept: HashMap<String, Vec<AgyStep>>,
        pub helpers: HashMap<String, Vec<AgySubagent>>,
        pub swarms: HashMap<String, AgySwarmNews>,
    }

    /// The C# test `Disk`: what the agent keeps on disk, made up, and changeable after the chat has it.
    #[derive(Clone, Default)]
    pub(crate) struct FakeDisk(pub Arc<Mutex<DiskState>>);

    impl FakeDisk {
        pub(crate) fn keep(&self, conversation: &str, steps: Vec<AgyStep>) {
            self.0.lock().unwrap().kept.insert(conversation.to_string(), steps);
        }

        pub(crate) fn helpers(&self, conversation: &str, subagents: Vec<AgySubagent>) {
            self.0.lock().unwrap().helpers.insert(conversation.to_string(), subagents);
        }

        pub(crate) fn swarm(&self, conversation: &str, swarm: AgySwarmNews) {
            self.0.lock().unwrap().swarms.insert(conversation.to_string(), swarm);
        }
    }

    impl AgentDisk for FakeDisk {
        fn steps(&self, conversation: &str) -> Vec<AgyStep> {
            self.0.lock().unwrap().kept.get(conversation).cloned().unwrap_or_default()
        }

        fn subagents(&self, conversation: &str) -> Vec<AgySubagent> {
            self.0.lock().unwrap().helpers.get(conversation).cloned().unwrap_or_default()
        }

        fn swarm(&self, conversation: &str) -> Option<AgySwarmNews> {
            self.0.lock().unwrap().swarms.get(conversation).cloned()
        }
    }

    /// `Reopened`: a conversation of `turns` short exchanges, replayed into a chat that then serves it.
    pub(crate) fn reopened(provider: &str, turns: usize, budget: usize, disk: Option<FakeDisk>) -> (AcpChat, HostRecord, ChatSeed) {
        let mut chat = AcpChat::new(provider, CWD, "", "", "", "").with_budget(budget);
        if let Some(disk) = disk {
            chat = chat.with_disk(Box::new(disk));
        }
        let (mut chat, mut record, _) = open_chat(chat);
        let other = if provider == "Agy" { AGY_OTHER } else { OC_OTHER };
        let load = single(sent(&chat.resume("r1", other, "viewer-a")));
        for i in 1..=turns {
            chat.from_cli(&j(&update(other, &chunk_of("user_message_chunk", &format!("question {i}"), ""))), &mut record, t0());
            chat.from_cli(&j(&update(other, &chunk_of("agent_message_chunk", &format!("answer {i}"), ""))), &mut record, t0());
        }
        let loaded = chat.from_cli(&j(&response(id(&load), &if provider == "Agy" { agy_loaded() } else { oc_config() })), &mut record, t0());
        let seed = seeded(&loaded);
        (chat, record, seed)
    }

    pub(crate) fn spawning(id: &str, status: &str, role: &str, update: bool) -> String {
        format!(
            r#"{{"sessionUpdate":"{}","toolCallId":"{id}","name":"invoke_subagent","args":{{"Prompt":"List the files.","Role":"{role}","TypeName":"self"}},"status":"{status}","kind":"other","title":"Run invoke_subagent","rawInput":{{"Prompt":"List the files.","Role":"{role}","TypeName":"self"}}}}"#,
            if update { "tool_call_update" } else { "tool_call" }
        )
    }

    /// `StepsOf`: transcript lines as the steps the disk reader makes of them.
    pub(crate) fn steps_of(lines: &[String]) -> Vec<AgyStep> {
        lines.iter().map(|l| AgyStep::parse(l.as_bytes()).unwrap_or_else(|| panic!("not a step: {l}"))).collect()
    }

    /// `News`: what a look at disk found, each subagent numbered by when it was started.
    pub(crate) fn news(conversation: &str, subagents: Vec<(&str, &str, &str, Vec<AgyStep>)>) -> AgyNews {
        AgyNews {
            conversation: conversation.to_string(),
            subagents: subagents
                .into_iter()
                .enumerate()
                .map(|(i, (id, role, state, steps))| AgySubagentNews {
                    subagent: AgySubagent { id: id.into(), role: role.into(), type_name: "self".into(), state: state.into(), spawn_step: i as i32 + 2 },
                    steps,
                })
                .collect(),
            swarm: None,
        }
    }

    /// `Delegated`: a turn in which the agent starts one subagent and then ends its turn; the call is over at once.
    pub(crate) fn delegated(role: &str, ended: bool) -> (AcpChat, HostRecord, i64) {
        let (mut chat, mut record, _) = open("Agy");
        let turn = prompt(&mut chat, &mut record, "have a subagent list the files");
        chat.from_cli(&j(&update(AGY_ID, &spawning("call_sp1", "in_progress", role, false))), &mut record, after(4.0));
        chat.from_cli(&j(&update(AGY_ID, &spawning("call_sp1", "completed", role, true))), &mut record, after(5.0));
        if ended {
            chat.from_cli(&j(&response(id(&turn), &stopped("end_turn"))), &mut record, after(9.0));
        }
        (chat, record, id(&turn))
    }

    pub(crate) fn worker(name: &str, state: &str, activity: &str, steps: i32, heard: Option<DateTime<Utc>>, role: &str) -> AgyMember {
        AgyMember { name: name.into(), role: role.into(), state: state.into(), activity: activity.into(), steps, failed: false, heard_at: heard }
    }

    pub(crate) fn posted(seq: i64, agent: &str, said: &str, at: Option<DateTime<Utc>>) -> AgyPost {
        AgyPost { seq, agent: agent.into(), text: said.into(), at, channel: String::new(), kind: String::new(), is_control: false }
    }

    /// The C# `Swarmed(conversation, members, posts)` news.
    pub(crate) fn swarm_news(conversation: &str, members: Option<Vec<AgyMember>>, posts: Vec<AgyPost>) -> AgyNews {
        AgyNews {
            conversation: conversation.to_string(),
            subagents: Vec::new(),
            swarm: Some(AgySwarmNews { title: "Made-up swarm".into(), members, posts }),
        }
    }

    /// `Rested`: an Antigravity chat whose turn has ended, idle.
    pub(crate) fn rested() -> (AcpChat, HostRecord) {
        let (mut chat, mut record, _) = open("Agy");
        let turn = prompt(&mut chat, &mut record, "start a swarm");
        chat.from_cli(&j(&response(id(&turn), &stopped("end_turn"))), &mut record, after(5.0));
        assert_eq!("idle", record.agent_status);
        (chat, record)
    }

    pub(crate) fn swarm_call(id: &str) -> String {
        format!(
            r#"{{"sessionUpdate":"tool_call","toolCallId":"{id}","name":"swarm","status":"completed","kind":"other","title":"Run swarm","rawInput":{{"action":"add","name":"parser"}},"content":[{{"type":"content","content":{{"type":"text","text":"added parser"}}}}]}}"#
        )
    }

    #[test]
    fn the_harness_opens_both_agents() {
        for provider in ["Agy", "OpenCode"] {
            let (chat, record, opened) = open(provider);
            assert_eq!(session_of(provider), record.session_id);
            assert!(sent(&opened).is_empty());
            assert_eq!(vec!["catalog", "settings"], frames(&opened).iter().map(ty).collect::<Vec<_>>());
            assert_eq!(chat.catalog_frame().into_bytes(), opened.iter().find(|e| e.kind == ChatEffectKind::Frame).unwrap().data);
        }
    }
}
