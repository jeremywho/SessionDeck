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
    provider == "Agy" || provider == "OpenCode" || provider == "Aeh"
}

/// What the pane calls the agent ("Message …").
pub fn name_of(provider: &str) -> &str {
    match provider {
        "Agy" => "Antigravity",
        "Aeh" => "AEH",
        _ => provider,
    }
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
    initial_title: String,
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
            initial_title: String::new(),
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

    /// Name given when starting a brand-new conversation (ignored when resuming an existing one).
    pub fn with_initial_title(mut self, title: impl Into<String>) -> Self {
        if self.resume_id.is_empty() {
            self.initial_title = crate::chat_names::clean(&title.into());
        }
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
            let call = (start..before).find_map(|i| {
                let under = self.log_shape[i].1.as_str();
                if under.is_empty() || here.contains(under) || !asked.insert(under) {
                    return None;
                }
                (0..start).rev().find(|&j| self.log_shape[j].0 == under)
            });
            if let Some(call) = call {
                start = call;
                moved = true;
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
        if update.get("_meta").and_then(|m| m.get("opencode/child-session")).is_some() {
            return effects;
        }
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
            if let Some(j) = (call.0 + 1..lines.len().min(call.0 + 65)).find(|&j| ids[j] == result) {
                at = j;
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
                if !self.session.is_empty() && !self.initial_title.is_empty() {
                    let name = std::mem::take(&mut self.initial_title);
                    let _ = self.names.set(&self.session, &name);
                    self.given = name.clone();
                    self.titled = true;
                    self.title(&name, record, effects);
                }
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
                } else if stop == "max_turn_requests" {
                    "Reached the turn's tool-round limit. Send \"continue\" to keep going.".to_string()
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
        while start > 0 && before - start < PAGE_LINES && (start == before || size + (self.log[start - 1].len() as i64) < PAGE_BYTES) {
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

#[cfg(test)]
mod tests_part_a {
    use super::tests::*;
    use super::*;

    const OC_SHELL_PENDING: &str = r#"{"sessionUpdate":"tool_call","toolCallId":"call_b9ca73159a9d4bf9862d79cc","name":"shell","title":"shell","kind":"execute","status":"pending","locations":[{"path":"C:/Temp/acplab/ws"}],"rawInput":{"cwd":"C:/Temp/acplab/ws"}}"#;
    const OC_SHELL_RUNNING: &str = r#"{"sessionUpdate":"tool_call_update","toolCallId":"call_b9ca73159a9d4bf9862d79cc","status":"in_progress","kind":"execute","title":"echo acp-lab-one","locations":[{"path":"C:/Temp/acplab/ws"}],"rawInput":{"command":"echo acp-lab-one","cwd":"C:/Temp/acplab/ws"}}"#;
    const OC_SHELL_DONE: &str = r#"{"sessionUpdate":"tool_call_update","toolCallId":"call_b9ca73159a9d4bf9862d79cc","status":"completed","locations":[{"path":"C:/Temp/acplab/ws"}],"content":[{"type":"content","content":{"type":"text","text":"acp-lab-one\n"}}],"rawOutput":{"metadata":{"status":"completed","truncated":false,"exit":0}}}"#;
    const OC_WRITE_PENDING: &str = r#"{"sessionUpdate":"tool_call","toolCallId":"call_05116a2429364bc4a072b87a","name":"write","title":"write","kind":"edit","status":"pending","locations":[],"rawInput":{}}"#;
    const OC_WRITE_RUNNING: &str = r#"{"sessionUpdate":"tool_call_update","toolCallId":"call_05116a2429364bc4a072b87a","status":"in_progress","kind":"edit","title":"write","locations":[{"path":"C:\\Temp\\acplab\\ws\\note.txt"}],"rawInput":{"path":"C:\\Temp\\acplab\\ws\\note.txt","content":"alpha\n"}}"#;
    const OC_WRITE_DONE: &str = r#"{"sessionUpdate":"tool_call_update","toolCallId":"call_05116a2429364bc4a072b87a","status":"completed","locations":[{"path":"C:\\Temp\\acplab\\ws\\note.txt"}],"content":[{"type":"content","content":{"type":"text","text":"Created file successfully: note.txt"}}],"rawOutput":{"metadata":{"truncated":false}}}"#;
    const OC_EDIT_PENDING: &str = r#"{"sessionUpdate":"tool_call","toolCallId":"call_300be7e6465443679e13cb7f","name":"edit","title":"edit","kind":"edit","status":"pending","locations":[],"rawInput":{}}"#;
    const OC_EDIT_RUNNING: &str = r#"{"sessionUpdate":"tool_call_update","toolCallId":"call_300be7e6465443679e13cb7f","status":"in_progress","kind":"edit","title":"edit","locations":[{"path":"C:\\Temp\\acplab\\ws\\note.txt"}],"rawInput":{"path":"C:\\Temp\\acplab\\ws\\note.txt","oldString":"alpha","newString":"beta"}}"#;
    const OC_EDIT_DONE: &str = r#"{"sessionUpdate":"tool_call_update","toolCallId":"call_300be7e6465443679e13cb7f","status":"completed","locations":[{"path":"C:\\Temp\\acplab\\ws\\note.txt"}],"content":[{"type":"content","content":{"type":"text","text":"Edited note.txt (1 replacement)"}},{"type":"diff","path":"C:\\Temp\\acplab\\ws\\note.txt","oldText":"alpha\n","newText":"beta\n"}],"rawOutput":{"metadata":{"truncated":false}}}"#;

    const OC_DECLINED: &str = r#"{"sessionUpdate":"tool_call_update","toolCallId":"call_a6d68bfc353142359b6fbb5f","status":"failed","kind":"execute","title":"echo ask-two","locations":[{"path":"C:/Temp/acplab/ws-ask"}],"rawInput":{"command":"echo ask-two","cwd":"C:/Temp/acplab/ws-ask"},"content":[{"type":"content","content":{"type":"text","text":"The user declined this tool call"}}],"rawOutput":{"metadata":{},"error":"The user declined this tool call"}}"#;

    const AGY_RUN: &str = r#"{"sessionUpdate":"tool_call","toolCallId":"call_1797129992166531750","name":"run_command","args":{"CommandLine":"echo acp-lab-one","WaitMsBeforeAsync":5000,"toolSummary":"Echo acp-lab-one"},"status":"in_progress","kind":"execute","title":"echo acp-lab-one","rawInput":{"CommandLine":"echo acp-lab-one","WaitMsBeforeAsync":5000,"toolSummary":"Echo acp-lab-one"}}"#;
    const AGY_RUN_DONE: &str = r#"{"sessionUpdate":"tool_call_update","toolCallId":"call_1797129992166531750","name":"run_command","args":{"CommandLine":"echo acp-lab-one","WaitMsBeforeAsync":5000,"toolSummary":"Echo acp-lab-one"},"status":"completed","kind":"execute","title":"echo acp-lab-one","rawInput":{"CommandLine":"echo acp-lab-one","WaitMsBeforeAsync":5000,"toolSummary":"Echo acp-lab-one"},"rawOutput":{"output":"Created At: 2026-11-13T07:27:48-06:00\nCompleted At: 2026-11-13T07:27:48-06:00\nCommand exited with code 0.\n\nCommand output:\nacp-lab-one\r\n","exit_code":0},"content":[{"type":"content","content":{"type":"text","text":"Created At: 2026-11-13T07:27:48-06:00\nCompleted At: 2026-11-13T07:27:48-06:00\nCommand exited with code 0.\n\nCommand output:\nacp-lab-one\r\n"}}]}"#;
    const AGY_WRITE: &str = r#"{"sessionUpdate":"tool_call","toolCallId":"call_8020681131156347865","name":"write_file","args":{"Content":"alpha\n","Overwrite":true,"Path":"C:\\Temp\\acplab\\ws\\note.txt"},"status":"in_progress","kind":"edit","title":"File note.txt","locations":[{"path":"C:\\Temp\\acplab\\ws\\note.txt"}],"rawInput":{"Content":"alpha\n","Overwrite":true,"Path":"C:\\Temp\\acplab\\ws\\note.txt"}}"#;
    const AGY_EDIT: &str = r#"{"sessionUpdate":"tool_call","toolCallId":"call_13553632996387484225","name":"edit_file","args":{"Path":"C:\\Temp\\acplab\\ws\\note.txt","Replacement":"beta","Target":"alpha"},"status":"in_progress","kind":"edit","title":"File note.txt","locations":[{"path":"C:\\Temp\\acplab\\ws\\note.txt"}],"rawInput":{"Path":"C:\\Temp\\acplab\\ws\\note.txt","Replacement":"beta","Target":"alpha"}}"#;

    const OC_ASK_WRITE: &str = r#"{"jsonrpc":"2.0","id":1,"method":"session/request_permission","params":{"sessionId":"@SID@","toolCall":{"toolCallId":"call_776d054d20db47908f36315f","name":"write","title":"C:\\Temp\\acplab\\ws-ask\\ask.txt","kind":"edit","status":"pending","locations":[{"path":"C:\\Temp\\acplab\\ws-ask\\ask.txt"}],"rawInput":{"path":"C:\\Temp\\acplab\\ws-ask\\ask.txt","content":"alpha\n"},"content":[{"type":"diff","path":"C:\\Temp\\acplab\\ws-ask\\ask.txt","oldText":null,"newText":"alpha\n"}]},"options":[{"optionId":"once","kind":"allow_once","name":"Allow once"},{"optionId":"always","kind":"allow_always","name":"Always allow"},{"optionId":"reject","kind":"reject_once","name":"Reject"}]}}"#;

    const AGY_ASK: &str = r#"{"jsonrpc":"2.0","method":"session/request_permission","params":{"sessionId":"@SID@","toolCall":{"sessionUpdate":"tool_call","toolCallId":"call_1797129992166531750","name":"run_command","args":{"CommandLine":"echo acp-lab-one","WaitMsBeforeAsync":5000,"toolSummary":"Echo acp-lab-one"},"status":"pending","kind":"execute","title":"echo acp-lab-one","rawInput":{"CommandLine":"echo acp-lab-one","WaitMsBeforeAsync":5000,"toolSummary":"Echo acp-lab-one"}},"options":[{"optionId":"allow","name":"Allow","kind":"allow_once"},{"optionId":"deny","name":"Deny","kind":"reject_once"}]},"id":"@ID@"}"#;
    const OC_ASK: &str = r#"{"jsonrpc":"2.0","id":@ID@,"method":"session/request_permission","params":{"sessionId":"@SID@","toolCall":{"toolCallId":"@CALL@","name":"shell","title":"@CMD@","kind":"execute","status":"pending","locations":[{"path":"C:/Temp/acplab/ws-ask"}],"rawInput":{"command":"@CMD@","cwd":"C:/Temp/acplab/ws-ask"}},"options":[{"optionId":"once","kind":"allow_once","name":"Allow once"},{"optionId":"always","kind":"allow_always","name":"Always allow"},{"optionId":"reject","kind":"reject_once","name":"Reject"}]}}"#;
    const OC_RUNNING: &str = r#"{"sessionUpdate":"tool_call_update","toolCallId":"@CALL@","status":"in_progress","kind":"execute","title":"@CMD@","locations":[{"path":"C:/Temp/acplab/ws-ask"}],"rawInput":{"command":"@CMD@","cwd":"C:/Temp/acplab/ws-ask"}}"#;
    const OC_DONE: &str = r#"{"sessionUpdate":"tool_call_update","toolCallId":"@CALL@","status":"completed","locations":[{"path":"C:/Temp/acplab/ws-ask"}],"content":[{"type":"content","content":{"type":"text","text":"@OUT@\n"}}],"rawOutput":{"metadata":{"status":"completed","truncated":false,"exit":0}}}"#;

    const AGY_ASK_CALL: &str = r#"{"sessionUpdate":"tool_call","toolCallId":"call_8059714011965101313","name":"ask_question","status":"in_progress","kind":"other","title":"Run ask_question","rawInput":{"questions":[{"is_multi_select":false,"options":["(Recommended) Red, bright","Blue"],"question":"Pick primary color?"},{"is_multi_select":true,"options":["Cheese, cheddar","Pepperoni","Olives"],"question":"Pick toppings?"}]}}"#;
    const AGY_ELICIT: &str = r#"{"jsonrpc":"2.0","method":"elicitation/create","params":{"sessionId":"@SID@","toolCallId":"call_8059714011965101313","mode":"form","message":"The agent has 2 questions.","requestedSchema":{"type":"object","properties":{"q1":{"type":"string","title":"Pick primary color?","oneOf":[{"const":"1","title":"(Recommended) Red, bright"},{"const":"2","title":"Blue"}]},"q1_other":{"type":"string","title":"Other","description":"Optional free-form answer to: Pick primary color?"},"q2":{"type":"array","title":"Pick toppings?","items":{"anyOf":[{"const":"1","title":"Cheese, cheddar"},{"const":"2","title":"Pepperoni"},{"const":"3","title":"Olives"}]}},"q2_other":{"type":"string","title":"Other","description":"Optional free-form answer to: Pick toppings?"}}}},"id":"@ID@"}"#;

    const MB2: usize = 2 * 1024 * 1024;
    const WS: &str = r"C:\Temp\acplab\ws";

    fn agy_asking(id: &str) -> String {
        AGY_ASK.replace("@SID@", AGY_ID).replace("@ID@", id)
    }

    fn oc_asking(id: i32, call: &str, command: &str, session: &str) -> String {
        OC_ASK.replace("@SID@", session).replace("@ID@", &id.to_string()).replace("@CALL@", call).replace("@CMD@", command)
    }

    fn oc_run(call: &str, command: &str) -> String {
        OC_RUNNING.replace("@CALL@", call).replace("@CMD@", command)
    }

    fn oc_ran(call: &str, output: &str) -> String {
        OC_DONE.replace("@CALL@", call).replace("@OUT@", output)
    }

    fn agy_eliciting(id: &str, session: &str) -> String {
        AGY_ELICIT.replace("@SID@", session).replace("@ID@", id)
    }

    /// `Encoding.UTF8.GetString(e.Data)`.
    fn utf8(e: &ChatEffect) -> String {
        String::from_utf8(e.data.clone()).expect("effect data is UTF-8")
    }

    /// `Sent(effects)` each as `GetRawText()`: the bytes the chat wrote, not a re-serialization.
    fn raw_sent(effects: &[ChatEffect]) -> Vec<String> {
        effects.iter().filter(|e| e.kind == ChatEffectKind::ToCli).map(utf8).collect()
    }

    fn raw_frames(effects: &[ChatEffect]) -> Vec<String> {
        effects.iter().filter(|e| e.kind == ChatEffectKind::Frame).map(utf8).collect()
    }

    /// `effects.Single()`.
    fn only(effects: &[ChatEffect]) -> &ChatEffect {
        single(effects.iter().collect::<Vec<_>>())
    }

    /// `effects.Single(e => e.Kind == kind)`.
    fn only_of(effects: &[ChatEffect], kind: ChatEffectKind) -> &ChatEffect {
        single(effects.iter().filter(|e| e.kind == kind).collect::<Vec<_>>())
    }

    fn has_kind(effects: &[ChatEffect], kind: ChatEffectKind) -> bool {
        effects.iter().any(|e| e.kind == kind)
    }

    /// `FindIndex`: -1 when there is none.
    fn index_of(effects: &[ChatEffect], kind: ChatEffectKind) -> i64 {
        effects.iter().position(|e| e.kind == kind).map_or(-1, |i| i as i64)
    }

    /// `GetProperty(name).GetBoolean()`.
    fn flag(v: &Value, name: &str) -> bool {
        v.get(name).and_then(Value::as_bool).unwrap_or_else(|| panic!("no boolean {name} in {v}"))
    }

    /// `GetProperty(name).GetInt32()` / `GetInt64()`.
    fn int(v: &Value, name: &str) -> i64 {
        v.get(name).and_then(Value::as_i64).unwrap_or_else(|| panic!("no integer {name} in {v}"))
    }

    /// `GetProperty(name).EnumerateArray()`.
    fn items(v: &Value, name: &str) -> Vec<Value> {
        v.get(name).and_then(Value::as_array).cloned().unwrap_or_else(|| panic!("no array {name} in {v}"))
    }

    /// `GetProperty(name).GetArrayLength()`.
    fn count(v: &Value, name: &str) -> usize {
        items(v, name).len()
    }

    /// `JsonElement.GetString()` of an array element: a string, or null read as empty.
    fn string(v: &Value) -> String {
        match v {
            Value::String(t) => t.clone(),
            Value::Null => String::new(),
            other => panic!("not a string: {other}"),
        }
    }

    fn types(lines: &[Value]) -> Vec<String> {
        lines.iter().map(ty).collect()
    }

    fn event_types(lines: &[Value]) -> Vec<String> {
        lines.iter().map(|l| s(&l["event"], "type")).collect()
    }

    fn seed_lines(seed: &ChatSeed) -> Vec<Value> {
        seed.lines.iter().map(|b| l(b)).collect()
    }

    fn strings(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    fn pairs(v: &[(&str, &str)]) -> Vec<(String, String)> {
        v.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect()
    }

    fn first_prompt_text(m: &Value) -> String {
        s(&params(m)["prompt"][0], "text")
    }

    #[test]
    fn it_offers_the_agent_nothing_and_opens_a_new_session_in_the_folder() {
        let mut chat = AcpChat::new("Agy", CWD, "", "", "", "");
        let mut record = HostRecord::default();
        let hello = single(sent(&chat.start()));
        let p = params(&hello);
        assert_eq!(("initialize", "2.0", 1), (method(&hello).as_str(), s(&hello, "jsonrpc").as_str(), int(&p, "protocolVersion")));
        let can = &p["clientCapabilities"];
        assert_eq!((false, false, false), (flag(&can["fs"], "readTextFile"), flag(&can["fs"], "writeTextFile"), flag(can, "terminal")));
        assert!(can["elicitation"]["form"].is_object());

        let create = single(sent(&chat.from_cli(&j(&response(id(&hello), AGY_INIT)), &mut record, t0())));
        assert_eq!(("session/new", CWD, 0), (method(&create).as_str(), s(&params(&create), "cwd").as_str(), count(&params(&create), "mcpServers")));
        assert_ne!(id(&hello), id(&create));

        let opened = chat.from_cli(&j(&response(id(&create), &agy_new())), &mut record, t0());
        assert!(sent(&opened).is_empty());
        assert_eq!((AGY_ID, "gemini-4-carbon", "medium", "default"), (record.session_id.as_str(), record.model.as_str(), record.effort.as_str(), record.permission_mode.as_str()));
        let shown = frames(&opened);
        assert_eq!(strings(&["catalog", "settings"]), types(&shown));
        let catalog = &shown[0];
        assert_eq!("Antigravity", s(catalog, "agent"));
        assert_eq!(
            vec![
                ("gemini-4-carbon".to_string(), "Gemini 4 Carbon".to_string(), "low,medium,high".to_string()),
                ("gemini-4-argon".to_string(), "Gemini 4 Argon".to_string(), "low,medium,high".to_string()),
            ],
            items(catalog, "models").iter().map(|m| (s(m, "value"), s(m, "name"), items(m, "efforts").iter().map(string).collect::<Vec<_>>().join(","))).collect::<Vec<_>>()
        );
        assert_eq!(
            strings(&["default|Default|Default", "accept-edits|Accept edits|Accept edits", "plan|Plan|Plan"]),
            items(catalog, "modes").iter().map(|m| m.as_array().unwrap().iter().map(string).collect::<Vec<_>>().join("|")).collect::<Vec<_>>()
        );
        let raw = raw_frames(&opened);
        assert_eq!(raw[0], chat.catalog_frame());
        let settings = &shown[1];
        assert_eq!(("default", "gemini-4-carbon", "medium"), (s(settings, "mode").as_str(), s(settings, "model").as_str(), s(settings, "effort").as_str()));
        assert_eq!(raw[1], chat.settings_frame());
    }

    #[test]
    fn open_codes_effort_option_has_its_own_id_and_is_still_read_as_the_effort() {
        let (chat, record, opened) = open("OpenCode");
        assert_eq!((OC_ID, "opencode/gemini-4-hydrogen", "default", "build"), (record.session_id.as_str(), record.model.as_str(), record.effort.as_str(), record.permission_mode.as_str()));
        let catalog = single_where(frames(&opened), |f| ty(f) == "catalog");
        assert_eq!("OpenCode", s(&catalog, "agent"));
        assert_eq!("low,high,max,default", items(&catalog["models"][0], "efforts").iter().map(string).collect::<Vec<_>>().join(","));
        assert_eq!(strings(&["build", "plan"]), items(&catalog, "modes").iter().map(|m| string(&m[0])).collect::<Vec<_>>());
        let settings = j(&chat.settings_frame());
        assert_eq!(("build", "opencode/gemini-4-hydrogen", "default"), (s(&settings, "mode").as_str(), s(&settings, "model").as_str(), s(&settings, "effort").as_str()));
    }

    #[test]
    fn a_session_started_on_a_conversation_reopens_it_and_the_replay_becomes_the_scrollback() {
        let mut chat = AcpChat::new("OpenCode", CWD, OC_ID, "", "", "");
        let mut record = HostRecord::default();
        let hello = single(sent(&chat.start()));
        let load = single(sent(&chat.from_cli(&j(&response(id(&hello), OC_INIT)), &mut record, t0())));
        assert_eq!(("session/load", OC_ID, CWD), (method(&load).as_str(), s(&params(&load), "sessionId").as_str(), s(&params(&load), "cwd").as_str()));
        assert!(chat.from_viewer(&j(&user_says("what next")), &mut record, t0()).is_empty());

        for told in [
            chunk_of("user_message_chunk", "Do these in order, one tool call each.", "msg_1d5188c07001fdiBvEW46G1J9u"),
            chunk_of("agent_message_chunk", "I'll do these three steps in order.", "msg_1d5188c24001bKuq4rxATpy9ex"),
            r#"{"sessionUpdate":"tool_call","toolCallId":"call_b9ca73159a9d4bf9862d79cc","name":"shell","title":"echo acp-lab-one","kind":"execute","status":"pending","locations":[{"path":"C:\\Temp\\acplab\\ws"}],"rawInput":{"command":"echo acp-lab-one","cwd":"C:\\Temp\\acplab\\ws"}}"#.to_string(),
            OC_SHELL_DONE.to_string(),
            chunk_of("agent_message_chunk", "done", "msg_1d518aac6001wQC1v4NzTuijhq"),
        ] {
            assert!(chat.from_cli(&j(&update(OC_ID, &told)), &mut record, t0()).is_empty());
        }

        let loaded = chat.from_cli(&j(&response(id(&load), &oc_config())), &mut record, t0());
        let reset = only_of(&loaded, ChatEffectKind::Reset);
        let seed = reset.seed.as_ref().expect("a reset carries a seed");
        assert_eq!((OC_ID, "Do these in order, one tool call each.", "", false), (seed.session.as_str(), seed.title.as_str(), seed.path.as_str(), seed.earlier));
        let lines = seed_lines(seed);
        assert_eq!(
            pairs(&[
                ("user", "msg_1d5188c07001fdiBvEW46G1J9u"),
                ("assistant", "msg_1d5188c24001bKuq4rxATpy9ex"),
                ("assistant", "call_b9ca73159a9d4bf9862d79cc"),
                ("user", "call_b9ca73159a9d4bf9862d79cc:r"),
                ("assistant", "msg_1d518aac6001wQC1v4NzTuijhq"),
            ]),
            lines.iter().map(|l| (ty(l), s(l, "uuid"))).collect::<Vec<_>>()
        );
        for line in &lines {
            assert!(flag(line, "history"));
        }
        assert_eq!(
            ("Do these in order, one tool call each.", "I'll do these three steps in order.", "done"),
            (said(&lines[0]).as_str(), said(&lines[1]).as_str(), said(&lines[4]).as_str())
        );
        assert_eq!(("tool_use", "Shell", "echo acp-lab-one"), (s(&block(&lines[2]), "type").as_str(), s(&block(&lines[2]), "name").as_str(), s(&block(&lines[2])["input"], "command").as_str()));
        assert_eq!(("tool_result", "acp-lab-one\n", false), (s(&block(&lines[3]), "type").as_str(), s(&block(&lines[3]), "content").as_str(), flag(&block(&lines[3]), "is_error")));
        assert_eq!((OC_ID, "Do these in order, one tool call each."), (record.session_id.as_str(), record.title.as_str()));

        assert!(!sent(&loaded).iter().any(|m| method(m) == "session/prompt"));
        assert!(chat.tick(&mut record, after(0.5)).is_empty());
        let released = chat.tick(&mut record, after(1.0));
        let asked = single_where(sent(&released), |m| method(m) == "session/prompt");
        assert_eq!(("session/prompt", OC_ID, "what next"), (method(&asked).as_str(), s(&params(&asked), "sessionId").as_str(), first_prompt_text(&asked).as_str()));
        assert_eq!("what next", said(&single_where(kept(&released), |l| ty(l) == "user")));
    }

    #[test]
    fn a_conversation_reopened_at_the_start_takes_the_name_the_agent_lists_it_under() {
        let mut chat = AcpChat::new("OpenCode", CWD, OC_ID, "", "", "");
        let mut record = HostRecord::default();
        let hello = single(sent(&chat.start()));
        let load = single(sent(&chat.from_cli(&j(&response(id(&hello), OC_INIT)), &mut record, t0())));
        chat.from_cli(&j(&update(OC_ID, &chunk_of("user_message_chunk", "Do these in order, one tool call each.", "msg_1d5188c07001fdiBvEW46G1J9u"))), &mut record, t0());
        let loaded = chat.from_cli(&j(&response(id(&load), &oc_config())), &mut record, t0());
        assert_eq!("Do these in order, one tool call each.", record.title);
        let lookup = single(sent(&loaded));
        assert_eq!(("session/list", CWD), (method(&lookup).as_str(), s(&params(&lookup), "cwd").as_str()));
        assert!(index_of(&loaded, ChatEffectKind::Reset) < index_of(&loaded, ChatEffectKind::ToCli), "the name is asked for once the scrollback is the conversation's");

        let named = chat.from_cli(
            &j(&response(
                id(&lookup),
                &page(
                    Some("eyJvcmRlciI6ImRlc2MifQ"),
                    &[
                        listed(OC_OTHER, Some(WS), "Exact reply instruction", "2026-11-13T13:26:56.168Z"),
                        listed(OC_ID, Some(WS), "Create and update note.txt", "2026-11-13T13:28:47.366Z"),
                    ],
                ),
            )),
            &mut record,
            t0(),
        );
        let frame = of(only(&named));
        assert_eq!((ChatEffectKind::Frame, "title", "Create and update note.txt"), (only(&named).kind, ty(&frame).as_str(), s(&frame, "title").as_str()));
        assert_eq!("Create and update note.txt", record.title);

        let again = single(sent(&chat.sessions("s1", "viewer-a")));
        chat.from_cli(&j(&response(id(&again), &page(None, &[listed(OC_OTHER, Some(WS), "Exact reply instruction", "2026-11-13T13:26:56.168Z")]))), &mut record, t0());
        let moved = single(sent(&chat.resume("r1", OC_OTHER, "viewer-a")));
        let there = chat.from_cli(&j(&response(id(&moved), &oc_config())), &mut record, t0());
        assert_eq!("Exact reply instruction", only_of(&there, ChatEffectKind::Reset).seed.as_ref().unwrap().title);
        assert!(sent(&there).is_empty());
    }

    #[test]
    fn a_name_that_arrives_for_a_conversation_since_left_is_not_given_to_the_one_open_now() {
        let mut chat = AcpChat::new("OpenCode", CWD, OC_ID, "", "", "");
        let mut record = HostRecord::default();
        let hello = single(sent(&chat.start()));
        let load = single(sent(&chat.from_cli(&j(&response(id(&hello), OC_INIT)), &mut record, t0())));
        let lookup = single(sent(&chat.from_cli(&j(&response(id(&load), &oc_config())), &mut record, t0())));
        let moved = single(sent(&chat.resume("r1", OC_OTHER, "viewer-a")));
        chat.from_cli(&j(&response(id(&moved), &oc_config())), &mut record, t0());
        let before = record.title.clone();

        let late = chat.from_cli(&j(&response(id(&lookup), &page(None, &[listed(OC_ID, Some(WS), "Create and update note.txt", "2026-11-13T13:28:47.366Z")]))), &mut record, t0());
        assert!(!has_kind(&late, ChatEffectKind::Frame));
        assert_eq!(before, record.title);
    }

    #[test]
    fn a_name_said_during_the_replay_is_the_reopened_conversations_and_is_not_asked_for() {
        let (mut chat, mut record, _) = open("OpenCode");
        let before = record.title.clone();
        let moved = single(sent(&chat.resume("r1", OC_OTHER, "viewer-a")));
        assert!(chat.from_cli(&j(&update(OC_OTHER, r#"{"sessionUpdate":"session_info_update","title":"Exact reply instruction"}"#)), &mut record, t0()).is_empty());
        assert_eq!(before, record.title);
        let there = chat.from_cli(&j(&response(id(&moved), &oc_config())), &mut record, t0());
        assert_eq!("Exact reply instruction", only_of(&there, ChatEffectKind::Reset).seed.as_ref().unwrap().title);
        assert_eq!("Exact reply instruction", record.title);
        assert!(sent(&there).is_empty());
    }

    fn a_rename_is_kept_here_and_nothing_is_said_to_the_agent(provider: &str) {
        let names = SharedNames::default();
        let mut chat = AcpChat::new(provider, CWD, "", "", "", "").with_names(Box::new(names.clone()));
        let mut record = HostRecord::default();
        let hello = single(sent(&chat.start()));
        let create = single(sent(&chat.from_cli(&j(&response(id(&hello), init_of(provider))), &mut record, t0())));
        chat.from_cli(&j(&response(id(&create), &new_of(provider))), &mut record, t0());
        let session = session_of(provider);

        let renamed = chat.rename("n1", "ship the thing", "viewer-a", &mut record);
        assert!(sent(&renamed).is_empty());
        assert!(kept(&renamed).is_empty());
        assert!(passed(&renamed).is_empty());
        let title = single(frames(&renamed));
        assert_eq!(("title", "ship the thing"), (ty(&title).as_str(), s(&title, "title").as_str()));
        let reply = only_of(&renamed, ChatEffectKind::Reply);
        assert_eq!(("viewer-a", r#"{"type":"renamed","request":"n1","ok":true,"name":"ship the thing"}"#), (reply.tag.as_str(), utf8(reply).as_str()));
        assert_eq!(("ship the thing", "ship the thing"), (record.title.as_str(), names.of(session).as_str()));

        let turn = prompt(&mut chat, &mut record, "what is left to do");
        assert_eq!("ship the thing", record.title);
        assert!(!has_kind(&chat.from_cli(&j(&update(session, r#"{"sessionUpdate":"session_info_update","title":"Remaining Work Summary"}"#)), &mut record, t0()), ChatEffectKind::Frame));
        assert_eq!("ship the thing", record.title);

        let again = chat.rename("n2", "ship it today", "viewer-a", &mut record);
        assert!(sent(&again).is_empty());
        assert_eq!(("ship it today", "ship it today"), (record.title.as_str(), names.of(session).as_str()));
        chat.from_cli(&j(&response(id(&turn), &stopped("end_turn"))), &mut record, t0());
        assert_eq!("ship it today", record.title);
    }

    #[test]
    fn a_rename_is_kept_here_and_nothing_is_said_to_the_agent_agy() {
        a_rename_is_kept_here_and_nothing_is_said_to_the_agent("Agy");
    }

    #[test]
    fn a_rename_is_kept_here_and_nothing_is_said_to_the_agent_open_code() {
        a_rename_is_kept_here_and_nothing_is_said_to_the_agent("OpenCode");
    }

    #[test]
    fn an_initial_title_on_a_new_conversation_is_persisted_and_survives_prompt_and_auto_title() {
        let names = SharedNames::default();
        let mut chat = AcpChat::new("Agy", CWD, "", "", "", "")
            .with_names(Box::new(names.clone()))
            .with_initial_title("  My\nCustom   Tab  ");
        let mut record = HostRecord { title: "My Custom Tab".into(), ..Default::default() };
        let hello = single(sent(&chat.start()));
        // Initial prompt arrives before session/new completes, just as HostProgram queues spec.initial_prompt.
        assert!(chat.from_viewer(&j(r#"{"type":"user","message":{"role":"user","content":"Investigate the whole pipeline"}}"#), &mut record, t0()).is_empty());
        let create = single(sent(&chat.from_cli(&j(&response(id(&hello), init_of("Agy"))), &mut record, t0())));
        let opened = chat.from_cli(&j(&response(id(&create), &new_of("Agy"))), &mut record, t0());
        let session = session_of("Agy");

        assert_eq!(record.title, "My Custom Tab");
        assert_eq!(names.of(session), "My Custom Tab");
        assert!(sent(&opened).iter().any(|m| s(m, "method") == "session/prompt"), "initial prompt should run without clobbering title");

        // Agent's auto-generated title must not replace the explicit initial title.
        let info = chat.from_cli(&j(&update(session, r#"{"sessionUpdate":"session_info_update","title":"Investigate Pipeline Summary"}"#)), &mut record, t0());
        assert!(!has_kind(&info, ChatEffectKind::Frame));
        assert_eq!(record.title, "My Custom Tab");

        // Reopening the conversation restores the persisted name, and with_initial_title on a resumed session does not overwrite ChatNames.
        let mut reopened = AcpChat::new("Agy", CWD, session, "", "", "")
            .with_names(Box::new(names.clone()))
            .with_initial_title("Should Be Ignored On Resume");
        let mut re_record = HostRecord::default();
        let hello2 = single(sent(&reopened.start()));
        let load = single(sent(&reopened.from_cli(&j(&response(id(&hello2), init_of("Agy"))), &mut re_record, t0())));
        let loaded = reopened.from_cli(&j(&response(id(&load), &agy_loaded())), &mut re_record, t0());
        assert_eq!(only_of(&loaded, ChatEffectKind::Reset).seed.as_ref().unwrap().title, "My Custom Tab");
        assert_eq!(re_record.title, "My Custom Tab");
        assert_eq!(names.of(session), "My Custom Tab");

        // Resuming an un-renamed conversation with a carried host title must NOT lock it into ChatNames.
        let other_names = SharedNames::default();
        let mut resumed_plain = AcpChat::new("Agy", CWD, session, "", "", "")
            .with_names(Box::new(other_names.clone()))
            .with_initial_title("Auto Title Carried On Restart");
        let mut plain_record = HostRecord::default();
        let hello3 = single(sent(&resumed_plain.start()));
        let load3 = single(sent(&resumed_plain.from_cli(&j(&response(id(&hello3), init_of("Agy"))), &mut plain_record, t0())));
        resumed_plain.from_cli(&j(&response(id(&load3), &agy_loaded())), &mut plain_record, t0());
        assert_eq!(other_names.of(session), "");
    }

    #[test]
    fn a_rename_with_no_conversation_or_nowhere_to_keep_it_is_refused_and_changes_nothing() {
        let mut early = AcpChat::new("OpenCode", CWD, "", "", "", "");
        let mut record = HostRecord::default();
        let hello = single(sent(&early.start()));
        early.from_cli(&j(&response(id(&hello), OC_INIT)), &mut record, t0());
        let none = single(early.rename("n1", "too soon", "viewer-a", &mut record));
        assert_eq!(
            (ChatEffectKind::Reply, "viewer-a", r#"{"type":"renamed","request":"n1","ok":false,"error":"There is no conversation to name yet."}"#),
            (none.kind, none.tag.as_str(), utf8(&none).as_str())
        );

        let mut full = AcpChat::new("OpenCode", CWD, "", "", "", "").with_names(Box::new(NoRoomForNames));
        let hello = single(sent(&full.start()));
        let create = single(sent(&full.from_cli(&j(&response(id(&hello), OC_INIT)), &mut record, t0())));
        full.from_cli(&j(&response(id(&create), &oc_new())), &mut record, t0());
        let unsaved = single(full.rename("n2", "nowhere to go", "viewer-b", &mut record));
        assert_eq!((ChatEffectKind::Reply, r#"{"type":"renamed","request":"n2","ok":false,"error":"The name could not be saved."}"#), (unsaved.kind, utf8(&unsaved).as_str()));
        assert_eq!("", record.title);

        let (mut moving, mut moved, _) = open("OpenCode");
        single(sent(&moving.resume("r1", OC_OTHER, "viewer-a")));
        let changing = single(moving.rename("n3", "mid move", "viewer-a", &mut moved));
        assert_eq!(r#"{"type":"renamed","request":"n3","ok":false,"error":"The session is already changing."}"#, utf8(&changing));
    }

    #[test]
    fn a_given_name_stays_with_its_conversation_through_a_restart_a_move_and_the_list() {
        let mut names = SharedNames::default();
        names.set(OC_ID, "ship the thing");

        let mut chat = AcpChat::new("OpenCode", CWD, OC_ID, "", "", "").with_names(Box::new(names.clone()));
        let mut record = HostRecord::default();
        let hello = single(sent(&chat.start()));
        let load = single(sent(&chat.from_cli(&j(&response(id(&hello), OC_INIT)), &mut record, t0())));
        chat.from_cli(&j(&update(OC_ID, &chunk_of("user_message_chunk", "Do these in order, one tool call each.", "msg_1d5188c07001fdiBvEW46G1J9u"))), &mut record, t0());
        let loaded = chat.from_cli(&j(&response(id(&load), &oc_config())), &mut record, t0());
        assert_eq!("ship the thing", only_of(&loaded, ChatEffectKind::Reset).seed.as_ref().unwrap().title);
        assert_eq!("ship the thing", record.title);
        assert!(sent(&loaded).is_empty());

        let list = single(sent(&chat.sessions("s1", "viewer-a")));
        names.set(OC_THIRD, "the ask lab");
        let listed_frame = of(&single(chat.from_cli(
            &j(&response(
                id(&list),
                &page(
                    None,
                    &[
                        listed(OC_OTHER, Some(WS), "Exact reply instruction", "2026-11-13T13:26:56.168Z"),
                        listed(OC_THIRD, Some(WS), "Create ask.txt with alpha", "2026-11-13T13:48:00.000Z"),
                    ],
                ),
            )),
            &mut record,
            t0(),
        )));
        assert_eq!(
            pairs(&[(OC_THIRD, "the ask lab"), (OC_OTHER, "Exact reply instruction")]),
            items(&listed_frame, "sessions").iter().map(|e| (s(e, "id"), s(e, "title"))).collect::<Vec<_>>()
        );

        let moved = single(sent(&chat.resume("r1", OC_OTHER, "viewer-a")));
        let there = chat.from_cli(&j(&response(id(&moved), &oc_config())), &mut record, t0());
        assert_eq!("Exact reply instruction", only_of(&there, ChatEffectKind::Reset).seed.as_ref().unwrap().title);
        let told = chat.from_cli(&j(&update(OC_OTHER, r#"{"sessionUpdate":"session_info_update","title":"Exact Reply"}"#)), &mut record, t0());
        assert_eq!("Exact Reply", s(&single(frames(&told)), "title"));
        let home = single(sent(&chat.resume("r2", OC_ID, "viewer-a")));
        let back = chat.from_cli(&j(&response(id(&home), &oc_config())), &mut record, t0());
        assert_eq!("ship the thing", only_of(&back, ChatEffectKind::Reset).seed.as_ref().unwrap().title);
    }

    #[test]
    fn a_name_looked_up_in_the_agents_list_does_not_replace_one_given_meanwhile() {
        let mut chat = AcpChat::new("OpenCode", CWD, OC_ID, "", "", "");
        let mut record = HostRecord::default();
        let hello = single(sent(&chat.start()));
        let load = single(sent(&chat.from_cli(&j(&response(id(&hello), OC_INIT)), &mut record, t0())));
        let lookup = single(sent(&chat.from_cli(&j(&response(id(&load), &oc_config())), &mut record, t0())));
        chat.rename("n1", "ship the thing", "viewer-a", &mut record);
        let late = chat.from_cli(&j(&response(id(&lookup), &page(None, &[listed(OC_ID, Some(WS), "Create and update note.txt", "2026-11-13T13:28:47.366Z")]))), &mut record, t0());
        assert!(!has_kind(&late, ChatEffectKind::Frame));
        assert_eq!("ship the thing", record.title);
    }

    #[test]
    fn an_agent_that_cannot_list_is_not_asked_for_the_name() {
        const LOADS_ONLY: &str = r#"{"protocolVersion":1,"agentCapabilities":{"loadSession":true,"promptCapabilities":{"embeddedContext":true,"image":true},"sessionCapabilities":{"additionalDirectories":{},"close":{}}},"agentInfo":{"name":"OpenCode","version":"2.2.6"}}"#;
        let mut chat = AcpChat::new("OpenCode", CWD, OC_ID, "", "", "");
        let mut record = HostRecord::default();
        let hello = single(sent(&chat.start()));
        let load = single(sent(&chat.from_cli(&j(&response(id(&hello), LOADS_ONLY)), &mut record, t0())));
        assert_eq!("session/load", method(&load));
        assert!(sent(&chat.from_cli(&j(&response(id(&load), &oc_config())), &mut record, t0())).is_empty());
    }

    #[test]
    fn the_conversation_it_was_started_on_being_gone_starts_a_new_one_and_says_so() {
        let mut chat = AcpChat::new("OpenCode", CWD, OC_OTHER, "", "", "");
        let mut record = HostRecord::default();
        let hello = single(sent(&chat.start()));
        let load = single(sent(&chat.from_cli(&j(&response(id(&hello), OC_INIT)), &mut record, t0())));
        assert_eq!("session/load", method(&load));
        let failed = chat.from_cli(&j(&failure(id(&load), "Session not found")), &mut record, t0());
        assert_eq!("session/new", method(&single(sent(&failed))));
        let note = single(kept(&failed));
        assert_eq!(
            ("host", "stderr", "Could not resume that conversation: Session not found A new one was started."),
            (ty(&note).as_str(), s(&note, "subtype").as_str(), s(&note, "text").as_str())
        );
        assert!(!has_kind(&failed, ChatEffectKind::Reset));
        chat.from_cli(&j(&response(id(&single(sent(&failed))), &oc_new())), &mut record, t0());
        assert_eq!(OC_ID, record.session_id);
    }

    #[test]
    fn a_session_the_agent_would_not_open_is_asked_for_again_by_the_next_message_and_nothing_typed_is_lost() {
        let mut chat = AcpChat::new("OpenCode", CWD, "", "", "", "");
        let mut record = HostRecord::default();
        let hello = single(sent(&chat.start()));
        let create = single(sent(&chat.from_cli(&j(&response(id(&hello), OC_INIT)), &mut record, t0())));
        assert!(chat.from_viewer(&j(&user_says("typed early")), &mut record, t0()).is_empty());
        let failed = chat.from_cli(&j(&failure(id(&create), "Internal error: Internal service failure")), &mut record, t0());
        assert!(sent(&failed).is_empty());
        let note = single(kept(&failed));
        assert_eq!(
            ("host", "stderr", "OpenCode could not start a conversation: Internal error: Internal service failure Send a message to try again."),
            (ty(&note).as_str(), s(&note, "subtype").as_str(), s(&note, "text").as_str())
        );

        let again = single(sent(&chat.from_viewer(&j(&user_says("hello?")), &mut record, t0())));
        assert_eq!(("session/new", CWD), (method(&again).as_str(), s(&params(&again), "cwd").as_str()));
        assert_ne!(id(&create), id(&again));
        assert!(sent(&chat.from_viewer(&j(&user_says("still there?")), &mut record, t0())).is_empty());

        let opened = chat.from_cli(&j(&response(id(&again), &oc_new())), &mut record, t0());
        assert_eq!(OC_ID, record.session_id);
        let first = single(sent(&opened));
        assert_eq!(("session/prompt", "typed early"), (method(&first).as_str(), first_prompt_text(&first).as_str()));
        let second = single(sent(&chat.from_cli(&j(&response(id(&first), &stopped("end_turn"))), &mut record, t0())));
        assert_eq!("hello?", first_prompt_text(&second));
        let third = single(sent(&chat.from_cli(&j(&response(id(&second), &stopped("end_turn"))), &mut record, t0())));
        assert_eq!("still there?", first_prompt_text(&third));
    }

    #[test]
    fn an_agent_that_cannot_load_gets_a_new_session_and_a_move_is_refused() {
        let mut chat = AcpChat::new("OpenCode", CWD, OC_OTHER, "", "", "");
        let mut record = HostRecord::default();
        let hello = single(sent(&chat.start()));
        let create = single(sent(&chat.from_cli(&j(&response(id(&hello), BARE_INIT)), &mut record, t0())));
        assert_eq!("session/new", method(&create));
        chat.from_cli(&j(&response(id(&create), &oc_new())), &mut record, t0());

        let refused = single(chat.resume("r1", OC_THIRD, "viewer-a"));
        assert_eq!((ChatEffectKind::Reply, "viewer-a"), (refused.kind, refused.tag.as_str()));
        assert_eq!(("resumed", false, "OpenCode cannot reopen a conversation."), (ty(&of(&refused)).as_str(), flag(&of(&refused), "ok"), s(&of(&refused), "error").as_str()));
        let listed_reply = single(chat.sessions("s1", "viewer-a"));
        assert_eq!((ChatEffectKind::Reply, "viewer-a", 0), (listed_reply.kind, listed_reply.tag.as_str(), count(&of(&listed_reply), "sessions")));
    }

    #[test]
    fn what_a_restarted_session_had_is_put_back_once_and_only_when_the_agent_offers_it() {
        let (mut chat, mut record, opened) = open_with("OpenCode", "opencode/deepseek-v4.1-flash-free", "high", "plan", MB2);
        let sets = sent(&opened);
        for set_one in &sets {
            assert_eq!(("session/set_config_option", OC_ID), (method(set_one).as_str(), s(&params(set_one), "sessionId").as_str()));
        }
        assert_eq!(
            pairs(&[("model", "opencode/deepseek-v4.1-flash-free"), ("effort", "high"), ("mode", "plan")]),
            sets.iter().map(|m| (s(&params(m), "configId"), s(&params(m), "value"))).collect::<Vec<_>>()
        );

        let taken = chat.from_cli(&j(&response(id(&sets[0]), &oc_config_with("opencode/deepseek-v4.1-flash-free", "default", "build"))), &mut record, t0());
        assert!(passed(&taken).is_empty());
        assert_eq!(strings(&["catalog", "settings"]), types(&frames(&taken)));
        assert_eq!("opencode/deepseek-v4.1-flash-free", record.model);

        let load = single(sent(&chat.resume("r1", OC_OTHER, "viewer-a")));
        let loaded = chat.from_cli(&j(&response(id(&load), &oc_config())), &mut record, t0());
        assert!(!sent(&loaded).iter().any(|m| method(m) == "session/set_config_option"));

        let (_, _, agy) = open_with("Agy", "gemini-4-carbon", "high", "yolo", MB2);
        let only_set = single(sent(&agy));
        assert_eq!(("thought_level", "high"), (s(&params(&only_set), "configId").as_str(), s(&params(&only_set), "value").as_str()));
    }

    #[test]
    fn a_restarted_session_reopened_by_load_is_put_back_after_the_load_answers() {
        let mut chat = AcpChat::new("OpenCode", CWD, OC_ID, "opencode/deepseek-v4.1-flash-free", "default", "plan");
        let mut record = HostRecord::default();
        let hello = single(sent(&chat.start()));
        let load = single(sent(&chat.from_cli(&j(&response(id(&hello), OC_INIT)), &mut record, t0())));
        assert_eq!("session/load", method(&load));
        assert!(chat.from_cli(&j(&update(OC_ID, &chunk_of("agent_message_chunk", "done", "msg_1d518aac6001wQC1v4NzTuijhq"))), &mut record, t0()).is_empty());
        let loaded = chat.from_cli(&j(&response(id(&load), &oc_config())), &mut record, t0());
        let sets: Vec<Value> = sent(&loaded).into_iter().filter(|m| method(m) != "session/list").collect();
        for set_one in &sets {
            assert_eq!(("session/set_config_option", OC_ID), (method(set_one).as_str(), s(&params(set_one), "sessionId").as_str()));
        }
        assert_eq!(pairs(&[("model", "opencode/deepseek-v4.1-flash-free"), ("mode", "plan")]), sets.iter().map(|m| (s(&params(m), "configId"), s(&params(m), "value"))).collect::<Vec<_>>());
        assert!(has_kind(&loaded, ChatEffectKind::Reset));
    }

    #[test]
    fn a_setting_a_viewer_picks_goes_to_the_agent_by_its_option_id_and_the_viewer_hears_how_it_went() {
        let (mut chat, mut record, _) = open("OpenCode");
        let model = chat.from_viewer(&j(&set("sd-set-1", r#"{"subtype":"set_model","model":"opencode/big-pickle"}"#)), &mut record, t0());
        assert!(passed(&model).is_empty());
        let asked = single(sent(&model));
        assert_eq!(
            ("session/set_config_option", OC_ID, "model", "opencode/big-pickle"),
            (method(&asked).as_str(), s(&params(&asked), "sessionId").as_str(), s(&params(&asked), "configId").as_str(), s(&params(&asked), "value").as_str())
        );
        let done = chat.from_cli(&j(&response(id(&asked), &oc_config_with("opencode/big-pickle", "default", "build"))), &mut record, t0());
        let told = single(passed(&done))["response"].clone();
        assert_eq!(("success", "sd-set-1", "build"), (s(&told, "subtype").as_str(), s(&told, "request_id").as_str(), s(&told["response"], "mode").as_str()));
        assert_eq!("opencode/big-pickle", s(&single_where(frames(&done), |f| ty(f) == "settings"), "model"));
        assert_eq!("opencode/big-pickle", record.model);

        let effort = single(sent(&chat.from_viewer(&j(&set("sd-set-2", r#"{"subtype":"apply_flag_settings","settings":{"effortLevel":"max"}}"#)), &mut record, t0())));
        assert_eq!(("effort", "max"), (s(&params(&effort), "configId").as_str(), s(&params(&effort), "value").as_str()));
        chat.from_cli(&j(&response(id(&effort), &oc_config_with("opencode/big-pickle", "max", "build"))), &mut record, t0());
        assert_eq!("max", record.effort);

        let mode = single(sent(&chat.from_viewer(&j(&set("sd-set-3", r#"{"subtype":"set_permission_mode","mode":"plan"}"#)), &mut record, t0())));
        assert_eq!(("mode", "plan"), (s(&params(&mode), "configId").as_str(), s(&params(&mode), "value").as_str()));
        let failed = chat.from_cli(&j(&failure(id(&mode), "agent plan is not available")), &mut record, t0());
        let error = single(passed(&failed))["response"].clone();
        assert_eq!(("error", "sd-set-3", "agent plan is not available"), (s(&error, "subtype").as_str(), s(&error, "request_id").as_str(), s(&error, "error").as_str()));
        assert!(frames(&failed).is_empty());
        assert_eq!("build", record.permission_mode);

        for body in [r#"{"subtype":"set_permission_mode","mode":"bypassPermissions"}"#, r#"{"subtype":"set_max_thinking_tokens"}"#, r#"{"subtype":"set_model","model":""}"#] {
            let refused = chat.from_viewer(&j(&set("sd-set-9", body)), &mut record, t0());
            assert!(sent(&refused).is_empty());
            let no = single(passed(&refused))["response"].clone();
            assert_eq!(("error", "sd-set-9", "OpenCode has no such setting"), (s(&no, "subtype").as_str(), s(&no, "request_id").as_str(), s(&no, "error").as_str()));
        }

        let mut early = AcpChat::new("OpenCode", CWD, "", "", "", "");
        early.start();
        let before = early.from_viewer(&j(&set("sd-set-4", r#"{"subtype":"set_model","model":"opencode/big-pickle"}"#)), &mut HostRecord::default(), t0());
        assert!(sent(&before).is_empty());
        assert_eq!("error", s(&single(passed(&before))["response"], "subtype"));
    }

    #[test]
    fn a_message_is_shown_as_sent_and_starts_a_turn_and_the_agents_echo_of_it_is_not_a_second_line() {
        let (mut chat, mut record, _) = open("Agy");
        let went = chat.from_viewer(&j(&user_says("Reply with exactly: ok")), &mut record, after(1.0));
        let user = single(kept(&went));
        assert_eq!(("user", "Reply with exactly: ok", true), (ty(&user).as_str(), said(&user).as_str(), flag(&user, "isReplay")));
        assert!(s(&user, "uuid").starts_with("u-"));
        let init = single(passed(&went));
        assert_eq!(
            ("system", "init", AGY_ID, "gemini-4-carbon", "default"),
            (ty(&init).as_str(), s(&init, "subtype").as_str(), s(&init, "session_id").as_str(), s(&init, "model").as_str(), s(&init, "permissionMode").as_str())
        );
        let asked = single(sent(&went));
        assert_eq!(("session/prompt", AGY_ID), (method(&asked).as_str(), s(&params(&asked), "sessionId").as_str()));
        assert_eq!(pairs(&[("text", "Reply with exactly: ok")]), items(&params(&asked), "prompt").iter().map(|b| (s(b, "type"), s(b, "text"))).collect::<Vec<_>>());
        assert_eq!(("busy", "UserPromptSubmit", Some(after(1.0))), (record.agent_status.as_str(), record.last_event.as_str(), record.status_at));
        assert_eq!(("title", "Reply with exactly: ok"), (ty(&single(frames(&went))).as_str(), s(&single(frames(&went)), "title").as_str()));

        assert!(chat.from_cli(&j(&update(AGY_ID, &chunk_of("user_message_chunk", "Reply with exactly: ok", ""))), &mut record, t0()).is_empty());
        let named = chat.from_cli(&j(&update(AGY_ID, r#"{"sessionUpdate":"session_info_update","title":"Ok Reply Test"}"#)), &mut record, t0());
        assert_eq!("Ok Reply Test", s(&single(frames(&named)), "title"));
        assert_eq!("Ok Reply Test", record.title);

        let words = chat.from_cli(&j(&update(AGY_ID, &chunk_of("agent_message_chunk", "ok", ""))), &mut record, t0());
        assert!(kept(&words).is_empty());
        let live = passed(&words);
        assert_eq!(strings(&["content_block_start", "content_block_delta"]), event_types(&live));
        assert_eq!(
            ("text", "text_delta", "ok"),
            (s(&live[0]["event"]["content_block"], "type").as_str(), s(&live[1]["event"]["delta"], "type").as_str(), s(&live[1]["event"]["delta"], "text").as_str())
        );

        let end = chat.from_cli(&j(&response(id(&asked), &stopped("end_turn"))), &mut record, after(5.0));
        let ended = kept(&end);
        assert_eq!(strings(&["assistant", "result"]), types(&ended));
        assert_eq!("ok", said(&ended[0]));
        assert_eq!(("success", false, ""), (s(&ended[1], "subtype").as_str(), flag(&ended[1], "is_error"), s(&ended[1], "result").as_str()));
        assert_eq!(("idle", "Stop", Some(after(5.0))), (record.agent_status.as_str(), record.last_event.as_str(), record.status_at));
    }

    #[test]
    fn messages_typed_before_the_session_opens_or_during_a_turn_wait_and_go_in_order() {
        let mut chat = AcpChat::new("OpenCode", CWD, "", "", "", "");
        let mut record = HostRecord::default();
        let hello = single(sent(&chat.start()));
        assert!(chat.from_viewer(&j(&user_says("early")), &mut record, t0()).is_empty());
        let create = single(sent(&chat.from_cli(&j(&response(id(&hello), OC_INIT)), &mut record, t0())));
        let opened = chat.from_cli(&j(&response(id(&create), &oc_new())), &mut record, t0());
        let first = single(sent(&opened));
        assert_eq!(("session/prompt", "early"), (method(&first).as_str(), first_prompt_text(&first).as_str()));
        assert_eq!("early", said(&single(kept(&opened))));

        assert!(chat.from_viewer(&j(&user_says("second")), &mut record, t0()).is_empty());
        assert!(chat.from_viewer(&j(&user_says("third")), &mut record, t0()).is_empty());
        let ended = chat.from_cli(&j(&response(id(&first), &stopped("end_turn"))), &mut record, t0());
        assert_eq!(strings(&["result", "user"]), types(&kept(&ended)));
        let next = single(sent(&ended));
        assert_eq!("second", first_prompt_text(&next));
        assert_eq!("busy", record.agent_status);
        let last = single(sent(&chat.from_cli(&j(&response(id(&next), &stopped("end_turn"))), &mut record, t0())));
        assert_eq!("third", first_prompt_text(&last));
        assert!(sent(&chat.from_cli(&j(&response(id(&last), &stopped("end_turn"))), &mut record, t0())).is_empty());
        assert_eq!("idle", record.agent_status);
    }

    #[test]
    fn a_picture_goes_to_the_agent_with_its_bytes_and_is_shown_without_them() {
        let (mut chat, mut record, _) = open("OpenCode");
        let line = j(r#"{"type":"user","message":{"role":"user","content":[{"type":"text","text":"what is this"},{"type":"image","source":{"type":"base64","media_type":"image/png","data":"QUJD"}}]}}"#);
        let went = chat.from_viewer(&line, &mut record, t0());
        let blocks = params(&single(sent(&went)))["prompt"].clone();
        assert_eq!(2, blocks.as_array().expect("prompt is an array").len());
        assert_eq!(("text", "what is this"), (s(&blocks[0], "type").as_str(), s(&blocks[0], "text").as_str()));
        assert_eq!(("image", "image/png", "QUJD"), (s(&blocks[1], "type").as_str(), s(&blocks[1], "mimeType").as_str(), s(&blocks[1], "data").as_str()));
        let shown = single(kept(&went))["message"]["content"].clone();
        assert_eq!(("text", "what is this"), (s(&shown[0], "type").as_str(), s(&shown[0], "text").as_str()));
        let picture = shown[1]["source"].clone();
        assert_eq!(("image", "image/png", "", 4), (s(&shown[1], "type").as_str(), s(&picture, "media_type").as_str(), s(&picture, "data").as_str(), int(&picture, "omitted")));

        chat.from_cli(&j(&response(id(&single(sent(&went))), &stopped("end_turn"))), &mut record, t0());
        let only_picture = j(r#"{"type":"user","message":{"role":"user","content":[{"type":"image","source":{"type":"base64","media_type":"image/jpeg","data":"/9j/"}}]}}"#);
        let image = single(items(&params(&single(sent(&chat.from_viewer(&only_picture, &mut record, t0())))), "prompt"));
        assert_eq!(("image", "image/jpeg"), (s(&image, "type").as_str(), s(&image, "mimeType").as_str()));
        assert!(chat.from_viewer(&j(&user_says("")), &mut record, t0()).is_empty());
    }

    #[test]
    fn a_pdf_is_saved_to_disk_for_the_agent_and_shown_as_a_document_block() {
        use base64::Engine;
        let temp = tempfile::tempdir().expect("a temporary folder");
        let attach_dir = temp.path().join("sd-acp-pdf");
        let mut chat = AcpChat::new("Agy", CWD, "", "", "", "").with_attachments_dir(attach_dir);
        let mut record = HostRecord::default();
        let hello = single(sent(&chat.start()));
        let create = single(sent(&chat.from_cli(&j(&response(id(&hello), AGY_INIT)), &mut record, t0())));
        chat.from_cli(&j(&response(id(&create), &agy_new())), &mut record, t0());

        let b64 = base64::engine::general_purpose::STANDARD.encode("%PDF-1.4\nhello".as_bytes());
        let line = j(&r#"{"type":"user","message":{"role":"user","content":[{"type":"text","text":"summarize"},{"type":"document","title":"q4/report.pdf","source":{"type":"base64","media_type":"application/pdf","data":"DATA"}}]}}"#.replace("DATA", &b64));
        let went = chat.from_viewer(&line, &mut record, t0());

        let blocks = params(&single(sent(&went)))["prompt"].clone();
        assert_eq!(2, blocks.as_array().expect("prompt is an array").len());
        assert_eq!(("text", "summarize"), (s(&blocks[0], "type").as_str(), s(&blocks[0], "text").as_str()));
        let ref_text = s(&blocks[1], "text");
        let lead = "[Attached PDF: report.pdf -> ";
        assert!(ref_text.starts_with(lead), "{ref_text}");
        let rest = &ref_text[lead.len()..];
        let saved_path = &rest[..rest.len() - rest.chars().last().expect("a path and a closing mark").len_utf8()];
        assert!(std::path::Path::new(saved_path).is_file(), "{saved_path}");
        assert_eq!("%PDF-1.4\nhello", std::fs::read_to_string(saved_path).unwrap());

        let shown = single(kept(&went))["message"]["content"].clone();
        assert_eq!(("text", "summarize"), (s(&shown[0], "type").as_str(), s(&shown[0], "text").as_str()));
        assert_eq!(
            ("document", "report.pdf", "application/pdf", ""),
            (s(&shown[1], "type").as_str(), s(&shown[1], "title").as_str(), s(&shown[1]["source"], "media_type").as_str(), s(&shown[1]["source"], "data").as_str())
        );
    }

    #[test]
    fn chunks_of_one_message_land_as_one_line_when_another_kind_or_message_follows_and_at_the_end_of_the_turn() {
        let (mut chat, mut record, _) = open("OpenCode");
        let turn = prompt(&mut chat, &mut record, "Count from 1 to 400, one number per line, nothing else.");
        const THOUGHT: &str = "msg_1d51989af001lMH5gFDtAlRZZH:reasoning:0";
        const REPLY: &str = "msg_1d51989af001lMH5gFDtAlRZZH";
        const NEXT: &str = "msg_1d5199eeb001FD0QopL6Xm58tU";

        let first = chat.from_cli(&j(&update(OC_ID, &chunk_of("agent_thought_chunk", "The user wants 1 to 400, one number per line. Just output it", THOUGHT))), &mut record, t0());
        assert!(kept(&first).is_empty());
        let live = passed(&first);
        assert_eq!(strings(&["content_block_start", "content_block_delta"]), event_types(&live));
        assert_eq!("thinking", s(&live[0]["event"]["content_block"], "type"));
        assert_eq!(
            ("thinking_delta", "The user wants 1 to 400, one number per line. Just output it"),
            (s(&live[1]["event"]["delta"], "type").as_str(), s(&live[1]["event"]["delta"], "thinking").as_str())
        );
        let more = chat.from_cli(&j(&update(OC_ID, &chunk_of("agent_thought_chunk", ". That's a lot of tokens but fine.\n\n", THOUGHT))), &mut record, t0());
        assert_eq!(strings(&["content_block_delta"]), event_types(&passed(&more)));
        assert!(kept(&more).is_empty());

        let told = chat.from_cli(&j(&update(OC_ID, &chunk_of("agent_message_chunk", "1\n2\n3\n", REPLY))), &mut record, t0());
        let thinking = single(kept(&told));
        assert_eq!(("assistant", format!("{THOUGHT}:t").as_str(), "thinking"), (ty(&thinking).as_str(), s(&thinking, "uuid").as_str(), s(&block(&thinking), "type").as_str()));
        assert_eq!("The user wants 1 to 400, one number per line. Just output it. That's a lot of tokens but fine.", s(&block(&thinking), "thinking"));
        assert_eq!("text", s(&passed(&told)[0]["event"]["content_block"], "type"));
        assert!(kept(&chat.from_cli(&j(&update(OC_ID, &chunk_of("agent_message_chunk", "4", REPLY))), &mut record, t0())).is_empty());

        let another = single(kept(&chat.from_cli(&j(&update(OC_ID, &chunk_of("agent_message_chunk", "note.txt", NEXT))), &mut record, t0())));
        assert_eq!((REPLY, "1\n2\n3\n4"), (s(&another, "uuid").as_str(), said(&another).as_str()));
        let end = kept(&chat.from_cli(&j(&response(id(&turn), &stopped("end_turn"))), &mut record, t0()));
        assert_eq!(strings(&["assistant", "result"]), types(&end));
        assert_eq!((NEXT, "note.txt"), (s(&end[0], "uuid").as_str(), said(&end[0]).as_str()));

        let (mut agy, mut agy_record, _) = open("Agy");
        let agy_turn = prompt(&mut agy, &mut agy_record, "Count");
        assert!(kept(&agy.from_cli(&j(&update(AGY_ID, &chunk_of("agent_message_chunk", "1\n2\n", ""))), &mut agy_record, t0())).is_empty());
        assert!(kept(&agy.from_cli(&j(&update(AGY_ID, &chunk_of("agent_message_chunk", "3", ""))), &mut agy_record, t0())).is_empty());
        let whole = kept(&agy.from_cli(&j(&response(id(&agy_turn), &stopped("end_turn"))), &mut agy_record, t0()));
        assert_eq!(strings(&["assistant", "result"]), types(&whole));
        assert_eq!("1\n2\n3", said(&whole[0]));
    }

    #[test]
    fn opencode_child_session_updates_do_not_leak_or_fragment_parent_thinking() {
        let (mut chat, mut record, _) = open("OpenCode");
        let turn = prompt(&mut chat, &mut record, "Inspect the binary.");
        const PARENT_THOUGHT: &str = "msg_parent:reasoning:0";
        const PARENT_REPLY: &str = "msg_parent";
        let child_meta = json!({
            "opencode/child-session": {
                "id": "ses_child_1",
                "parentID": OC_ID,
                "depth": 1,
                "title": "Explore code"
            }
        });
        let child_thought = json!({
            "sessionUpdate": "agent_thought_chunk",
            "messageId": "msg_child:reasoning:0",
            "content": { "type": "text", "text": "child reasoning chunk" },
            "_meta": child_meta,
        });
        let child_tool = json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "ses_child_1:call_1",
            "title": "Explore code: read",
            "kind": "read",
            "status": "in_progress",
            "rawInput": { "path": "a.rs" },
            "_meta": child_meta,
        });
        let child_text = json!({
            "sessionUpdate": "agent_message_chunk",
            "messageId": "msg_child",
            "content": { "type": "text", "text": "child prose" },
            "_meta": child_meta,
        });

        assert!(kept(&chat.from_cli(&j(&update(OC_ID, &chunk_of("agent_thought_chunk", "First half of thought. ", PARENT_THOUGHT))), &mut record, t0())).is_empty());
        let ignored_thought = chat.from_cli(&j(&update(OC_ID, &child_thought.to_string())), &mut record, t0());
        assert!(kept(&ignored_thought).is_empty() && passed(&ignored_thought).is_empty());
        let ignored_tool = chat.from_cli(&j(&update(OC_ID, &child_tool.to_string())), &mut record, t0());
        assert!(kept(&ignored_tool).is_empty() && passed(&ignored_tool).is_empty());
        let ignored_text = chat.from_cli(&j(&update(OC_ID, &child_text.to_string())), &mut record, t0());
        assert!(kept(&ignored_text).is_empty() && passed(&ignored_text).is_empty());
        assert!(kept(&chat.from_cli(&j(&update(OC_ID, &chunk_of("agent_thought_chunk", "Second half of thought.", PARENT_THOUGHT))), &mut record, t0())).is_empty());

        let reply = chat.from_cli(&j(&update(OC_ID, &chunk_of("agent_message_chunk", "Done.", PARENT_REPLY))), &mut record, t0());
        let thinking = single(kept(&reply));
        assert_eq!(s(&block(&thinking), "type"), "thinking");
        assert_eq!(s(&block(&thinking), "thinking"), "First half of thought. Second half of thought.");

        let end = kept(&chat.from_cli(&j(&response(id(&turn), &stopped("end_turn"))), &mut record, t0()));
        assert_eq!(strings(&["assistant", "result"]), types(&end));
        assert_eq!(said(&end[0]), "Done.");
    }

    #[test]
    fn open_codes_calls_show_once_they_run_and_each_result_lands_once() {
        let (mut chat, mut record, _) = open("OpenCode");
        prompt(&mut chat, &mut record, "Do these in order, one tool call each.");
        chat.from_cli(&j(&update(OC_ID, &chunk_of("agent_message_chunk", "I'll do these three steps in order.", "msg_1d5188c24001bKuq4rxATpy9ex"))), &mut record, t0());

        let announced = kept(&chat.from_cli(&j(&update(OC_ID, OC_SHELL_PENDING)), &mut record, t0()));
        assert_eq!(strings(&["assistant"]), types(&announced));
        assert_eq!("text", s(&block(&announced[0]), "type"));
        let running = single(kept(&chat.from_cli(&j(&update(OC_ID, OC_SHELL_RUNNING)), &mut record, t0())));
        assert_eq!(
            ("tool_use", "call_b9ca73159a9d4bf9862d79cc", "Shell", "echo acp-lab-one"),
            (s(&block(&running), "type").as_str(), s(&block(&running), "id").as_str(), s(&block(&running), "name").as_str(), s(&block(&running)["input"], "command").as_str())
        );
        let input = block(&running)["input"].as_object().expect("input is an object").clone();
        assert_eq!("command", single(input.keys().cloned().collect::<Vec<_>>()));
        assert_eq!("Shell", record.last_tool);
        assert!(chat.from_cli(&j(&update(OC_ID, OC_SHELL_RUNNING)), &mut record, t0()).is_empty());
        let result = single(kept(&chat.from_cli(&j(&update(OC_ID, OC_SHELL_DONE)), &mut record, t0())));
        assert_eq!(("user", "call_b9ca73159a9d4bf9862d79cc:r"), (ty(&result).as_str(), s(&result, "uuid").as_str()));
        assert_eq!(
            ("tool_result", "call_b9ca73159a9d4bf9862d79cc", "acp-lab-one\n", false),
            (s(&block(&result), "type").as_str(), s(&block(&result), "tool_use_id").as_str(), s(&block(&result), "content").as_str(), flag(&block(&result), "is_error"))
        );
        assert!(chat.from_cli(&j(&update(OC_ID, OC_SHELL_DONE)), &mut record, t0()).is_empty());

        assert!(chat.from_cli(&j(&update(OC_ID, OC_WRITE_PENDING)), &mut record, t0()).is_empty());
        let write = block(&single(kept(&chat.from_cli(&j(&update(OC_ID, OC_WRITE_RUNNING)), &mut record, t0()))));
        assert_eq!(("Edit", r"C:\Temp\acplab\ws\note.txt", "alpha\n"), (s(&write, "name").as_str(), s(&write["input"], "file_path").as_str(), s(&write["input"], "content").as_str()));
        assert_eq!("Created file successfully: note.txt", s(&block(&single(kept(&chat.from_cli(&j(&update(OC_ID, OC_WRITE_DONE)), &mut record, t0())))), "content"));

        assert!(chat.from_cli(&j(&update(OC_ID, OC_EDIT_PENDING)), &mut record, t0()).is_empty());
        let edit = block(&single(kept(&chat.from_cli(&j(&update(OC_ID, OC_EDIT_RUNNING)), &mut record, t0()))))["input"].clone();
        assert_eq!((r"C:\Temp\acplab\ws\note.txt", "alpha", "beta"), (s(&edit, "file_path").as_str(), s(&edit, "old_string").as_str(), s(&edit, "new_string").as_str()));
        let edited = block(&single(kept(&chat.from_cli(&j(&update(OC_ID, OC_EDIT_DONE)), &mut record, t0()))));
        assert_eq!(("Edited note.txt (1 replacement)", false), (s(&edited, "content").as_str(), flag(&edited, "is_error")));
    }

    #[test]
    fn a_call_that_failed_or_exited_non_zero_is_an_error() {
        let (mut chat, mut record, _) = open("OpenCode");
        prompt(&mut chat, &mut record, "Run the shell command: echo ask-two. Then reply with exactly: ran");
        chat.from_cli(
            &j(&update(OC_ID, r#"{"sessionUpdate":"tool_call_update","toolCallId":"call_a6d68bfc353142359b6fbb5f","status":"in_progress","kind":"execute","title":"echo ask-two","locations":[{"path":"C:/Temp/acplab/ws-ask"}],"rawInput":{"command":"echo ask-two","cwd":"C:/Temp/acplab/ws-ask"}}"#)),
            &mut record,
            t0(),
        );
        let declined = block(&single(kept(&chat.from_cli(&j(&update(OC_ID, OC_DECLINED)), &mut record, t0()))));
        assert_eq!(("The user declined this tool call", true), (s(&declined, "content").as_str(), flag(&declined, "is_error")));

        chat.from_cli(&j(&update(OC_ID, OC_SHELL_RUNNING)), &mut record, t0());
        let exited = block(&single(kept(&chat.from_cli(&j(&update(OC_ID, &OC_SHELL_DONE.replace(r#""exit":0"#, r#""exit":1"#))), &mut record, t0()))));
        assert!(flag(&exited, "is_error"));

        let (mut agy, mut agy_record, _) = open("Agy");
        prompt(&mut agy, &mut agy_record, "Run it");
        agy.from_cli(&j(&update(AGY_ID, AGY_RUN)), &mut agy_record, t0());
        let agy_exit = block(&single(kept(&agy.from_cli(&j(&update(AGY_ID, &AGY_RUN_DONE.replace(r#""exit_code":0"#, r#""exit_code":2"#))), &mut agy_record, t0()))));
        assert!(flag(&agy_exit, "is_error"));
    }

    fn a_command_with_nothing_said_about_it_is_shown_by_the_command_alone(summary: &str) {
        let (mut chat, mut record, _) = open("Agy");
        prompt(&mut chat, &mut record, "Run it.");
        let run = block(&single(kept(&chat.from_cli(&j(&update(AGY_ID, &AGY_RUN.replace(r#""toolSummary":"Echo acp-lab-one""#, summary))), &mut record, t0()))));
        assert_eq!("echo acp-lab-one", s(&run["input"], "command"));
        assert!(run["input"].get("summary").is_none());
    }

    #[test]
    fn a_command_with_nothing_said_about_it_is_shown_by_the_command_alone_empty_summary() {
        a_command_with_nothing_said_about_it_is_shown_by_the_command_alone(r#""toolSummary":"""#);
    }

    #[test]
    fn a_command_with_nothing_said_about_it_is_shown_by_the_command_alone_blank_summary() {
        a_command_with_nothing_said_about_it_is_shown_by_the_command_alone(r#""toolSummary":"   ""#);
    }

    #[test]
    fn a_command_with_nothing_said_about_it_is_shown_by_the_command_alone_no_summary() {
        a_command_with_nothing_said_about_it_is_shown_by_the_command_alone(r#""other":1"#);
    }

    #[test]
    fn antigravitys_calls_are_read_by_meaning_from_its_own_input_names() {
        let (mut chat, mut record, _) = open("Agy");
        prompt(&mut chat, &mut record, "Do these in order, one tool call each.");
        let run = block(&single(kept(&chat.from_cli(&j(&update(AGY_ID, AGY_RUN)), &mut record, t0()))));
        assert_eq!(("Shell", "echo acp-lab-one"), (s(&run, "name").as_str(), s(&run["input"], "command").as_str()));
        assert_eq!("Echo acp-lab-one", s(&run["input"], "summary"));
        assert_eq!("tool_result", s(&block(&single(kept(&chat.from_cli(&j(&update(AGY_ID, AGY_RUN_DONE)), &mut record, t0())))), "type"));
        let write = block(&single(kept(&chat.from_cli(&j(&update(AGY_ID, AGY_WRITE)), &mut record, t0()))));
        assert_eq!(("Edit", r"C:\Temp\acplab\ws\note.txt", "alpha\n"), (s(&write, "name").as_str(), s(&write["input"], "file_path").as_str(), s(&write["input"], "content").as_str()));
        let edit = block(&single(kept(&chat.from_cli(&j(&update(AGY_ID, AGY_EDIT)), &mut record, t0()))))["input"].clone();
        assert_eq!((r"C:\Temp\acplab\ws\note.txt", "alpha", "beta"), (s(&edit, "file_path").as_str(), s(&edit, "old_string").as_str(), s(&edit, "new_string").as_str()));
    }

    #[test]
    fn antigravitys_command_output_is_shown_without_the_header_it_wraps_it_in() {
        let (mut chat, mut record, _) = open("Agy");
        prompt(&mut chat, &mut record, "Run the shell command: echo acp-lab-one");
        chat.from_cli(&j(&update(AGY_ID, AGY_RUN)), &mut record, t0());
        let result = block(&single(kept(&chat.from_cli(&j(&update(AGY_ID, AGY_RUN_DONE)), &mut record, t0()))));
        assert_eq!(("acp-lab-one\r\n", false), (s(&result, "content").as_str(), flag(&result, "is_error")));
    }

    #[test]
    fn an_edit_known_only_by_its_diff_is_read_from_the_diff_and_a_new_file_has_no_old_text() {
        let (mut chat, mut record, _) = open("OpenCode");
        prompt(&mut chat, &mut record, "Create ask.txt containing alpha");
        let recorded = kept(&chat.from_cli(&j(&OC_ASK_WRITE.replace("@SID@", OC_ID)), &mut record, t0()));
        let shown = block(recorded.iter().find(|l| ty(l) == "assistant").expect("an assistant line"));
        assert_eq!(("Edit", r"C:\Temp\acplab\ws-ask\ask.txt", "alpha\n"), (s(&shown, "name").as_str(), s(&shown["input"], "file_path").as_str(), s(&shown["input"], "content").as_str()));

        let (mut diff_only, mut diff_record, _) = open("OpenCode");
        prompt(&mut diff_only, &mut diff_record, "Create ask.txt containing alpha");
        let without_input = OC_ASK_WRITE.replace("@SID@", OC_ID).replace(r#""rawInput":{"path":"C:\\Temp\\acplab\\ws-ask\\ask.txt","content":"alpha\n"},"#, "");
        assert!(!without_input.contains("rawInput"));
        let asked = kept(&diff_only.from_cli(&j(&without_input), &mut diff_record, t0()));
        let input = block(asked.iter().find(|l| ty(l) == "assistant").expect("an assistant line"))["input"].clone();
        assert_eq!((r"C:\Temp\acplab\ws-ask\ask.txt", "", "alpha\n"), (s(&input, "file_path").as_str(), s(&input, "old_string").as_str(), s(&input, "new_string").as_str()));
        assert_eq!("Edit", s(&single_where(asked, |l| ty(l) == "control_request")["request"], "tool_name"));
    }

    fn a_call_is_named_by_its_kind_else_by_the_agents_name_for_it(kind: &str, name: &str, title: &str, shown: &str) {
        let (mut chat, mut record, _) = open("OpenCode");
        prompt(&mut chat, &mut record, "go");
        let call = json!({ "sessionUpdate": "tool_call", "toolCallId": "call_kind", "name": name, "title": title, "kind": kind, "status": "in_progress", "rawInput": {} }).to_string();
        assert_eq!(shown, s(&block(&single(kept(&chat.from_cli(&j(&update(OC_ID, &call)), &mut record, t0())))), "name"));
    }

    #[test]
    fn a_call_is_named_by_its_kind_else_by_the_agents_name_for_it_read() {
        a_call_is_named_by_its_kind_else_by_the_agents_name_for_it("read", "read", "read", "Read");
    }

    #[test]
    fn a_call_is_named_by_its_kind_else_by_the_agents_name_for_it_search() {
        a_call_is_named_by_its_kind_else_by_the_agents_name_for_it("search", "grep", "grep", "Search");
    }

    #[test]
    fn a_call_is_named_by_its_kind_else_by_the_agents_name_for_it_fetch() {
        a_call_is_named_by_its_kind_else_by_the_agents_name_for_it("fetch", "webfetch", "webfetch", "Fetch");
    }

    #[test]
    fn a_call_is_named_by_its_kind_else_by_the_agents_name_for_it_think() {
        a_call_is_named_by_its_kind_else_by_the_agents_name_for_it("think", "", "", "Think");
    }

    #[test]
    fn a_call_is_named_by_its_kind_else_by_the_agents_name_for_it_delete() {
        a_call_is_named_by_its_kind_else_by_the_agents_name_for_it("delete", "", "", "Delete");
    }

    #[test]
    fn a_call_is_named_by_its_kind_else_by_the_agents_name_for_it_move() {
        a_call_is_named_by_its_kind_else_by_the_agents_name_for_it("move", "", "", "Move");
    }

    #[test]
    fn a_call_is_named_by_its_kind_else_by_the_agents_name_for_it_other_glob() {
        a_call_is_named_by_its_kind_else_by_the_agents_name_for_it("other", "glob", "glob", "Glob");
    }

    #[test]
    fn a_call_is_named_by_its_kind_else_by_the_agents_name_for_it_other_titled() {
        a_call_is_named_by_its_kind_else_by_the_agents_name_for_it("other", "", "Find the notes", "Find the notes");
    }

    #[test]
    fn a_call_is_named_by_its_kind_else_by_the_agents_name_for_it_nothing() {
        a_call_is_named_by_its_kind_else_by_the_agents_name_for_it("", "", "", "Tool");
    }

    #[test]
    fn antigravitys_permission_request_reaches_the_viewers_and_their_answer_names_its_own_option() {
        let (mut chat, mut record, _) = open("Agy");
        prompt(&mut chat, &mut record, "Run the shell command: echo acp-lab-one");
        chat.from_cli(&j(&update(AGY_ID, AGY_RUN)), &mut record, t0());
        chat.from_cli(
            &j(&update(AGY_ID, &AGY_RUN.replace(r#""status":"in_progress""#, r#""status":"pending""#).replace(r#""sessionUpdate":"tool_call""#, r#""sessionUpdate":"tool_call_update""#))),
            &mut record,
            t0(),
        );

        let asked = chat.from_cli(&j(&agy_asking("1")), &mut record, after(2.0));
        assert!(sent(&asked).is_empty());
        let request = single(kept(&asked));
        let r = request["request"].clone();
        assert_eq!(
            ("control_request", "acp-1", "can_use_tool", "Shell", "call_1797129992166531750", "echo acp-lab-one"),
            (ty(&request).as_str(), s(&request, "request_id").as_str(), s(&r, "subtype").as_str(), s(&r, "tool_name").as_str(), s(&r, "tool_use_id").as_str(), s(&r["input"], "command").as_str())
        );
        assert_eq!(0, count(&r, "permission_suggestions"));
        assert_eq!(
            ("waiting", "PermissionRequest", "Shell", Some(after(2.0))),
            (record.agent_status.as_str(), record.last_event.as_str(), record.last_tool.as_str(), record.status_at)
        );

        let allowed = chat.from_viewer(&j(&reply_to("acp-1", r#"{"behavior":"allow","updatedInput":{}}"#)), &mut record, t0());
        assert_eq!(r#"{"jsonrpc":"2.0","id":"1","result":{"outcome":{"outcome":"selected","optionId":"allow"}}}"#, single(raw_sent(&allowed)));
        assert_eq!(("control_response", "acp-1"), (ty(&single(kept(&allowed))).as_str(), s(&single(kept(&allowed))["response"], "request_id").as_str()));
        assert_eq!("busy", record.agent_status);
        assert!(chat.from_viewer(&j(&reply_to("acp-1", r#"{"behavior":"allow"}"#)), &mut record, t0()).is_empty());
        assert!(chat.from_viewer(&j(&reply_to("acp-99", r#"{"behavior":"allow"}"#)), &mut record, t0()).is_empty());

        chat.from_cli(&j(&agy_asking("2")), &mut record, t0());
        assert_eq!(
            r#"{"jsonrpc":"2.0","id":"2","result":{"outcome":{"outcome":"selected","optionId":"deny"}}}"#,
            single(raw_sent(&chat.from_viewer(&j(&reply_to("acp-2", r#"{"behavior":"deny","message":"no"}"#)), &mut record, t0())))
        );
        chat.from_cli(&j(&agy_asking("3")), &mut record, t0());
        assert_eq!(
            r#"{"jsonrpc":"2.0","id":"3","result":{"outcome":{"outcome":"selected","optionId":"allow"}}}"#,
            single(raw_sent(&chat.from_viewer(&j(&reply_to("acp-3", r#"{"behavior":"allow","updatedPermissions":[{"type":"addRules"}]}"#)), &mut record, t0())))
        );
    }

    #[test]
    fn an_always_from_an_agent_not_known_to_keep_it_is_offered_for_the_session() {
        let (mut chat, mut record, _) = open("Agy");
        prompt(&mut chat, &mut record, "Do these in order, one tool call each.");
        let asked = single_where(kept(&chat.from_cli(&j(&oc_asking(0, "call_23c1050025b94e628e200a89", "echo ask-lab-one", AGY_ID)), &mut record, t0())), |l| ty(l) == "control_request");
        assert_eq!("session", s(&single(items(&asked["request"], "permission_suggestions")), "destination"));
    }

    #[test]
    fn open_codes_permission_request_offers_always_for_the_folder_and_each_answer_picks_the_option_of_its_kind() {
        let (mut chat, mut record, _) = open("OpenCode");
        prompt(&mut chat, &mut record, "Do these in order, one tool call each.");
        const CALL: &str = "call_23c1050025b94e628e200a89";
        chat.from_cli(&j(&update(OC_ID, &oc_run(CALL, "echo ask-lab-one"))), &mut record, t0());
        let asked = single(kept(&chat.from_cli(&j(&oc_asking(0, CALL, "echo ask-lab-one", OC_ID)), &mut record, t0())));
        assert_eq!("acp-0", s(&asked, "request_id"));
        let remember = single(items(&asked["request"], "permission_suggestions"));
        assert_eq!(
            ("addRules", "allow", "localSettings", ""),
            (s(&remember, "type").as_str(), s(&remember, "behavior").as_str(), s(&remember, "destination").as_str(), s(&single(items(&remember, "rules")), "toolName").as_str())
        );
        assert_eq!(
            r#"{"jsonrpc":"2.0","id":0,"result":{"outcome":{"outcome":"selected","optionId":"once"}}}"#,
            single(raw_sent(&chat.from_viewer(&j(&reply_to("acp-0", r#"{"behavior":"allow","updatedInput":{}}"#)), &mut record, t0())))
        );

        chat.from_cli(&j(&oc_asking(1, "call_00_EdU22LcwIgSzhONPHAUF6900", "echo ask-four", OC_ID)), &mut record, t0());
        assert_eq!(
            r#"{"jsonrpc":"2.0","id":1,"result":{"outcome":{"outcome":"selected","optionId":"always"}}}"#,
            single(raw_sent(&chat.from_viewer(
                &j(&reply_to("acp-1", r#"{"behavior":"allow","updatedPermissions":[{"type":"addRules","rules":[{"toolName":""}],"behavior":"allow","destination":"localSettings"}]}"#)),
                &mut record,
                t0()
            )))
        );

        chat.from_cli(&j(&oc_asking(2, "call_a6d68bfc353142359b6fbb5f", "echo ask-two", OC_ID)), &mut record, t0());
        assert_eq!(
            r#"{"jsonrpc":"2.0","id":2,"result":{"outcome":{"outcome":"selected","optionId":"reject"}}}"#,
            single(raw_sent(&chat.from_viewer(&j(&reply_to("acp-2", r#"{"behavior":"deny","message":"no"}"#)), &mut record, t0())))
        );
    }

    #[test]
    fn a_permission_request_without_a_call_is_called_off_and_anything_else_asked_is_not_handled() {
        let (mut chat, mut record, _) = open("OpenCode");
        prompt(&mut chat, &mut record, "go");
        let bare = chat.from_cli(
            &j(&r#"{"jsonrpc":"2.0","id":5,"method":"session/request_permission","params":{"sessionId":"@SID@","options":[{"optionId":"once","kind":"allow_once","name":"Allow once"}]}}"#.replace("@SID@", OC_ID)),
            &mut record,
            t0(),
        );
        assert_eq!(r#"{"jsonrpc":"2.0","id":5,"result":{"outcome":{"outcome":"cancelled"}}}"#, single(raw_sent(&bare)));
        assert!(kept(&bare).is_empty());
        assert_eq!("busy", record.agent_status);

        let other = chat.from_cli(
            &j(&r#"{"jsonrpc":"2.0","id":"rd-1","method":"fs/read_text_file","params":{"sessionId":"@SID@","path":"C:\\Temp\\acplab\\ws\\note.txt"}}"#.replace("@SID@", OC_ID)),
            &mut record,
            t0(),
        );
        let no = single(sent(&other));
        assert_eq!(("rd-1", -32601), (s(&no, "id").as_str(), int(&no["error"], "code")));
        assert!(s(&no["error"], "message").contains("fs/read_text_file"));
        assert!(kept(&other).is_empty());
    }

    #[test]
    fn a_permission_request_for_another_session_is_called_off() {
        let (mut chat, mut record, _) = open("OpenCode");
        prompt(&mut chat, &mut record, "go");
        let elsewhere = chat.from_cli(&j(&oc_asking(6, "call_23c1050025b94e628e200a89", "echo ask-lab-one", OC_OTHER)), &mut record, t0());
        assert_eq!(r#"{"jsonrpc":"2.0","id":6,"result":{"outcome":{"outcome":"cancelled"}}}"#, single(raw_sent(&elsewhere)));
        assert!(kept(&elsewhere).is_empty());
        assert_eq!("busy", record.agent_status);
    }

    #[test]
    fn a_call_that_runs_while_its_question_is_open_closes_the_question() {
        let (mut chat, mut record, _) = open("OpenCode");
        prompt(&mut chat, &mut record, "Run the shell command: echo ask-four. Then, as a separate tool call, run the shell command: echo ask-five.");
        const CALL: &str = "call_00_xkxvj92386fr6thcbdq1lpak";
        chat.from_cli(&j(&update(OC_ID, &oc_run(CALL, "echo ask-five"))), &mut record, t0());
        chat.from_cli(&j(&oc_asking(1, CALL, "echo ask-five", OC_ID)), &mut record, t0());
        assert_eq!("waiting", record.agent_status);

        let ran = chat.from_cli(&j(&update(OC_ID, &oc_ran(CALL, "ask-five"))), &mut record, t0());
        assert_eq!(r#"{"jsonrpc":"2.0","id":1,"result":{"outcome":{"outcome":"selected","optionId":"once"}}}"#, single(raw_sent(&ran)));
        let closed = kept(&ran);
        assert_eq!(strings(&["control_cancel_request", "user"]), types(&closed));
        assert_eq!("acp-1", s(&closed[0], "request_id"));
        assert_eq!("ask-five\n", s(&block(&closed[1]), "content"));
        assert_eq!("busy", record.agent_status);
        assert!(chat.from_viewer(&j(&reply_to("acp-1", r#"{"behavior":"allow"}"#)), &mut record, t0()).is_empty());

        const DECLINED: &str = "call_a6d68bfc353142359b6fbb5f";
        chat.from_cli(&j(&oc_asking(2, DECLINED, "echo ask-two", OC_ID)), &mut record, t0());
        let failed = chat.from_cli(&j(&update(OC_ID, OC_DECLINED)), &mut record, t0());
        assert_eq!(r#"{"jsonrpc":"2.0","id":2,"result":{"outcome":{"outcome":"cancelled"}}}"#, single(raw_sent(&failed)));
        assert_eq!(strings(&["control_cancel_request", "user"]), types(&kept(&failed)));
    }

    #[test]
    fn antigravitys_elicitation_becomes_an_ask_user_question_card_and_sends_structured_answers_back() {
        let (mut chat, mut record, _) = open("Agy");
        prompt(&mut chat, &mut record, "Ask me two questions.");
        let call_line = single(kept(&chat.from_cli(&j(&update(AGY_ID, AGY_ASK_CALL)), &mut record, t0())));
        assert_eq!("AskUserQuestion", s(&block(&call_line), "name"));
        assert_eq!("Pick primary color?", s(&block(&call_line)["input"]["questions"][0], "question"));

        let asked = chat.from_cli(&j(&agy_eliciting("1", AGY_ID)), &mut record, after(2.0));
        assert!(sent(&asked).is_empty());
        let req_line = single(kept(&asked));
        let req = req_line["request"].clone();
        assert_eq!(
            ("control_request", "acp-e-1", "can_use_tool", "AskUserQuestion", "call_8059714011965101313"),
            (ty(&req_line).as_str(), s(&req_line, "request_id").as_str(), s(&req, "subtype").as_str(), s(&req, "tool_name").as_str(), s(&req, "tool_use_id").as_str())
        );
        let qs = items(&req["input"], "questions");
        assert_eq!(2, qs.len());
        assert_eq!(
            ("q1", "q1_other", "Pick primary color?", false, true),
            (s(&qs[0], "key").as_str(), s(&qs[0], "otherKey").as_str(), s(&qs[0], "question").as_str(), flag(&qs[0], "multiSelect"), flag(&qs[0], "allowOther"))
        );
        assert_eq!(
            ("q2", "q2_other", "Pick toppings?", true, true),
            (s(&qs[1], "key").as_str(), s(&qs[1], "otherKey").as_str(), s(&qs[1], "question").as_str(), flag(&qs[1], "multiSelect"), flag(&qs[1], "allowOther"))
        );
        assert_eq!(
            ("waiting", "PermissionRequest", "AskUserQuestion", Some(after(2.0))),
            (record.agent_status.as_str(), record.last_event.as_str(), record.last_tool.as_str(), record.status_at)
        );

        let reply = chat.from_viewer(
            &j(&reply_to(
                "acp-e-1",
                r#"{"behavior":"allow","updatedInput":{"answers":{"Pick primary color?":"(Recommended) Red, bright","Pick toppings?":"Cheese, cheddar, Pepperoni, Extra garlic, crispy"},"elicit":{"q1":"1","q2":["1","2"],"q2_other":"Extra garlic, crispy"}}}"#,
            )),
            &mut record,
            after(4.0),
        );
        assert_eq!(r#"{"jsonrpc":"2.0","id":"1","result":{"action":"accept","content":{"q1":"1","q2":["1","2"],"q2_other":"Extra garlic, crispy"}}}"#, single(raw_sent(&reply)));
        assert_eq!(("control_response", "acp-e-1"), (ty(&single(kept(&reply))).as_str(), s(&single(kept(&reply))["response"], "request_id").as_str()));
        assert_eq!("busy", record.agent_status);

        chat.from_cli(&j(&agy_eliciting("2", AGY_ID)), &mut record, after(5.0));
        let legacy = chat.from_viewer(
            &j(&reply_to("acp-e-2", r#"{"behavior":"allow","updatedInput":{"answers":{"Pick primary color?":"(Recommended) Red, bright","Pick toppings?":"Cheese, cheddar, Pepperoni, Extra garlic, crispy"}}}"#)),
            &mut record,
            after(6.0),
        );
        assert_eq!(r#"{"jsonrpc":"2.0","id":"2","result":{"action":"accept","content":{"q1":"1","q2":["1","2"],"q2_other":"Extra garlic, crispy"}}}"#, single(raw_sent(&legacy)));

        chat.from_cli(&j(&agy_eliciting("3", AGY_ID)), &mut record, after(7.0));
        let skipped = chat.from_viewer(&j(&reply_to("acp-e-3", r#"{"behavior":"deny","message":"The user declined this."}"#)), &mut record, after(8.0));
        assert_eq!(r#"{"jsonrpc":"2.0","id":"3","result":{"action":"decline"}}"#, single(raw_sent(&skipped)));
        assert_eq!("busy", record.agent_status);

        chat.from_cli(&j(&agy_eliciting("4", AGY_ID)), &mut record, after(9.0));
        let halted = chat.from_viewer(&j(r#"{"type":"control_request","request_id":"interrupt-1","request":{"subtype":"interrupt"}}"#), &mut record, after(10.0));
        assert_eq!(r#"{"jsonrpc":"2.0","id":"4","result":{"action":"cancel"}}"#, raw_sent(&halted)[0]);
        assert_eq!("control_cancel_request", ty(&single(kept(&halted))));
        assert_eq!("acp-e-4", s(&single(kept(&halted)), "request_id"));
    }

    #[test]
    fn elicitation_orders_numbered_questions_numerically_handles_open_ended_and_rejects_url_or_foreign_sessions() {
        let (mut chat, mut record, _) = open("Agy");
        prompt(&mut chat, &mut record, "go");

        let foreign = chat.from_cli(&j(&agy_eliciting("9", "other-session")), &mut record, t0());
        assert_eq!(r#"{"jsonrpc":"2.0","id":"9","result":{"action":"cancel"}}"#, single(raw_sent(&foreign)));
        assert!(kept(&foreign).is_empty());
        assert_eq!("busy", record.agent_status);

        let url_elicit = chat.from_cli(
            &j(&r#"{"jsonrpc":"2.0","id":"u1","method":"elicitation/create","params":{"sessionId":"@SID@","mode":"url","message":"Open","url":"https://example.com"}}"#.replace("@SID@", AGY_ID)),
            &mut record,
            t0(),
        );
        assert_eq!(-32601, int(&single(sent(&url_elicit))["error"], "code"));

        let many = r#"{"jsonrpc":"2.0","id":"10","method":"elicitation/create","params":{"sessionId":"@SID@","mode":"form","message":"Questions","requestedSchema":{"type":"object","properties":{"q10":{"type":"string","title":"Tenth?","oneOf":[{"const":"a","title":"Alpha"}]},"q1_other":{"type":"string","title":"Other","description":"Optional free-form answer to: Explain your goal"},"q2":{"type":"string","title":"Second?","oneOf":[{"const":"b","title":"Beta"}]}}}}}"#.replace("@SID@", AGY_ID);
        let asked = chat.from_cli(&j(&many), &mut record, t0());
        let qs = items(&single(kept(&asked))["request"]["input"], "questions");
        assert_eq!(strings(&["Explain your goal", "Second?", "Tenth?"]), qs.iter().map(|q| s(q, "question")).collect::<Vec<_>>());
        assert_eq!(0, count(&qs[0], "options"));
        assert!(flag(&qs[0], "allowOther"));
        assert!(!flag(&qs[1], "allowOther"));

        let reply = chat.from_viewer(
            &j(&reply_to("acp-e-10", r#"{"behavior":"allow","updatedInput":{"answers":{"Explain your goal":"Ship fast","Second?":"Beta","Tenth?":"Alpha"},"elicit":{"q1_other":"Ship fast","q2":"b","q10":"a"}}}"#)),
            &mut record,
            t0(),
        );
        assert_eq!(r#"{"jsonrpc":"2.0","id":"10","result":{"action":"accept","content":{"q1_other":"Ship fast","q2":"b","q10":"a"}}}"#, single(raw_sent(&reply)));
    }

    #[test]
    fn elicitation_arriving_during_session_load_is_deferred_until_after_reset_and_replayed_ask_question_keeps_its_shape() {
        let mut chat = AcpChat::new("Agy", CWD, AGY_ID, "", "", "");
        let mut record = HostRecord::default();
        let hello = single(sent(&chat.start()));
        let load = single(sent(&chat.from_cli(&j(&response(id(&hello), AGY_INIT)), &mut record, t0())));
        let replayed_ask = AGY_ASK_CALL.replace(r#""status":"in_progress""#, r#""status":"completed""#);
        assert!(chat.from_cli(&j(&update(AGY_ID, &replayed_ask)), &mut record, t0()).is_empty());
        assert!(chat.from_cli(&j(&agy_eliciting("11", AGY_ID)), &mut record, t0()).is_empty());

        let loaded = chat.from_cli(&j(&response(id(&load), &agy_new())), &mut record, t0());
        let reset = only_of(&loaded, ChatEffectKind::Reset);
        let replayed = seed_lines(reset.seed.as_ref().expect("a reset carries a seed")).into_iter().find(|l| ty(l) == "assistant").expect("an assistant line");
        assert_eq!("AskUserQuestion", s(&block(&replayed), "name"));
        assert_eq!("Pick primary color?", s(&block(&replayed)["input"]["questions"][0], "question"));

        let req = single_where(kept(&loaded), |l| ty(l) == "control_request");
        assert_eq!("acp-e-11", s(&req, "request_id"));
        assert_eq!("waiting", record.agent_status);
    }

    #[test]
    fn a_stop_a_viewer_asks_for_cancels_the_turn_and_its_questions_and_says_it_was_interrupted() {
        let (mut chat, mut record, _) = open("Agy");
        let turn = prompt(&mut chat, &mut record, "Count from 1 to 400, one number per line, nothing else.");
        chat.from_cli(&j(&update(AGY_ID, &chunk_of("agent_message_chunk", "1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n1", ""))), &mut record, t0());
        let stop = chat.from_viewer(&j(&interrupt("interrupt-1")), &mut record, t0());
        let cancel = single(sent(&stop));
        assert_eq!(("session/cancel", AGY_ID, false), (method(&cancel).as_str(), s(&params(&cancel), "sessionId").as_str(), cancel.get("id").is_some()));
        assert_eq!(
            ("control_response", "success", "interrupt-1"),
            (ty(&single(passed(&stop))).as_str(), s(&single(passed(&stop))["response"], "subtype").as_str(), s(&single(passed(&stop))["response"], "request_id").as_str())
        );

        let ended = kept(&chat.from_cli(&j(&response(id(&turn), &stopped("cancelled"))), &mut record, t0()));
        assert_eq!(strings(&["assistant", "user", "result"]), types(&ended));
        assert_eq!("[Request interrupted by user]", said(&ended[1]));
        assert_eq!(("error_during_execution", false), (s(&ended[2], "subtype").as_str(), flag(&ended[2], "is_error")));
        assert_eq!("idle", record.agent_status);

        let idle = chat.from_viewer(&j(&interrupt("interrupt-2")), &mut record, t0());
        assert!(sent(&idle).is_empty());
        assert_eq!("success", s(&single(passed(&idle))["response"], "subtype"));

        let again = prompt(&mut chat, &mut record, "Run the shell command: echo acp-lab-one");
        chat.from_cli(&j(&update(AGY_ID, AGY_RUN)), &mut record, t0());
        chat.from_cli(&j(&agy_asking("4")), &mut record, t0());
        let stop_asked = chat.from_viewer(&j(&interrupt("interrupt-3")), &mut record, t0());
        assert_eq!(
            strings(&[r#"{"jsonrpc":"2.0","id":"4","result":{"outcome":{"outcome":"cancelled"}}}"#, "session/cancel"]),
            stop_asked
                .iter()
                .filter(|e| e.kind == ChatEffectKind::ToCli)
                .map(|e| {
                    let m = method(&of(e));
                    if !m.is_empty() { m } else { utf8(e) }
                })
                .collect::<Vec<_>>()
        );
        assert_eq!(("control_cancel_request", "acp-4"), (ty(&single(kept(&stop_asked))).as_str(), s(&single(kept(&stop_asked)), "request_id").as_str()));
        assert!(chat.from_viewer(&j(&reply_to("acp-4", r#"{"behavior":"allow"}"#)), &mut record, t0()).is_empty());
        assert_eq!(
            "[Request interrupted by user]",
            said(&single_where(kept(&chat.from_cli(&j(&response(id(&again), &stopped("cancelled"))), &mut record, t0())), |l| ty(l) == "user"))
        );
    }

    #[test]
    fn a_turn_ended_as_cancelled_after_a_declined_call_was_not_interrupted() {
        let (mut chat, mut record, _) = open("OpenCode");
        let turn = prompt(&mut chat, &mut record, "Run the shell command: echo ask-two. Then reply with exactly: ran");
        const CALL: &str = "call_a6d68bfc353142359b6fbb5f";
        chat.from_cli(&j(&update(OC_ID, &chunk_of("agent_thought_chunk", "The user wants me to run a shell command and reply exactly \"ran\".", "msg_1d52c9f6b001CfZ8V6swf62K0e:reasoning:0"))), &mut record, t0());
        chat.from_cli(
            &j(&update(OC_ID, r#"{"sessionUpdate":"tool_call","toolCallId":"call_a6d68bfc353142359b6fbb5f","name":"shell","title":"shell","kind":"execute","status":"pending","locations":[{"path":"C:/Temp/acplab/ws-ask"}],"rawInput":{"cwd":"C:/Temp/acplab/ws-ask"}}"#)),
            &mut record,
            t0(),
        );
        chat.from_cli(&j(&update(OC_ID, &oc_run(CALL, "echo ask-two"))), &mut record, t0());
        chat.from_cli(&j(&oc_asking(0, CALL, "echo ask-two", OC_ID)), &mut record, t0());
        assert_eq!(
            r#"{"jsonrpc":"2.0","id":0,"result":{"outcome":{"outcome":"selected","optionId":"reject"}}}"#,
            single(raw_sent(&chat.from_viewer(&j(&reply_to("acp-0", r#"{"behavior":"deny","message":"no"}"#)), &mut record, t0())))
        );
        assert!(flag(&block(&single(kept(&chat.from_cli(&j(&update(OC_ID, OC_DECLINED)), &mut record, t0())))), "is_error"));

        let ended = kept(&chat.from_cli(&j(&response(id(&turn), r#"{"stopReason":"cancelled","usage":{"inputTokens":14323,"outputTokens":39,"totalTokens":15933},"_meta":{}}"#)), &mut record, t0()));
        assert_eq!(strings(&["result"]), types(&ended));
        assert_eq!(("error_during_execution", false), (s(&ended[0], "subtype").as_str(), flag(&ended[0], "is_error")));
    }

    #[test]
    fn how_a_turn_ended_is_said_and_a_held_message_goes_next() {
        let (mut chat, mut record, _) = open("OpenCode");
        fn end(chat: &mut AcpChat, record: &mut HostRecord, said: &str, answer: &str, error: bool) -> Vec<Value> {
            let turn = prompt(chat, record, said);
            let told = if error { format!(r#"{{"jsonrpc":"2.0","id":{},"error":{answer}}}"#, id(&turn)) } else { response(id(&turn), answer) };
            kept(&chat.from_cli(&j(&told), record, t0()))
        }

        let refused = end(&mut chat, &mut record, "one", &stopped("refusal"), false);
        assert_eq!(strings(&["result"]), types(&refused));
        assert_eq!(("error", true, "The model declined to answer."), (s(&refused[0], "subtype").as_str(), flag(&refused[0], "is_error"), s(&refused[0], "result").as_str()));

        let cut = end(&mut chat, &mut record, "two", &stopped("max_tokens"), false);
        assert_eq!(strings(&["result", "host"]), types(&cut));
        assert_eq!(
            ("success", false, "The reply was cut off at the model's length limit."),
            (s(&cut[0], "subtype").as_str(), flag(&cut[0], "is_error"), s(&cut[0], "result").as_str())
        );
        assert_eq!(("note", "The reply was cut off at the model's length limit."), (s(&cut[1], "subtype").as_str(), s(&cut[1], "text").as_str()));

        let capped = end(&mut chat, &mut record, "two-b", &stopped("max_turn_requests"), false);
        assert_eq!(strings(&["result", "host"]), types(&capped));
        assert_eq!(
            ("success", false, "Reached the turn's tool-round limit. Send \"continue\" to keep going."),
            (s(&capped[0], "subtype").as_str(), flag(&capped[0], "is_error"), s(&capped[0], "result").as_str())
        );
        assert_eq!(
            ("note", "Reached the turn's tool-round limit. Send \"continue\" to keep going."),
            (s(&capped[1], "subtype").as_str(), s(&capped[1], "text").as_str())
        );

        let failed = end(&mut chat, &mut record, "three", r#"{"code":-32603,"message":"Internal error: model unavailable"}"#, true);
        assert_eq!(
            ("error", true, "Internal error: model unavailable"),
            (s(&single(failed.clone()), "subtype").as_str(), flag(&single(failed.clone()), "is_error"), s(&single(failed), "result").as_str())
        );
        let mute = end(&mut chat, &mut record, "four", r#"{"code":-32603}"#, true);
        assert_eq!("OpenCode did not finish the turn", s(&single(mute), "result"));
        assert_eq!(("idle", "Stop"), (record.agent_status.as_str(), record.last_event.as_str()));

        let turn = prompt(&mut chat, &mut record, "five");
        assert!(chat.from_viewer(&j(&user_says("six")), &mut record, t0()).is_empty());
        let next = single(sent(&chat.from_cli(&j(&failure(id(&turn), "boom")), &mut record, t0())));
        assert_eq!(("session/prompt", "six"), (method(&next).as_str(), first_prompt_text(&next).as_str()));
    }
}

#[cfg(test)]
mod tests_part_b {
    use super::tests::*;
    use super::*;
    use crate::agy_disk::AgySubagent;
    use crate::agy_disk::tests::{asked, calling, notice, outcome, planned};

    const AGY_RUN: &str = r#"{"sessionUpdate":"tool_call","toolCallId":"call_1797129992166531750","name":"run_command","args":{"CommandLine":"echo acp-lab-one","WaitMsBeforeAsync":5000,"toolSummary":"Echo acp-lab-one"},"status":"in_progress","kind":"execute","title":"echo acp-lab-one","rawInput":{"CommandLine":"echo acp-lab-one","WaitMsBeforeAsync":5000,"toolSummary":"Echo acp-lab-one"}}"#;
    const AGY_RUN_DONE: &str = r#"{"sessionUpdate":"tool_call_update","toolCallId":"call_1797129992166531750","name":"run_command","args":{"CommandLine":"echo acp-lab-one","WaitMsBeforeAsync":5000,"toolSummary":"Echo acp-lab-one"},"status":"completed","kind":"execute","title":"echo acp-lab-one","rawInput":{"CommandLine":"echo acp-lab-one","WaitMsBeforeAsync":5000,"toolSummary":"Echo acp-lab-one"},"rawOutput":{"output":"Created At: 2026-11-13T07:27:48-06:00\nCompleted At: 2026-11-13T07:27:48-06:00\nCommand exited with code 0.\n\nCommand output:\nacp-lab-one\r\n","exit_code":0},"content":[{"type":"content","content":{"type":"text","text":"Created At: 2026-11-13T07:27:48-06:00\nCompleted At: 2026-11-13T07:27:48-06:00\nCommand exited with code 0.\n\nCommand output:\nacp-lab-one\r\n"}}]}"#;
    const THREE_COMMANDS: &str = r#"{"sessionUpdate":"available_commands_update","availableCommands":[{"name":"goal","description":"Run until done"},{"name":"plan","description":"Plan first"},{"name":"old-skill","description":"On its way out"}]}"#;
    const RELOADED_COMMANDS: &str = r#"{"sessionUpdate":"available_commands_update","availableCommands":[{"name":"goal","description":"Run until done"},{"name":"plan","description":"Plan carefully first"},{"name":"fresh-skill","description":"Just written"}]}"#;

    fn hd(kind: ChatEffectKind, tag: &str, t: &str, request: &str, ok: bool) -> (ChatEffectKind, String, String, String, bool) {
        (kind, tag.to_string(), t.to_string(), request.to_string(), ok)
    }

    fn some(text: &str) -> Option<String> {
        Some(text.to_string())
    }

    fn lines_of(v: &Value) -> Vec<Value> {
        v.get("lines").unwrap_or_else(|| panic!("no lines in {v}")).as_array().unwrap_or_else(|| panic!("lines not an array in {v}")).clone()
    }

    fn sessions_of(v: &Value) -> Vec<Value> {
        v.get("sessions").unwrap_or_else(|| panic!("no sessions in {v}")).as_array().unwrap_or_else(|| panic!("sessions not an array in {v}")).clone()
    }

    fn next_of(v: &Value) -> Value {
        v.get("next").unwrap_or_else(|| panic!("no next in {v}")).clone()
    }

    fn chunk(kind: &str, said: &str) -> String {
        chunk_of(kind, said, "")
    }

    fn catalog_reload(effects: &[ChatEffect]) -> bool {
        single_where(frames(effects), |f| ty(f) == "catalog")["reload"].as_bool().unwrap()
    }

    #[test]
    fn only_this_folders_conversations_are_listed_newest_first_without_the_open_one() {
        let (mut chat, mut record, _) = open("Agy");
        let list = single(sent(&chat.sessions("s1", "viewer-a")));
        assert_eq!(("session/list", CWD, false), (method(&list).as_str(), s(&params(&list), "cwd").as_str(), params(&list).get("cursor").is_some()));
        let answered = chat.from_cli(
            &j(&response(
                id(&list),
                &page(
                    None,
                    &[
                        listed("cb8b2f78-96ca-4832-bebf-4edd3db028ea", Some("/C:/Temp/acplab/ws"), "Sequential Tool Execution Tasks", "2026-11-13T13:32:14Z"),
                        listed(AGY_ID, Some("/C:/Temp/acplab/ws"), "Sequential File And Shell Tasks", "2026-11-13T13:29:25Z"),
                        listed("11111111-1111-4111-8111-111111111111", Some(r"C:\temp\acplab\ws"), "Has no folder of its own", "2026-08-14T15:47:54Z"),
                        listed("22222222-2222-4222-8222-222222222222", Some(r"C:\Temp\acplab\ws"), "Nor has this one", "2026-08-14T15:45:49Z"),
                        listed("9a1e3c55-0d6b-4c51-a1f4-5b7e7a0c2d11", Some("/C:/Repos/elsewhere"), "Elsewhere", "2026-11-13T13:40:00Z"),
                        listed("8b2f4d66-1e7c-4d62-b2a5-6c8f8b1d3e22", Some(r"C:\temp\acplab\ws-ask"), "Next door", "2026-11-13T13:41:00Z"),
                        listed("44444444-4444-4444-8444-444444444444", None, "No folder given", "2026-09-01T00:00:00Z"),
                        listed("../escape", Some("/C:/Temp/acplab/ws"), "Not an id", "2026-11-13T13:50:00Z"),
                    ],
                ),
            )),
            &mut record,
            t0(),
        );
        let reply = single(answered);
        assert_eq!((ChatEffectKind::Reply, "viewer-a"), (reply.kind, reply.tag.as_str()));
        let frame = of(&reply);
        assert_eq!(("sessions", "s1", AGY_ID), (ty(&frame).as_str(), s(&frame, "request").as_str(), s(&frame, "current").as_str()));
        assert_eq!(
            vec![
                ("cb8b2f78-96ca-4832-bebf-4edd3db028ea".to_string(), "Sequential Tool Execution Tasks".to_string(), ms("2026-11-13T13:32:14Z")),
                ("44444444-4444-4444-8444-444444444444".to_string(), "No folder given".to_string(), ms("2026-09-01T00:00:00Z")),
            ],
            sessions_of(&frame).iter().map(|x| (s(x, "id"), s(x, "title"), x["at"].as_i64().unwrap())).collect::<Vec<_>>()
        );
        for x in sessions_of(&frame) {
            assert!(!x["live"].as_bool().unwrap());
        }
    }

    #[test]
    fn where_no_folder_is_written_as_a_url_path_a_folder_written_plainly_is_where_it_says() {
        let (mut chat, mut record, _) = open("OpenCode");
        let list = single(sent(&chat.sessions("s1", "viewer-a")));
        let frame = of(&single(chat.from_cli(
            &j(&response(
                id(&list),
                &page(
                    None,
                    &[
                        listed(OC_OTHER, Some(r"c:\temp\acplab\ws\"), "Exact reply instruction", "2026-11-13T13:26:56.168Z"),
                        listed(OC_THIRD, Some(r"C:\Temp\acplab\ws-ask"), "Ask lab", "2026-11-13T13:48:00.000Z"),
                    ],
                ),
            )),
            &mut record,
            t0(),
        )));
        assert_eq!(vec![OC_OTHER], sessions_of(&frame).iter().map(|x| s(x, "id")).collect::<Vec<_>>());
    }

    #[test]
    fn a_list_in_pages_is_followed_to_an_empty_page() {
        let (mut chat, mut record, _) = open("OpenCode");
        let first = single(sent(&chat.sessions("s1", "viewer-a")));
        let second = single(sent(&chat.from_cli(
            &j(&response(
                id(&first),
                &page(
                    Some("eyJvcmRlciI6ImRlc2MifQ"),
                    &[
                        listed(OC_ID, Some(r"C:\Temp\acplab\ws"), "Create and update note.txt", "2026-11-13T13:28:47.366Z"),
                        listed(OC_OTHER, Some(r"C:\Temp\acplab\ws"), "Exact reply instruction", "2026-11-13T13:26:56.168Z"),
                    ],
                ),
            )),
            &mut record,
            t0(),
        )));
        assert_eq!(
            ("session/list", CWD, "eyJvcmRlciI6ImRlc2MifQ"),
            (method(&second).as_str(), s(&params(&second), "cwd").as_str(), s(&params(&second), "cursor").as_str())
        );
        let third = single(sent(&chat.from_cli(
            &j(&response(
                id(&second),
                &page(
                    Some("eyJvcmRlciI6ImRlc2MiLCJwIjoyfQ"),
                    &[
                        listed(OC_OTHER, Some(r"C:\Temp\acplab\ws"), "Exact reply instruction", "2026-11-13T13:26:56.168Z"),
                        listed(OC_THIRD, Some(r"C:\Temp\acplab\ws"), "Ask lab", "2026-11-13T13:48:00.000Z"),
                    ],
                ),
            )),
            &mut record,
            t0(),
        )));
        assert_eq!("eyJvcmRlciI6ImRlc2MiLCJwIjoyfQ", s(&params(&third), "cursor"));
        let reply = single(chat.from_cli(&j(&response(id(&third), &page(Some("eyJvcmRlciI6ImRlc2MiLCJwIjozfQ"), &[]))), &mut record, t0()));
        assert_eq!((ChatEffectKind::Reply, "viewer-a"), (reply.kind, reply.tag.as_str()));
        assert_eq!(vec![OC_THIRD, OC_OTHER], sessions_of(&of(&reply)).iter().map(|x| s(x, "id")).collect::<Vec<_>>());
    }

    #[test]
    fn a_list_that_never_ends_is_shown_as_it_stands_after_the_last_page_asked_for() {
        let (mut chat, mut record, _) = open("OpenCode");
        let mut ask = single(sent(&chat.sessions("s1", "viewer-a")));
        let mut asked_for: usize = 1;
        let answered;
        loop {
            let effects = chat.from_cli(
                &j(&response(
                    id(&ask),
                    &page(
                        Some(&format!("cursor-{asked_for}")),
                        &[listed(&format!("ses_page{asked_for:02}"), Some(r"C:\Temp\acplab\ws"), &format!("Page {asked_for}"), &format!("2026-11-{asked_for:02}T00:00:00Z"))],
                    ),
                )),
                &mut record,
                t0(),
            );
            if sent(&effects).is_empty() {
                answered = effects;
                break;
            }
            ask = single(sent(&effects));
            asked_for += 1;
            assert!(asked_for <= LIST_PAGES, "asked for more pages than the limit");
        }
        assert_eq!(LIST_PAGES, asked_for);
        assert_eq!(LIST_PAGES, sessions_of(&of(&single_where(answered, |e| e.kind == ChatEffectKind::Reply))).len());
    }

    #[test]
    fn nothing_is_listed_before_a_session_opens_or_when_the_agent_cannot_list() {
        let mut chat = AcpChat::new("OpenCode", CWD, "", "", "", "");
        let mut record = HostRecord::default();
        let hello = single(sent(&chat.start()));
        chat.from_cli(&j(&response(id(&hello), OC_INIT)), &mut record, t0());
        let early = single(chat.sessions("s1", "viewer-a"));
        assert_eq!((ChatEffectKind::Reply, 0), (early.kind, sessions_of(&of(&early)).len()));

        let mut bare = AcpChat::new("OpenCode", CWD, "", "", "", "");
        let bare_hello = single(sent(&bare.start()));
        let create = single(sent(&bare.from_cli(&j(&response(id(&bare_hello), BARE_INIT)), &mut record, t0())));
        bare.from_cli(&j(&response(id(&create), &oc_new())), &mut record, t0());
        let none = single(bare.sessions("s2", "viewer-b"));
        assert_eq!(
            (ChatEffectKind::Reply, "viewer-b", OC_ID, 0),
            (none.kind, none.tag.as_str(), s(&of(&none), "current").as_str(), sessions_of(&of(&none)).len())
        );
    }

    #[test]
    fn one_folder_is_one_folder_however_an_agent_spells_it() {
        for (spelled, same) in [
            (r"C:\temp\acplab\ws", true),
            ("/C:/Temp/acplab/ws", true),
            ("/C:/Temp/acplab/ws/", true),
            (r"C:\Temp\acplab\ws\", true),
            ("C:/Temp/acplab/ws", true),
            (r"C:\Temp\acplab\ws-ask", false),
            (r"C:\Temp\acplab", false),
            ("/C:/Repos/elsewhere", false),
        ] {
            assert_eq!(same, AcpChat::same_folder(spelled, CWD), "row {spelled:?}");
        }
    }

    #[test]
    fn the_root_of_a_drive_is_itself_however_spelled() {
        assert!(AcpChat::same_folder("/C:/", r"C:\") && AcpChat::same_folder("C:/", r"c:\"));
    }

    #[test]
    fn a_session_id_is_short_and_plain() {
        for (session, ok) in [
            (AGY_ID, true),
            (OC_ID, true),
            ("a.b_c-1", true),
            ("", false),
            ("../escape", false),
            ("a b", false),
            ("a/b", false),
            ("a\\b", false),
            ("ses\n", false),
            ("\"quoted\"", false),
        ] {
            assert_eq!(ok, AcpChat::is_session_id(session), "row {session:?}");
        }
    }

    #[test]
    fn a_session_id_is_at_most_128_characters() {
        assert!(AcpChat::is_session_id(&"a".repeat(128)));
        assert!(!AcpChat::is_session_id(&"a".repeat(129)));
    }

    #[test]
    fn the_agents_own_count_of_its_context_is_kept_on_the_record() {
        for (provider, usage) in [
            ("Agy", r#"{"sessionUpdate":"usage_update","used":9703,"size":1048576}"#),
            ("OpenCode", r#"{"sessionUpdate":"usage_update","used":9703,"size":1048576,"cost":{"amount":0,"currency":"USD"}}"#),
        ] {
            let (mut chat, mut record, _) = open(provider);
            assert_eq!((0i64, 0i64), (record.context_tokens, record.context_window), "row {provider}");
            let before = (record.context_tokens, record.context_window);
            assert!(chat.from_cli(&j(&update(session_of(provider), usage)), &mut record, t0()).is_empty(), "row {provider}");
            assert_eq!((9703i64, 1048576i64), (record.context_tokens, record.context_window), "row {provider}");
            assert_ne!(before, (record.context_tokens, record.context_window), "row {provider}");
        }
    }

    #[test]
    fn a_count_that_is_not_one_changes_nothing() {
        for usage in [
            r#"{"sessionUpdate":"usage_update"}"#,
            r#"{"sessionUpdate":"usage_update","used":"many","size":1048576}"#,
            r#"{"sessionUpdate":"usage_update","used":-5,"size":1048576}"#,
            r#"{"sessionUpdate":"usage_update","used":1.5,"size":1048576}"#,
        ] {
            let (mut chat, mut record, _) = open("Agy");
            chat.from_cli(&j(&update(AGY_ID, r#"{"sessionUpdate":"usage_update","used":500,"size":1000}"#)), &mut record, t0());
            chat.from_cli(&j(&update(AGY_ID, usage)), &mut record, t0());
            assert_eq!((500i64, 1000i64), (record.context_tokens, record.context_window), "row {usage}");
        }
    }

    #[test]
    fn a_count_with_no_size_keeps_the_count_and_says_no_size() {
        for usage in [
            r#"{"sessionUpdate":"usage_update","used":700}"#,
            r#"{"sessionUpdate":"usage_update","used":700,"size":-1}"#,
            r#"{"sessionUpdate":"usage_update","used":700,"size":"big"}"#,
        ] {
            let (mut chat, mut record, _) = open("Agy");
            chat.from_cli(&j(&update(AGY_ID, r#"{"sessionUpdate":"usage_update","used":500,"size":1000}"#)), &mut record, t0());
            chat.from_cli(&j(&update(AGY_ID, usage)), &mut record, t0());
            assert_eq!((700i64, 0i64), (record.context_tokens, record.context_window), "row {usage}");
        }
    }

    #[test]
    fn moving_to_another_conversation_takes_its_count_or_none_and_never_keeps_the_old_one() {
        let (mut chat, mut record, _) = open("OpenCode");
        chat.from_cli(&j(&update(OC_ID, r#"{"sessionUpdate":"usage_update","used":90000,"size":262144}"#)), &mut record, t0());

        let load = single(sent(&chat.resume("r1", OC_OTHER, "viewer-a")));
        chat.from_cli(&j(&update(OC_OTHER, r#"{"sessionUpdate":"usage_update","used":1200,"size":262144}"#)), &mut record, t0());
        assert_eq!(90000, record.context_tokens);
        chat.from_cli(&j(&response(id(&load), &oc_config())), &mut record, t0());
        assert_eq!((OC_OTHER, 1200i64, 262144i64), (record.session_id.as_str(), record.context_tokens, record.context_window));

        let next = single(sent(&chat.resume("r2", OC_THIRD, "viewer-a")));
        chat.from_cli(&j(&response(id(&next), &oc_config())), &mut record, t0());
        assert_eq!((OC_THIRD, 0i64, 0i64), (record.session_id.as_str(), record.context_tokens, record.context_window));
    }

    #[test]
    fn what_an_agent_says_after_its_turn_ended_is_kept_when_it_pauses_and_not_left_for_the_next_message() {
        let (mut chat, mut record) = after_a_turn("Agy");

        let began = chat.from_cli(&j(&update(AGY_ID, AGY_RUN)), &mut record, after(1.0));
        assert_eq!("busy", record.agent_status);
        let live = passed(&began);
        assert_eq!(("system", "init"), (ty(&live[0]).as_str(), s(&live[0], "subtype").as_str()));
        assert_eq!("tool_use", s(&block(&single(kept(&began))), "type"));
        assert_eq!("tool_result", s(&block(&single(kept(&chat.from_cli(&j(&update(AGY_ID, AGY_RUN_DONE)), &mut record, after(3.0))))), "type"));

        let mut typed = chat.from_cli(&j(&update(AGY_ID, &chunk("agent_message_chunk", "Done, "))), &mut record, after(20.0));
        typed.extend(chat.from_cli(&j(&update(AGY_ID, &chunk("agent_message_chunk", "the diagrams are ready."))), &mut record, after(21.0)));
        assert!(kept(&typed).is_empty());
        assert!(!passed(&typed).iter().any(|x| ty(x) == "system"));
        assert!(chat.tick(&mut record, after(22.9)).is_empty());

        let line = single(kept(&chat.tick(&mut record, after(23.0))));
        assert_eq!(("assistant", "Done, the diagrams are ready."), (ty(&line).as_str(), said(&line).as_str()));
        assert!(chat.tick(&mut record, after(24.0)).is_empty());
        assert_eq!("busy", record.agent_status);

        assert!(chat.tick(&mut record, after(50.9)).is_empty());
        let over = single(kept(&chat.tick(&mut record, after(51.0))));
        assert_eq!(("result", "success", false), (ty(&over).as_str(), s(&over, "subtype").as_str(), over["is_error"].as_bool().unwrap()));
        assert_eq!(("idle", "Stop"), (record.agent_status.as_str(), record.last_event.as_str()));
        assert!(chat.tick(&mut record, after(500.0)).is_empty());
    }

    #[test]
    fn a_message_sent_while_the_agent_was_still_saying_something_unasked_comes_after_it() {
        let (mut chat, mut record) = after_a_turn("Agy");
        chat.from_cli(&j(&update(AGY_ID, &chunk("agent_message_chunk", "Done, the diagrams are ready."))), &mut record, after(20.0));
        let from_viewer = chat.from_viewer(&j(&user_says("Are you still working?")), &mut record, after(20.5));
        let lines = kept(&from_viewer);
        assert_eq!(vec!["assistant", "user"], lines.iter().map(ty).collect::<Vec<_>>());
        assert_eq!(("Done, the diagrams are ready.", "Are you still working?"), (said(&lines[0]).as_str(), said(&lines[1]).as_str()));
        assert_eq!("session/prompt", method(&single(sent(&from_viewer))));
        chat.from_cli(&j(&response(id(&single(sent(&from_viewer))), &stopped("end_turn"))), &mut record, after(30.0));
        assert!(chat.tick(&mut record, after(600.0)).is_empty());
    }

    #[test]
    fn inside_a_turn_a_pause_ends_nothing() {
        let (mut chat, mut record, _) = open("Agy");
        let turn = prompt(&mut chat, &mut record, "think hard");
        chat.from_cli(&j(&update(AGY_ID, &chunk("agent_message_chunk", "Half a sentence"))), &mut record, after(1.0));
        assert!(chat.tick(&mut record, after(10.0)).is_empty());
        assert!(chat.tick(&mut record, after(1000.0)).is_empty());
        let ended = kept(&chat.from_cli(&j(&response(id(&turn), &stopped("end_turn"))), &mut record, after(1001.0)));
        assert_eq!(vec!["assistant", "result"], ended.iter().map(ty).collect::<Vec<_>>());
        assert_eq!("Half a sentence", said(&ended[0]));
    }

    #[test]
    fn unasked_work_is_not_over_while_a_call_is_running_until_nothing_has_been_heard_for_ten_minutes() {
        let (mut chat, mut record) = after_a_turn("Agy");
        chat.from_cli(&j(&update(AGY_ID, AGY_RUN)), &mut record, after(1.0));
        assert!(chat.tick(&mut record, after(40.0)).is_empty());
        assert!(chat.tick(&mut record, after(600.0)).is_empty());
        assert_eq!("busy", record.agent_status);
        let over = single(kept(&chat.tick(&mut record, after(601.0))));
        assert_eq!(("result", "call_1797129992166531750"), (ty(&over).as_str(), single(still_running(&over)).as_str()));
        assert_eq!("scheduled", record.agent_status);
    }

    #[test]
    fn a_call_that_reports_its_end_after_the_turn_and_news_that_is_not_work_start_nothing() {
        let (mut chat, mut record, _) = open("Agy");
        let turn = prompt(&mut chat, &mut record, "run it");
        chat.from_cli(&j(&update(AGY_ID, AGY_RUN)), &mut record, after(1.0));
        chat.from_cli(&j(&response(id(&turn), &stopped("end_turn"))), &mut record, after(2.0));
        let late = chat.from_cli(&j(&update(AGY_ID, AGY_RUN_DONE)), &mut record, after(3.0));
        assert!(passed(&late).is_empty());
        assert_eq!("idle", record.agent_status);
        assert!(passed(&chat.from_cli(&j(&update(AGY_ID, THREE_COMMANDS)), &mut record, after(4.0))).is_empty());
        assert!(!passed(&chat.from_cli(&j(&update(AGY_ID, &chunk("agent_message_chunk", ""))), &mut record, after(5.0))).iter().any(|x| ty(x) == "system"));
        assert_eq!("idle", record.agent_status);
        let ended = chat.tick(&mut record, after(60.0));
        assert_eq!("", said(&single(kept(&ended))));
        assert_eq!("idle", record.agent_status);
    }

    #[test]
    fn a_turn_that_ends_with_a_timer_running_leaves_the_session_scheduled_until_the_timer_has_fired_and_its_work_is_done() {
        let (mut chat, mut record, _) = open("Agy");
        let turn = prompt(&mut chat, &mut record, "/schedule in a minute, say it");
        chat.from_cli(&j(&update(AGY_ID, &schedule("call_s1", "in_progress", false))), &mut record, after(3.0));
        chat.from_cli(&j(&response(id(&turn), &stopped("end_turn"))), &mut record, after(6.0));
        assert_eq!(("scheduled", "Stop"), (record.agent_status.as_str(), record.last_event.as_str()));
        assert!(chat.tick(&mut record, after(40.0)).is_empty());
        assert_eq!("scheduled", record.agent_status);

        let fired = chat.from_cli(&j(&update(AGY_ID, &schedule("call_s1", "completed", true))), &mut record, after(63.0));
        assert_eq!("busy", record.agent_status);
        assert!(passed(&fired).iter().any(|x| ty(x) == "system" && s(x, "subtype") == "init"));
        chat.from_cli(&j(&update(AGY_ID, &chunk("agent_message_chunk", "TIMER-FIRED"))), &mut record, after(66.0));
        assert_eq!("busy", record.agent_status);
        assert_eq!("TIMER-FIRED", said(&single(kept(&chat.tick(&mut record, after(68.0))))));
        assert_eq!("result", ty(&single(kept(&chat.tick(&mut record, after(96.0))))));
        assert_eq!("idle", record.agent_status);

        assert!(passed(&chat.from_cli(&j(&update(AGY_ID, &schedule("call_s1", "completed", true))), &mut record, after(100.0))).is_empty());
        assert_eq!("idle", record.agent_status);
    }

    #[test]
    fn a_call_read_back_unfinished_does_not_keep_work_nobody_asked_for_open() {
        let (mut chat, mut record, _) = open("OpenCode");
        let load = single(sent(&chat.resume("r1", OC_OTHER, "viewer-a")));
        chat.from_cli(&j(&update(OC_OTHER, AGY_RUN)), &mut record, after(1.0));
        chat.from_cli(&j(&response(id(&load), &oc_config())), &mut record, after(2.0));

        chat.from_cli(&j(&update(OC_OTHER, &chunk("agent_message_chunk", "by the way"))), &mut record, after(10.0));
        assert_eq!("busy", record.agent_status);
        assert_eq!("by the way", said(&single(kept(&chat.tick(&mut record, after(12.0))))));
        assert_eq!("result", ty(&single(kept(&chat.tick(&mut record, after(40.0))))));
        assert_eq!("idle", record.agent_status);
    }

    #[test]
    fn while_another_timer_is_still_running_the_session_goes_back_to_scheduled_and_a_timer_that_fires_silently_ends_it() {
        let (mut chat, mut record, _) = open("Agy");
        let turn = prompt(&mut chat, &mut record, "two timers");
        chat.from_cli(&j(&update(AGY_ID, &schedule("call_s1", "in_progress", false))), &mut record, after(1.0));
        chat.from_cli(&j(&update(AGY_ID, &schedule("call_s2", "in_progress", false))), &mut record, after(2.0));
        chat.from_cli(&j(&response(id(&turn), &stopped("end_turn"))), &mut record, after(3.0));
        assert_eq!("scheduled", record.agent_status);

        chat.from_cli(&j(&update(AGY_ID, &schedule("call_s1", "completed", true))), &mut record, after(60.0));
        assert_eq!("busy", record.agent_status);
        chat.from_cli(&j(&update(AGY_ID, &chunk("agent_message_chunk", "first one"))), &mut record, after(61.0));
        chat.tick(&mut record, after(63.0));
        chat.tick(&mut record, after(91.0));
        assert_eq!("scheduled", record.agent_status);

        chat.from_cli(&j(&update(AGY_ID, &schedule("call_s2", "failed", true))), &mut record, after(120.0));
        assert_eq!("busy", record.agent_status);
        assert!(chat.tick(&mut record, after(149.0)).is_empty());
        assert_eq!("result", ty(&single(kept(&chat.tick(&mut record, after(150.0))))));
        assert_eq!("idle", record.agent_status);
    }

    #[test]
    fn only_a_timer_of_the_process_running_now_counts() {
        let (mut chat, mut record, _) = open("Agy");
        let turn = prompt(&mut chat, &mut record, "run it");
        chat.from_cli(&j(&update(AGY_ID, AGY_RUN)), &mut record, after(1.0));
        chat.from_cli(&j(&response(id(&turn), &stopped("end_turn"))), &mut record, after(2.0));
        assert_eq!("scheduled", record.agent_status);

        let (mut moved, mut moved_record, _) = open("OpenCode");
        let load = single(sent(&moved.resume("r1", OC_OTHER, "viewer-a")));
        moved.from_cli(&j(&update(OC_OTHER, &schedule("call_old", "in_progress", false))), &mut moved_record, after(1.0));
        moved.from_cli(&j(&response(id(&load), &oc_config())), &mut moved_record, after(2.0));
        assert_eq!("idle", moved_record.agent_status);
        moved.tick(&mut moved_record, after(4.0));
        let next = prompt(&mut moved, &mut moved_record, "hello");
        moved.from_cli(&j(&response(id(&next), &stopped("end_turn"))), &mut moved_record, after(5.0));
        assert_eq!("idle", moved_record.agent_status);
    }

    #[test]
    fn only_an_agent_measured_to_read_its_skills_again_when_reattached_offers_a_reload() {
        let (_, _, agy) = open("Agy");
        assert!(catalog_reload(&agy));
        assert!(AcpChat::rereads_commands("Agy"));
        assert!(!AcpChat::rereads_commands("OpenCode"));

        let (mut opencode, _, oc) = open("OpenCode");
        assert!(!catalog_reload(&oc));
        let refused = single(opencode.commands("c1", "viewer-a"));
        assert_eq!(hd(ChatEffectKind::Reply, "viewer-a", "commands", "c1", false), head(&refused));
        assert_eq!("OpenCode cannot reload its skills in a chat.", s(&of(&refused), "error"));

        let mut bare = AcpChat::new("Agy", CWD, "", "", "", "");
        let mut record = HostRecord::default();
        let hello = single(sent(&bare.start()));
        let create = single(sent(&bare.from_cli(&j(&response(id(&hello), BARE_INIT)), &mut record, t0())));
        let opened = bare.from_cli(&j(&response(id(&create), &agy_new())), &mut record, t0());
        assert!(!catalog_reload(&opened));
        assert_eq!("Antigravity cannot reload its skills in a chat.", s(&of(&single(bare.commands("c2", "viewer-a"))), "error"));
    }

    #[test]
    fn a_reload_reattaches_to_the_open_conversation_and_answers_when_the_agent_says_its_commands_again() {
        let (mut chat, mut record, _) = open("Agy");
        chat.from_cli(&j(&update(AGY_ID, THREE_COMMANDS)), &mut record, t0());
        let settings = chat.settings_frame();

        let asked_for = chat.commands("c1", "viewer-a");
        let resume = single(asked_for);
        assert_eq!(ChatEffectKind::ToCli, resume.kind);
        let resumed = of(&resume);
        assert_eq!(
            ("session/resume", AGY_ID, CWD, 0usize),
            (
                method(&resumed).as_str(),
                s(&params(&resumed), "sessionId").as_str(),
                s(&params(&resumed), "cwd").as_str(),
                params(&resumed)["mcpServers"].as_array().unwrap().len()
            )
        );

        let other_settings = format!(
            r#"{{"sessionId":"{AGY_ID}","configOptions":{}}}"#,
            AGY_OPTIONS.replace(r#""currentValue":"gemini-4-carbon""#, r#""currentValue":"gemini-4-argon""#)
        );
        assert!(other_settings.contains("gemini-4-argon"));
        assert!(chat.from_cli(&j(&response(id(&resumed), &other_settings)), &mut record, t0()).is_empty());
        assert_eq!(settings, chat.settings_frame());

        let told = chat.from_cli(&j(&update(AGY_ID, RELOADED_COMMANDS)), &mut record, t0());
        assert_eq!(vec![ChatEffectKind::Frame, ChatEffectKind::Reply], told.iter().map(|e| e.kind).collect::<Vec<_>>());
        assert_eq!(vec!["goal", "plan", "fresh-skill"], of(&told[0])["commands"].as_array().unwrap().iter().map(|c| s(c, "name")).collect::<Vec<_>>());
        assert_eq!(hd(ChatEffectKind::Reply, "viewer-a", "commands", "c1", true), head(&told[1]));
        let answer = of(&told[1]);
        assert_eq!(3, answer["count"].as_i64().unwrap());
        assert_eq!(vec!["fresh-skill"], names_in(&answer, "added"));
        assert_eq!(vec!["old-skill"], names_in(&answer, "removed"));
        assert_eq!(vec!["plan"], names_in(&answer, "changed"));

        assert_eq!(vec![ChatEffectKind::Frame], chat.from_cli(&j(&update(AGY_ID, THREE_COMMANDS)), &mut record, t0()).iter().map(|e| e.kind).collect::<Vec<_>>());
    }

    #[test]
    fn a_reload_that_finds_nothing_different_says_so() {
        let (mut chat, mut record, _) = open("Agy");
        chat.from_cli(&j(&update(AGY_ID, THREE_COMMANDS)), &mut record, t0());
        let resume = single(sent(&chat.commands("c1", "viewer-a")));
        chat.from_cli(&j(&response(id(&resume), &agy_new())), &mut record, t0());
        let answer = of(&single_where(chat.from_cli(&j(&update(AGY_ID, THREE_COMMANDS)), &mut record, t0()), |e| e.kind == ChatEffectKind::Reply));
        assert_eq!(
            (3i64, 0usize, 0usize, 0usize),
            (answer["count"].as_i64().unwrap(), names_in(&answer, "added").len(), names_in(&answer, "removed").len(), names_in(&answer, "changed").len())
        );
    }

    #[test]
    fn a_reload_waits_for_the_turn_to_end_and_what_is_typed_while_it_runs_waits_for_it() {
        let mut early = AcpChat::new("Agy", CWD, "", "", "", "");
        let hello = single(sent(&early.start()));
        early.from_cli(&j(&response(id(&hello), AGY_INIT)), &mut HostRecord::default(), t0());
        assert_eq!("The session is still opening.", s(&of(&single(early.commands("c0", "viewer-a"))), "error"));

        let (mut chat, mut record, _) = open("Agy");
        let turn = prompt(&mut chat, &mut record, "busy now");
        let refused = single(chat.commands("c1", "viewer-a"));
        assert_eq!(hd(ChatEffectKind::Reply, "viewer-a", "commands", "c1", false), head(&refused));
        assert_eq!("Reload when the turn has finished.", s(&of(&refused), "error"));
        chat.from_cli(&j(&response(id(&turn), &stopped("end_turn"))), &mut record, t0());

        let resume = single(sent(&chat.commands("c2", "viewer-a")));
        assert_eq!("session/resume", method(&resume));
        assert_eq!("The skills are already being reloaded.", s(&of(&single(chat.commands("c3", "viewer-b"))), "error"));
        assert_eq!("The session is already changing.", s(&of(&single(chat.resume("r1", "11111111-1111-4111-8111-111111111111", "viewer-a"))), "error"));
        assert!(sent(&chat.from_viewer(&j(&user_says("typed meanwhile")), &mut record, t0())).is_empty());
        let after_it = single(sent(&chat.from_cli(&j(&response(id(&resume), &agy_new())), &mut record, t0())));
        assert_eq!(("session/prompt", "typed meanwhile"), (method(&after_it).as_str(), s(&params(&after_it)["prompt"][0], "text").as_str()));
    }

    #[test]
    fn a_reload_the_agent_refuses_is_told_to_the_asker_and_another_can_be_asked() {
        let (mut chat, mut record, _) = open("Agy");
        chat.from_cli(&j(&update(AGY_ID, THREE_COMMANDS)), &mut record, t0());
        let first = single(sent(&chat.commands("c1", "viewer-a")));
        let failed = single(chat.from_cli(&j(&failure(id(&first), "not now")), &mut record, t0()));
        assert_eq!(hd(ChatEffectKind::Reply, "viewer-a", "commands", "c1", false), head(&failed));
        assert_eq!("Antigravity could not reload its skills: not now", s(&of(&failed), "error"));
        assert!(!chat.from_cli(&j(&update(AGY_ID, THREE_COMMANDS)), &mut record, t0()).iter().any(|e| e.kind == ChatEffectKind::Reply));

        let second = single(sent(&chat.commands("c2", "viewer-a")));
        assert!(chat.from_cli(&j(&response(id(&second), &agy_new())), &mut record, t0()).is_empty());
        let third = single(sent(&chat.commands("c3", "viewer-b")));
        assert_eq!("session/resume", method(&third));
        chat.from_cli(&j(&response(id(&third), &agy_new())), &mut record, t0());
        let answer = single_where(chat.from_cli(&j(&update(AGY_ID, RELOADED_COMMANDS)), &mut record, t0()), |e| e.kind == ChatEffectKind::Reply);
        assert_eq!(hd(ChatEffectKind::Reply, "viewer-b", "commands", "c3", true), head(&answer));
    }

    #[test]
    fn moving_to_another_conversation_ends_a_reload_that_was_waiting_for_the_commands() {
        let (mut chat, mut record, _) = open("Agy");
        let resume = single(sent(&chat.commands("c1", "viewer-a")));
        chat.from_cli(&j(&response(id(&resume), &agy_new())), &mut record, t0());
        assert_eq!("session/load", method(&single(sent(&chat.resume("r1", "11111111-1111-4111-8111-111111111111", "viewer-a")))));
        assert!(
            !chat
                .from_cli(&j(&update("11111111-1111-4111-8111-111111111111", RELOADED_COMMANDS)), &mut record, t0())
                .iter()
                .any(|e| e.kind == ChatEffectKind::Reply)
        );
    }

    #[test]
    fn a_move_is_refused_with_the_reason_when_it_cannot_be_made() {
        let (mut chat, mut record, _) = open("OpenCode");
        for (session, why) in [("../elsewhere", "That is not a conversation."), ("", "That is not a conversation."), (OC_ID, "That conversation is the one open here.")] {
            let refused = single(chat.resume("r0", session, "viewer-a"));
            let frame = of(&refused);
            assert_eq!(
                (ChatEffectKind::Reply, "viewer-a", "resumed", "r0", false, why),
                (
                    refused.kind,
                    refused.tag.as_str(),
                    ty(&frame).as_str(),
                    s(&frame, "request").as_str(),
                    frame["ok"].as_bool().unwrap(),
                    s(&frame, "error").as_str()
                ),
                "row {session:?}"
            );
        }
        let turn = prompt(&mut chat, &mut record, "busy now");
        assert_eq!("Stop the current turn first.", s(&of(&single(chat.resume("r1", OC_OTHER, "viewer-a"))), "error"));
        chat.from_cli(&j(&response(id(&turn), &stopped("end_turn"))), &mut record, t0());

        assert_eq!("session/load", method(&single(sent(&chat.resume("r2", OC_OTHER, "viewer-a")))));
        assert_eq!("The session is already changing.", s(&of(&single(chat.resume("r3", OC_THIRD, "viewer-b"))), "error"));

        let mut early = AcpChat::new("OpenCode", CWD, "", "", "", "");
        let hello = single(sent(&early.start()));
        early.from_cli(&j(&response(id(&hello), OC_INIT)), &mut HostRecord::default(), t0());
        assert_eq!("The session is already changing.", s(&of(&single(early.resume("r4", OC_OTHER, "viewer-a"))), "error"));
    }

    #[test]
    fn a_move_replays_the_conversation_into_a_fresh_scrollback_named_as_the_list_named_it() {
        let (mut chat, mut record, _) = open("OpenCode");
        let list = single(sent(&chat.sessions("s1", "viewer-a")));
        chat.from_cli(
            &j(&response(
                id(&list),
                &page(
                    None,
                    &[
                        listed(OC_ID, Some(r"C:\Temp\acplab\ws"), "Create and update note.txt", "2026-11-13T13:28:47.366Z"),
                        listed(OC_OTHER, Some(r"C:\Temp\acplab\ws"), "Exact reply instruction", "2026-11-13T13:26:56.168Z"),
                    ],
                ),
            )),
            &mut record,
            t0(),
        );

        let load = single(sent(&chat.resume("r1", OC_OTHER, "viewer-a")));
        assert_eq!(("session/load", OC_OTHER, CWD), (method(&load).as_str(), s(&params(&load), "sessionId").as_str(), s(&params(&load), "cwd").as_str()));
        assert!(chat.from_viewer(&j(&user_says("after the move")), &mut record, t0()).is_empty());
        assert!(chat.from_cli(&j(&update(OC_OTHER, &chunk_of("user_message_chunk", "Reply with exactly: ok", "msg_1d516f5b9001user0000000001"))), &mut record, t0()).is_empty());
        assert!(chat.from_cli(&j(&update(OC_OTHER, &chunk_of("agent_message_chunk", "ok", "msg_1d516f5c0001cknepk9K9XP7Km"))), &mut record, t0()).is_empty());
        assert_eq!(OC_ID, record.session_id);

        let loaded = chat.from_cli(&j(&response(id(&load), &oc_config())), &mut record, after(3.0));
        let seed = seeded(&loaded);
        assert_eq!((OC_OTHER, "Exact reply instruction", false), (seed.session.as_str(), seed.title.as_str(), seed.earlier));
        let lines: Vec<Value> = seed.lines.iter().map(|x| l(x)).collect();
        assert_eq!(
            vec![("user".to_string(), "Reply with exactly: ok".to_string()), ("assistant".to_string(), "ok".to_string())],
            lines.iter().map(|x| (ty(x), said(x))).collect::<Vec<_>>()
        );
        for x in &lines {
            assert!(x["history"].as_bool().unwrap());
        }
        assert_eq!((OC_OTHER, "Exact reply instruction"), (record.session_id.as_str(), record.title.as_str()));
        assert!(frames(&loaded).iter().any(|f| ty(f) == "catalog"));
        assert!(sent(&loaded).is_empty());
        let next = single(sent(&chat.tick(&mut record, after(5.0))));
        assert_eq!(
            ("session/prompt", OC_OTHER, "after the move"),
            (method(&next).as_str(), s(&params(&next), "sessionId").as_str(), s(&params(&next)["prompt"][0], "text").as_str())
        );

        assert!(chat.from_cli(&j(&update(OC_ID, &chunk_of("agent_message_chunk", "from the old one", "msg_old"))), &mut record, t0()).is_empty());
    }

    #[test]
    fn a_move_that_fails_tells_the_asker_and_the_session_stays() {
        let (mut chat, mut record, _) = open("OpenCode");
        let load = single(sent(&chat.resume("r1", OC_OTHER, "viewer-b")));
        let told = single(chat.from_cli(&j(&failure(id(&load), "Session not found")), &mut record, t0()));
        assert_eq!(
            (ChatEffectKind::Reply, "viewer-b", false, "Could not resume that conversation: Session not found"),
            (told.kind, told.tag.as_str(), of(&told)["ok"].as_bool().unwrap(), s(&of(&told), "error").as_str())
        );
        assert_eq!(OC_ID, record.session_id);
        assert_eq!(OC_ID, s(&params(&prompt(&mut chat, &mut record, "still here")), "sessionId"));
    }

    #[test]
    fn a_replay_larger_than_the_scrollback_keeps_the_newest_lines_and_is_named_by_what_was_first_said_in_them() {
        let (mut chat, mut record, _) = open_with("OpenCode", "", "", "", 600);
        let load = single(sent(&chat.resume("r1", OC_OTHER, "viewer-a")));
        for replayed in [
            chunk_of("user_message_chunk", &"a".repeat(300), "msg_u1"),
            chunk_of("agent_message_chunk", &"b".repeat(300), "msg_a1"),
            chunk_of("user_message_chunk", "short question", "msg_u2"),
            chunk_of("agent_message_chunk", "tail", "msg_a2"),
        ] {
            chat.from_cli(&j(&update(OC_OTHER, &replayed)), &mut record, t0());
        }
        let seed = seeded(&chat.from_cli(&j(&response(id(&load), &oc_config())), &mut record, t0()));
        assert_eq!(vec!["msg_u2", "msg_a2"], seed.lines.iter().map(|x| s(&l(x), "uuid")).collect::<Vec<_>>());
        assert!(seed.lines.iter().map(|x| x.len() + 1).sum::<usize>() <= 600);
        assert_eq!("short question", seed.title);
    }

    #[test]
    fn there_is_never_an_earlier_page_to_give() {
        let (mut chat, _, _) = open("OpenCode");
        let pg = single(chat.history("h1", "msg_1d5188c07001fdiBvEW46G1J9u", "viewer-a"));
        assert_eq!((ChatEffectKind::Reply, "viewer-a"), (pg.kind, pg.tag.as_str()));
        let frame = of(&pg);
        assert_eq!(("history", "h1", 0usize, true), (ty(&frame).as_str(), s(&frame, "request").as_str(), lines_of(&frame).len(), next_of(&frame).is_null()));
    }

    #[test]
    fn the_agents_commands_go_into_the_catalog() {
        let (mut chat, mut record, _) = open("OpenCode");
        let told = chat.from_cli(
            &j(&update(
                OC_ID,
                r#"{"sessionUpdate":"available_commands_update","availableCommands":[{"name":"init","description":"guided AGENTS.md setup"},{"name":"review","description":"review changes [commit|branch|pr], defaults to uncommitted"},{"name":"","description":"nameless"}]}"#,
            )),
            &mut record,
            t0(),
        );
        let catalog_effect = single(told.iter().filter(|e| e.kind == ChatEffectKind::Frame).collect::<Vec<_>>());
        let catalog = of(catalog_effect);
        assert_eq!("catalog", ty(&catalog));
        assert_eq!(
            vec![
                ("init".to_string(), "guided AGENTS.md setup".to_string(), String::new()),
                ("review".to_string(), "review changes [commit|branch|pr], defaults to uncommitted".to_string(), String::new()),
            ],
            catalog["commands"].as_array().unwrap().iter().map(|c| (s(c, "name"), s(c, "description"), s(c, "hint"))).collect::<Vec<_>>()
        );
        assert_eq!(String::from_utf8(catalog_effect.data.clone()).unwrap(), chat.catalog_frame());
        assert_eq!(3, catalog["models"].as_array().unwrap().len());
    }

    #[test]
    fn what_is_not_this_sessions_or_not_an_object_is_let_go() {
        let (mut chat, mut record, _) = open("OpenCode");
        assert!(chat.from_cli(&j(&update(OC_OTHER, &chunk_of("agent_message_chunk", "not here", "msg_x"))), &mut record, t0()).is_empty());
        for odd in [
            "[]",
            "7",
            r#"{"jsonrpc":"2.0","method":"session/update"}"#,
            r#"{"jsonrpc":"2.0","method":"session/update","params":[]}"#,
            r#"{"jsonrpc":"2.0","id":999,"result":{}}"#,
            r#"{"jsonrpc":"2.0","id":"x","result":{}}"#,
        ] {
            assert!(chat.from_cli(&j(odd), &mut record, t0()).is_empty(), "from the agent: {odd}");
        }
        for odd in [
            r#"{"type":"user"}"#,
            r#"{"type":"user","message":7}"#,
            r#"{"type":"control_response","response":5}"#,
            r#"{"type":"control_request","request":[]}"#,
            "{}",
        ] {
            assert!(sent(&chat.from_viewer(&j(odd), &mut record, t0())).is_empty(), "from a viewer: {odd}");
        }
    }

    #[test]
    fn a_conversation_too_long_for_the_scrollback_says_there_is_more_and_hands_it_over_a_page_at_a_time() {
        let (mut chat, _, seed) = reopened("OpenCode", 500, 6_000, None);
        assert!(seed.earlier);
        let shown: Vec<Value> = seed.lines.iter().map(|x| l(x)).collect();
        assert!((20..=60).contains(&shown.len()), "{} shown", shown.len());
        assert_eq!("answer 500", said(shown.last().unwrap()));

        let pg = earlier(&mut chat, &s(&shown[0], "uuid"));
        assert_eq!(("history", "h1"), (ty(&pg).as_str(), s(&pg, "request").as_str()));
        let lines = lines_of(&pg);
        assert_eq!(PAGE_LINES, lines.len());
        assert!(next_of(&pg).is_number(), "next is {}", next_of(&pg));
        let first = shown.len();
        let nth = |from_end: usize| {
            let line = 1000 - from_end;
            format!("{}{}", if line.is_multiple_of(2) { "question " } else { "answer " }, line / 2 + 1)
        };
        assert_eq!(nth(first + 1), said(&lines[lines.len() - 1]));
        assert_eq!(nth(first + 2), said(&lines[lines.len() - 2]));
        assert_eq!(nth(first + PAGE_LINES), said(&lines[0]));

        let second = lines_of(&earlier(&mut chat, &s(&lines[0], "uuid")));
        assert_eq!(PAGE_LINES, second.len());
        assert_eq!(nth(first + PAGE_LINES + 1), said(&second[second.len() - 1]));
        let last = earlier(&mut chat, &s(&second[0], "uuid"));
        assert!(next_of(&last).is_null(), "next is {}", next_of(&last));
        let start = lines_of(&last);
        assert_eq!(("question 1".to_string(), 1000 - first - 2 * PAGE_LINES), (said(&start[0]), start.len()));

        for none in [s(&start[0], "uuid"), "no-such-message".to_string(), String::new()] {
            let empty = earlier(&mut chat, &none);
            assert_eq!((0usize, true), (lines_of(&empty).len(), next_of(&empty).is_null()), "before {none:?}");
        }
        let asked_for = single(chat.history("h7", &s(&shown[0], "uuid"), "viewer-b"));
        assert_eq!((ChatEffectKind::Reply, "viewer-b", "h7"), (asked_for.kind, asked_for.tag.as_str(), s(&of(&asked_for), "request").as_str()));
    }

    #[test]
    fn a_page_is_as_many_lines_as_fit_and_never_none_while_there_are_some() {
        let mut chat = AcpChat::new("OpenCode", CWD, "", "", "", "").with_budget(2_000);
        let mut record = HostRecord::default();
        let hello = single(sent(&chat.start()));
        let create = single(sent(&chat.from_cli(&j(&response(id(&hello), OC_INIT)), &mut record, t0())));
        chat.from_cli(&j(&response(id(&create), &oc_new())), &mut record, t0());
        let load = single(sent(&chat.resume("r1", OC_OTHER, "viewer-a")));
        let big = "x".repeat((PAGE_BYTES * 3 / 5) as usize);
        for answer in ["start", big.as_str(), big.as_str(), big.as_str(), "end"] {
            chat.from_cli(&j(&update(OC_OTHER, &chunk("user_message_chunk", "q"))), &mut record, t0());
            chat.from_cli(&j(&update(OC_OTHER, &chunk("agent_message_chunk", answer))), &mut record, t0());
        }
        let shown: Vec<Value> = seeded(&chat.from_cli(&j(&response(id(&load), &oc_config())), &mut record, t0())).lines.iter().map(|x| l(x)).collect();
        assert_eq!("end", said(shown.last().unwrap()));
        assert_eq!("q", said(&shown[0]));

        let pg = lines_of(&earlier(&mut chat, &s(&shown[0], "uuid")));
        assert_eq!(vec![1, big.len()], pg.iter().map(|x| said(x).len()).collect::<Vec<_>>());

        let mut huge = AcpChat::new("OpenCode", CWD, "", "", "", "").with_budget(2_000);
        let huge_hello = single(sent(&huge.start()));
        let create = single(sent(&huge.from_cli(&j(&response(id(&huge_hello), OC_INIT)), &mut record, t0())));
        huge.from_cli(&j(&response(id(&create), &oc_new())), &mut record, t0());
        let load = single(sent(&huge.resume("r1", OC_OTHER, "viewer-a")));
        huge.from_cli(&j(&update(OC_OTHER, &chunk("agent_message_chunk", &"y".repeat((PAGE_BYTES * 2) as usize)))), &mut record, t0());
        huge.from_cli(&j(&update(OC_OTHER, &chunk("user_message_chunk", "after it"))), &mut record, t0());
        huge.from_cli(&j(&update(OC_OTHER, &chunk("agent_message_chunk", &"z".repeat(3_000)))), &mut record, t0());
        let shown: Vec<Value> = seeded(&huge.from_cli(&j(&response(id(&load), &oc_config())), &mut record, t0())).lines.iter().map(|x| l(x)).collect();
        assert_eq!(1, shown.len());
        let two = lines_of(&earlier(&mut huge, &s(&shown[0], "uuid")));
        assert_eq!("after it", said(&single(two.clone())));
        assert_eq!((PAGE_BYTES * 2) as usize, said(&single(lines_of(&earlier(&mut huge, &s(&two[0], "uuid"))))).len());
    }

    #[test]
    fn what_is_said_after_a_conversation_is_opened_is_remembered_with_its_time_for_the_pages_to_come() {
        let (mut chat, mut record, seed) = reopened("OpenCode", 2, 1_000_000, None);
        assert!(!seed.earlier);
        let turn = single_where(sent(&chat.from_viewer(&j(&user_says("and now?")), &mut record, after(60.0))), |m| method(m) == "session/prompt");
        chat.from_cli(&j(&update(OC_OTHER, &chunk("agent_message_chunk", "Now this."))), &mut record, after(62.0));
        chat.from_cli(&j(&update(OC_OTHER, AGY_RUN)), &mut record, after(63.0));
        chat.from_cli(&j(&update(OC_OTHER, AGY_RUN_DONE)), &mut record, after(64.0));
        chat.from_cli(&j(&update(OC_OTHER, &chunk("agent_message_chunk", "All done."))), &mut record, after(65.0));
        let ended = kept(&chat.from_cli(&j(&response(id(&turn), &stopped("end_turn"))), &mut record, after(66.0)));
        assert_eq!("All done.", said(&ended[0]));

        let pg = lines_of(&earlier(&mut chat, &s(&ended[0], "uuid")));
        assert_eq!(vec!["question 1", "answer 1", "question 2", "answer 2", "and now?", "Now this."], pg.iter().take(6).map(said).collect::<Vec<_>>());
        assert_eq!(vec!["assistant", "user"], pg.iter().skip(6).map(ty).collect::<Vec<_>>());
        assert_eq!(
            vec![
                None,
                None,
                None,
                None,
                some("2026-11-13T13:01:00.000Z"),
                some("2026-11-13T13:01:03.000Z"),
                some("2026-11-13T13:01:03.000Z"),
                some("2026-11-13T13:01:04.000Z"),
            ],
            pg.iter().map(when).collect::<Vec<_>>()
        );
        assert_eq!(format!("{}:r", s(&pg[6], "uuid")), s(&pg[7], "uuid"));
        assert_eq!(some("2026-11-13T13:01:06.000Z"), when(&ended[0]));
    }

    #[test]
    fn moving_to_another_conversation_or_starting_one_leaves_nothing_of_the_last_ones_past() {
        let (mut chat, mut record, seed) = reopened("OpenCode", 30, 1_500, None);
        assert!(seed.earlier);
        let oldest = s(&l(&seed.lines[0]), "uuid");
        assert_ne!(0, lines_of(&earlier(&mut chat, &oldest)).len());

        let load = single(sent(&chat.resume("r2", OC_THIRD, "viewer-a")));
        chat.from_cli(&j(&update(OC_THIRD, &chunk("user_message_chunk", "another one"))), &mut record, t0());
        assert_ne!(0, lines_of(&earlier(&mut chat, &oldest)).len());
        let next = seeded(&chat.from_cli(&j(&response(id(&load), &oc_config())), &mut record, t0()));
        assert!(!next.earlier);
        assert_eq!(0, lines_of(&earlier(&mut chat, &oldest)).len());
        assert_eq!(0, lines_of(&earlier(&mut chat, &s(&l(&next.lines[0]), "uuid"))).len());
    }

    #[test]
    fn the_past_is_kept_up_to_a_size_and_the_oldest_of_it_goes_first() {
        let (mut chat, mut record, _) = reopened("OpenCode", 0, 1_000_000, None);
        chat.log_most = 1_200;
        let mut last = String::new();
        for i in 1..=20 {
            let turn = single_where(sent(&chat.from_viewer(&j(&user_says(&format!("question {i}"))), &mut record, after(i as f64))), |m| method(m) == "session/prompt");
            chat.from_cli(&j(&update(OC_OTHER, &chunk("agent_message_chunk", &format!("answer {i}")))), &mut record, after(i as f64));
            last = s(&kept(&chat.from_cli(&j(&response(id(&turn), &stopped("end_turn"))), &mut record, after(i as f64)))[0], "uuid");
        }
        let pg = earlier(&mut chat, &last);
        let lines: Vec<Value> = lines_of(&pg).into_iter().filter(|x| ty(x) != "result").collect();
        assert!(next_of(&pg).is_null(), "next is {}", next_of(&pg));
        assert_eq!("question 20", said(lines.last().unwrap()));
        assert!((2..=12).contains(&lines.len()), "{} lines", lines.len());
        assert!(!lines.iter().any(|x| matches!(said(x).as_str(), "question 1" | "answer 1" | "question 10")));
    }

    #[test]
    fn a_replayed_antigravity_conversation_gets_the_times_its_transcript_on_disk_has() {
        let disk = FakeDisk::default();
        disk.keep(
            AGY_OTHER,
            steps_of(&[
                asked(0, "2026-03-04T10:00:05Z", "question 1"),
                planned(1, "2026-03-04T10:00:07Z", "answer 1", "", &[]),
                asked(2, "2026-03-04T18:30:00Z", "question 2"),
                planned(3, "2026-03-04T18:30:09Z", "answer 2", "", &[]),
            ]),
        );

        let (mut chat, _, seed) = reopened("Agy", 3, 1_000_000, Some(disk.clone()));
        let lines: Vec<Value> = seed.lines.iter().map(|x| l(x)).collect();
        assert_eq!(
            vec![some("2026-03-04T10:00:05.000Z"), some("2026-03-04T10:00:07.000Z"), some("2026-03-04T18:30:00.000Z"), some("2026-03-04T18:30:09.000Z"), None, None],
            lines.iter().map(when).collect::<Vec<_>>()
        );
        for x in &lines {
            assert!(x["history"].as_bool().unwrap());
        }
        assert_eq!(some("2026-03-04T10:00:05.000Z"), when(&lines_of(&earlier(&mut chat, &s(&lines[1], "uuid")))[0]));

        let elsewhere = FakeDisk::default();
        elsewhere.keep(OC_OTHER, disk.0.lock().unwrap().kept[AGY_OTHER].clone());
        for x in reopened("OpenCode", 2, 1_000_000, Some(elsewhere)).2.lines.iter().map(|x| l(x)) {
            assert_eq!(None, when(&x));
        }
        for x in reopened("Agy", 2, 1_000_000, Some(FakeDisk::default())).2.lines.iter().map(|x| l(x)) {
            assert_eq!(None, when(&x));
        }
    }

    #[test]
    fn the_call_that_starts_a_subagent_reads_as_an_agent_with_its_role_and_what_it_was_asked() {
        let (mut chat, mut record, _) = open("Agy");
        prompt(&mut chat, &mut record, "have a subagent list the files");
        let shown = single(kept(&chat.from_cli(&j(&update(AGY_ID, &spawning("call_sp1", "in_progress", "File Lister", false))), &mut record, after(4.0))));
        let call = block(&shown);
        assert_eq!(("tool_use", "call_sp1", "Agent"), (s(&call, "type").as_str(), s(&call, "id").as_str(), s(&call, "name").as_str()));
        let input = &call["input"];
        assert_eq!(
            ("File Lister", "List the files.", "self"),
            (s(input, "description").as_str(), s(input, "prompt").as_str(), s(input, "subagent_type").as_str())
        );
        let bare = single(kept(&chat.from_cli(&j(&update(AGY_ID, &spawning("call_sp2", "in_progress", "", false))), &mut record, after(5.0))));
        assert_eq!("Subagent", s(&block(&bare)["input"], "description"));
    }

    #[test]
    fn how_far_along_a_subagent_is_reads_by_what_its_command_is_for() {
        let (mut chat, mut record, _) = delegated("File Lister", false);
        chat.outside(news(AGY_ID, vec![(SUB1, "File Lister", ALIVE, steps_of(&[notice(0, "2026-03-04T10:00:00Z", "your task")]))]), &mut record, after(6.0));
        let ran = kept(&chat.outside(
            news(
                AGY_ID,
                vec![(
                    SUB1,
                    "File Lister",
                    ALIVE,
                    steps_of(&[calling(1, "2026-03-04T10:00:02Z", "run_command", &[("CommandLine", "\"dir /b\""), ("toolSummary", "\"List the files\"")])]),
                )],
            ),
            &mut record,
            after(10.0),
        ));
        assert_eq!(("dir /b", "List the files"), (s(&block(&ran[0])["input"], "command").as_str(), s(&block(&ran[0])["input"], "summary").as_str()));
        assert_eq!("Shell List the files", s(&ran[1], "description"));
    }

    #[test]
    fn what_a_subagent_does_is_shown_under_its_call_as_it_writes_it_and_the_session_waits_on_it() {
        let (mut chat, mut record, turn) = delegated("File Lister", false);
        let seen = kept(&chat.outside(news(AGY_ID, vec![(SUB1, "File Lister", ALIVE, steps_of(&[notice(0, "2026-03-04T10:00:00Z", "your task")]))]), &mut record, after(6.0)));
        let started = single(seen);
        assert_eq!(
            ("system", "task_started", "call_sp1", SUB1, "File Lister", true),
            (
                ty(&started).as_str(),
                s(&started, "subtype").as_str(),
                s(&started, "tool_use_id").as_str(),
                s(&started, "task_id").as_str(),
                s(&started, "description").as_str(),
                started["is_backgrounded"].as_bool().unwrap()
            )
        );
        assert_eq!("busy", record.agent_status);

        chat.from_cli(&j(&response(turn, &stopped("end_turn"))), &mut record, after(9.0));
        assert_eq!(("scheduled", "Stop"), (record.agent_status.as_str(), record.last_event.as_str()));

        let ran = kept(&chat.outside(
            news(AGY_ID, vec![(SUB1, "File Lister", ALIVE, steps_of(&[planned(1, "2026-03-04T10:00:02Z", "", "I will list them.", &[("run_command", "CommandLine", "\"dir /b\"")])]))]),
            &mut record,
            after(10.0),
        ));
        assert_eq!(vec!["assistant", "system"], ran.iter().map(ty).collect::<Vec<_>>());
        assert_eq!(
            (some("call_sp1"), "tool_use".to_string(), "Shell".to_string(), "dir /b".to_string()),
            (parent(&ran[0]), s(&block(&ran[0]), "type"), s(&block(&ran[0]), "name"), s(&block(&ran[0])["input"], "command"))
        );
        assert_eq!(
            ("task_progress", "call_sp1", "Shell dir /b", 1i64),
            (s(&ran[1], "subtype").as_str(), s(&ran[1], "tool_use_id").as_str(), s(&ran[1], "description").as_str(), ran[1]["usage"]["tool_uses"].as_i64().unwrap())
        );
        assert_eq!(some("2026-11-13T13:00:10.000Z"), when(&ran[0]));

        let back = kept(&chat.outside(
            news(
                AGY_ID,
                vec![(
                    SUB1,
                    "File Lister",
                    ALIVE,
                    steps_of(&[outcome(2, "2026-03-04T10:00:09Z", "Created At: then\nCompleted At: later\nCreated At: then\nCompleted At: later\na.txt\nb.txt", "DONE")]),
                )],
            ),
            &mut record,
            after(17.0),
        ));
        assert_eq!(
            ("user".to_string(), some("call_sp1"), "tool_result".to_string(), s(&block(&ran[0]), "id"), "a.txt\nb.txt".to_string()),
            (ty(&back[0]), parent(&back[0]), s(&block(&back[0]), "type"), s(&block(&back[0]), "tool_use_id"), s(&block(&back[0]), "content"))
        );
        assert_eq!("scheduled", record.agent_status);

        let reported = chat.outside(
            news(AGY_ID, vec![(SUB1, "File Lister", ALIVE, steps_of(&[planned(3, "2026-03-04T10:00:12Z", "Two files: a.txt and b.txt.", "", &[])]))]),
            &mut record,
            after(20.0),
        );
        let done = kept(&reported);
        assert_eq!((some("call_sp1"), "Two files: a.txt and b.txt.".to_string()), (parent(&done[0]), said(&done[0])));
        let last = done.last().unwrap();
        assert_eq!(("task_notification", "call_sp1", "completed"), (s(last, "subtype").as_str(), s(last, "tool_use_id").as_str(), s(last, "status").as_str()));
        assert_ne!(s(&ran[0], "uuid"), s(&done[0], "uuid"));
        assert_eq!("busy", record.agent_status);
        assert!(passed(&reported).iter().any(|x| ty(x) == "system" && s(x, "subtype") == "init"));
        chat.from_cli(&j(&update(AGY_ID, &chunk("agent_message_chunk", "The subagent found two files."))), &mut record, after(22.0));
        assert_eq!("The subagent found two files.", said(&single(kept(&chat.tick(&mut record, after(24.0))))));
        assert_eq!("result", ty(&single(kept(&chat.tick(&mut record, after(52.0))))));
        assert_eq!("idle", record.agent_status);
        assert!(chat.outside(news(AGY_ID, vec![(SUB1, "File Lister", ALIVE, Vec::new())]), &mut record, after(60.0)).is_empty());
        assert_eq!("idle", record.agent_status);

        let again = kept(&chat.outside(news(AGY_ID, vec![(SUB1, "File Lister", ALIVE, steps_of(&[notice(4, "2026-03-04T10:05:00Z", "one more thing")]))]), &mut record, after(300.0)));
        assert_eq!("task_started", s(&single(again), "subtype"));
        assert_eq!("scheduled", record.agent_status);
    }

    #[test]
    fn a_subagent_that_ends_with_nothing_said_by_anyone_stops_being_waited_on() {
        let (mut chat, mut record, _) = delegated("File Lister", true);
        assert_eq!("idle", record.agent_status);
        chat.outside(
            news(AGY_ID, vec![(SUB1, "File Lister", ALIVE, steps_of(&[planned(1, "2026-03-04T10:00:02Z", "", "", &[("run_command", "CommandLine", "\"build\"")])]))]),
            &mut record,
            after(10.0),
        );
        assert_eq!("scheduled", record.agent_status);

        let stopped_effects = chat.outside(news(AGY_ID, vec![(SUB1, "File Lister", "SUBAGENT_STATE_KILLED", Vec::new())]), &mut record, after(40.0));
        let killed = single(kept(&stopped_effects));
        assert_eq!(("task_notification", "stopped"), (s(&killed, "subtype").as_str(), s(&killed, "status").as_str()));
        assert!(passed(&stopped_effects).is_empty());
        assert_eq!("idle", record.agent_status);

        let (mut quiet, mut waiting, _) = delegated("File Lister", true);
        quiet.outside(
            news(AGY_ID, vec![(SUB1, "File Lister", ALIVE, steps_of(&[planned(1, "2026-03-04T10:00:02Z", "", "", &[("run_command", "CommandLine", "\"build\"")])]))]),
            &mut waiting,
            after(10.0),
        );
        quiet.tick(&mut waiting, after((10 + 29 * 60) as f64));
        assert_eq!("scheduled", waiting.agent_status);
        quiet.tick(&mut waiting, after((10 + 30 * 60) as f64));
        assert_eq!("idle", waiting.agent_status);
    }

    #[test]
    fn each_subagent_goes_under_the_call_that_started_it_by_order_and_by_role() {
        let (mut chat, mut record, _) = open("Agy");
        prompt(&mut chat, &mut record, "two helpers");
        chat.from_cli(&j(&update(AGY_ID, &spawning("call_a", "in_progress", "Reader", false))), &mut record, after(1.0));
        chat.from_cli(&j(&update(AGY_ID, &spawning("call_a", "completed", "Reader", true))), &mut record, after(1.0));
        chat.from_cli(&j(&update(AGY_ID, &spawning("call_b", "in_progress", "Writer", false))), &mut record, after(2.0));
        chat.from_cli(&j(&update(AGY_ID, &spawning("call_c", "in_progress", "Reader", false))), &mut record, after(3.0));
        let first = single(kept(&chat.outside(news(AGY_ID, vec![(SUB2, "Writer", ALIVE, Vec::new())]), &mut record, after(4.0))));
        assert_eq!(("call_b", SUB2), (s(&first, "tool_use_id").as_str(), s(&first, "task_id").as_str()));
        const SUB3: &str = "cccccccc-dddd-4eee-8fff-000000000000";
        let readers = kept(&chat.outside(news(AGY_ID, vec![(SUB1, "Reader", ALIVE, Vec::new()), (SUB3, "Reader", ALIVE, Vec::new())]), &mut record, after(5.0)));
        assert_eq!(
            vec![("call_a".to_string(), SUB1.to_string()), ("call_c".to_string(), SUB3.to_string())],
            readers.iter().map(|x| (s(x, "tool_use_id"), s(x, "task_id"))).collect::<Vec<_>>()
        );
        assert!(kept(&chat.outside(news(AGY_ID, vec![(SUB1, "Reader", ALIVE, Vec::new())]), &mut record, after(6.0))).is_empty());
        assert_eq!("Agent", s(&block(&single(kept(&chat.from_cli(&j(&update(AGY_ID, &spawning("call_d", "in_progress", "Writer", false))), &mut record, after(7.0))))), "name"));
    }

    #[test]
    fn a_subagents_turn_ends_only_with_words_and_no_call() {
        let (mut chat, mut record, turn) = delegated("File Lister", false);
        let lines = kept(&chat.outside(
            news(
                AGY_ID,
                vec![(
                    SUB1,
                    "File Lister",
                    ALIVE,
                    steps_of(&[planned(1, "2026-03-04T10:00:02Z", "First I will write the note.", "", &[("write_file", "Path", "\"C:\\\\x\\\\note.txt\"")])]),
                )],
            ),
            &mut record,
            after(6.0),
        ));
        assert_eq!(vec![some("task_started"), None, None, some("task_progress")], lines.iter().map(sub).collect::<Vec<_>>());
        let next = kept(&chat.outside(
            news(
                AGY_ID,
                vec![(
                    SUB1,
                    "File Lister",
                    ALIVE,
                    steps_of(&[
                        outcome(2, "2026-03-04T10:00:03Z", "Created At: then\nCommand: whatever\nCommand output:\nwritten", "DONE"),
                        planned(3, "2026-03-04T10:00:04Z", "", "What next?", &[]),
                    ]),
                )],
            ),
            &mut record,
            after(6.0),
        ));
        assert_eq!(vec![None, some("task_progress")], next.iter().map(sub).collect::<Vec<_>>());
        assert_eq!(
            ("First I will write the note.", "Edit", r"C:\x\note.txt", "written"),
            (
                said(&lines[1]).as_str(),
                s(&block(&lines[2]), "name").as_str(),
                s(&block(&lines[2])["input"], "file_path").as_str(),
                s(&block(&next[0]), "content").as_str()
            )
        );
        let message = kept(&chat.outside(
            news(AGY_ID, vec![(SUB1, "File Lister", ALIVE, steps_of(&[planned(4, "2026-03-04T10:00:05Z", "", "", &[("send_message", "Message", "\"All written.\"")])]))]),
            &mut record,
            after(7.0),
        ));
        assert_eq!(("Send message", "All written."), (s(&block(&message[0]), "name").as_str(), s(&block(&message[0])["input"], "description").as_str()));

        let over = chat.outside(
            news(
                AGY_ID,
                vec![(SUB1, "File Lister", ALIVE, steps_of(&[outcome(5, "2026-03-04T10:00:06Z", "sent", "DONE"), planned(6, "2026-03-04T10:00:07Z", "Done.", "", &[])]))],
            ),
            &mut record,
            after(8.0),
        );
        assert_eq!("task_notification", s(kept(&over).last().unwrap(), "subtype"));
        assert!(passed(&over).is_empty());
        assert_eq!("busy", record.agent_status);
        chat.from_cli(&j(&response(turn, &stopped("end_turn"))), &mut record, after(9.0));
        assert_eq!("idle", record.agent_status);
        assert!(chat.tick(&mut record, after(60.0)).is_empty());
        assert_eq!("idle", record.agent_status);
    }

    #[test]
    fn a_subagent_waits_for_its_call_to_be_shown_with_all_it_has_done_meanwhile() {
        let (mut chat, mut record, _) = open("Agy");
        prompt(&mut chat, &mut record, "a helper");
        assert!(kept(&chat.from_cli(&j(&update(AGY_ID, &spawning("call_a", "pending", "Reader", false))), &mut record, after(1.0))).is_empty());
        assert!(
            kept(&chat.outside(
                news(AGY_ID, vec![(SUB1, "Reader", ALIVE, steps_of(&[planned(1, "2026-03-04T10:00:02Z", "On it.", "", &[("run_command", "CommandLine", "\"dir\"")])]))]),
                &mut record,
                after(2.0),
            ))
            .is_empty()
        );
        assert!(kept(&chat.outside(news(AGY_ID, vec![(SUB1, "Reader", ALIVE, steps_of(&[outcome(2, "2026-03-04T10:00:03Z", "a.txt", "DONE")]))]), &mut record, after(3.0))).is_empty());
        let shown = kept(&chat.from_cli(&j(&update(AGY_ID, &spawning("call_a", "in_progress", "Reader", true))), &mut record, after(4.0)));
        assert_eq!(vec!["assistant", "system", "assistant", "assistant", "user", "system"], shown.iter().map(ty).collect::<Vec<_>>());
        assert_eq!(
            ("Agent", "task_started", "On it.", "Shell", "a.txt", "task_progress"),
            (
                s(&block(&shown[0]), "name").as_str(),
                s(&shown[1], "subtype").as_str(),
                said(&shown[2]).as_str(),
                s(&block(&shown[3]), "name").as_str(),
                s(&block(&shown[4]), "content").as_str(),
                s(&shown[5], "subtype").as_str()
            )
        );
    }

    #[test]
    fn a_subagent_no_call_of_this_conversation_started_is_never_put_under_one() {
        let (mut chat, mut record, _) = open("Agy");
        prompt(&mut chat, &mut record, "a helper");
        assert!(kept(&chat.outside(news(AGY_ID, vec![(SUB1, "Reader", ALIVE, steps_of(&[planned(1, "2026-03-04T10:00:02Z", "On it.", "", &[])]))]), &mut record, after(1.0))).is_empty());
        let late = kept(&chat.from_cli(&j(&update(AGY_ID, &spawning("call_a", "in_progress", "Reader", false))), &mut record, after(2.0)));
        assert_eq!(vec!["assistant", "system", "assistant", "system"], late.iter().map(ty).collect::<Vec<_>>());
        assert_eq!(
            ("tool_use".to_string(), "task_started".to_string(), some("call_a"), "task_notification".to_string()),
            (s(&block(&late[0]), "type"), s(&late[1], "subtype"), parent(&late[2]), s(&late[3], "subtype"))
        );

        let (mut other, mut other_record, _) = delegated("File Lister", true);
        assert!(
            kept(&other.outside(
                news(AGY_ID, vec![(SUB1, "Somebody Else", ALIVE, steps_of(&[planned(1, "2026-03-04T10:00:02Z", "Hello.", "", &[])]))]),
                &mut other_record,
                after(10.0),
            ))
            .is_empty()
        );
        assert_eq!("idle", other_record.agent_status);
        assert!(other.outside(news(AGY_OTHER, vec![(SUB1, "File Lister", ALIVE, Vec::new())]), &mut other_record, after(11.0)).is_empty());
        let (mut moved, mut moved_record, _) = open("Agy");
        let load = single(sent(&moved.resume("r1", AGY_OTHER, "viewer-a")));
        moved.from_cli(&j(&update(AGY_OTHER, &spawning("call_old", "completed", "File Lister", false))), &mut moved_record, after(1.0));
        moved.from_cli(&j(&response(id(&load), &agy_loaded())), &mut moved_record, after(2.0));
        assert!(kept(&moved.outside(news(AGY_OTHER, vec![(SUB1, "File Lister", ALIVE, Vec::new())]), &mut moved_record, after(3.0))).is_empty());
        assert_eq!("idle", moved_record.agent_status);
    }

    #[test]
    fn moving_to_another_conversation_leaves_the_last_ones_subagents_behind() {
        let (mut chat, mut record, _) = delegated("File Lister", true);
        chat.outside(news(AGY_ID, vec![(SUB1, "File Lister", ALIVE, Vec::new())]), &mut record, after(10.0));
        assert_eq!("scheduled", record.agent_status);
        let load = single(sent(&chat.resume("r1", AGY_OTHER, "viewer-a")));
        chat.from_cli(&j(&response(id(&load), &agy_loaded())), &mut record, after(12.0));
        assert_eq!("idle", record.agent_status);
        assert!(chat.outside(news(AGY_OTHER, vec![(SUB1, "File Lister", ALIVE, steps_of(&[planned(1, "2026-03-04T10:00:02Z", "Still here.", "", &[])]))]), &mut record, after(13.0)).is_empty());
        chat.tick(&mut record, after(14.0));
        assert_eq!("idle", record.agent_status);
    }

    fn reopen_with_subagents(from: &FakeDisk, role: &str, calls: usize) -> Vec<Value> {
        let mut chat = AcpChat::new("Agy", CWD, "", "", "", "").with_disk(Box::new(from.clone()));
        let mut record = HostRecord::default();
        let hello = single(sent(&chat.start()));
        let create = single(sent(&chat.from_cli(&j(&response(id(&hello), AGY_INIT)), &mut record, t0())));
        chat.from_cli(&j(&response(id(&create), &agy_new())), &mut record, t0());
        let load = single(sent(&chat.resume("r1", AGY_OTHER, "viewer-a")));
        chat.from_cli(&j(&update(AGY_OTHER, &chunk("user_message_chunk", "have a subagent list the files"))), &mut record, t0());
        for i in 1..=calls {
            chat.from_cli(&j(&update(AGY_OTHER, &spawning(&format!("call_old{i}"), "completed", role, false))), &mut record, t0());
        }
        chat.from_cli(&j(&update(AGY_OTHER, &chunk("agent_message_chunk", "It found one file."))), &mut record, t0());
        let lines: Vec<Value> = seeded(&chat.from_cli(&j(&response(id(&load), &agy_loaded())), &mut record, t0())).lines.iter().map(|x| l(x)).collect();
        assert_eq!("idle", record.agent_status);
        lines
    }

    #[test]
    fn a_reopened_conversation_shows_what_its_subagents_did_and_none_of_them_as_at_work() {
        let disk = FakeDisk::default();
        disk.helpers(AGY_OTHER, vec![AgySubagent { id: SUB1.into(), role: "File Lister".into(), type_name: "self".into(), state: ALIVE.into(), spawn_step: 2 }]);
        disk.keep(
            SUB1,
            steps_of(&[
                notice(0, "2026-03-04T10:00:00Z", "your task"),
                planned(1, "2026-03-04T10:00:02Z", "", "", &[("run_command", "CommandLine", "\"dir /b\"")]),
                outcome(2, "2026-03-04T10:00:09Z", "a.txt", "DONE"),
                planned(3, "2026-03-04T10:00:12Z", "One file.", "", &[]),
            ]),
        );

        let lines = reopen_with_subagents(&disk, "File Lister", 1);
        assert_eq!(
            vec!["user", "assistant", "user", "system", "assistant", "user", "assistant", "system", "system", "assistant"],
            lines.iter().map(ty).collect::<Vec<_>>()
        );
        for x in &lines {
            assert!(x["history"].as_bool().unwrap());
        }
        assert_eq!(
            ("task_started", "call_old1", "File Lister"),
            (s(&lines[3], "subtype").as_str(), s(&lines[3], "tool_use_id").as_str(), s(&lines[3], "description").as_str())
        );
        assert_eq!(
            (some("call_old1"), "Shell".to_string(), some("2026-03-04T10:00:02.000Z")),
            (parent(&lines[4]), s(&block(&lines[4]), "name"), when(&lines[4]))
        );
        assert_eq!((some("call_old1"), "a.txt".to_string()), (parent(&lines[5]), s(&block(&lines[5]), "content")));
        assert_eq!((some("call_old1"), "One file.".to_string()), (parent(&lines[6]), said(&lines[6])));
        assert_eq!(("task_progress", 1i64), (s(&lines[7], "subtype").as_str(), lines[7]["usage"]["tool_uses"].as_i64().unwrap()));
        assert_eq!(("task_notification", "completed"), (s(&lines[8], "subtype").as_str(), s(&lines[8], "status").as_str()));
        assert_eq!("It found one file.", said(&lines[9]));

        let first_two: Vec<AgyStep> = disk.0.lock().unwrap().kept[SUB1].iter().take(2).cloned().collect();
        disk.keep(SUB1, first_two);
        let cut = reopen_with_subagents(&disk, "File Lister", 1);
        let before_last = &cut[cut.len() - 2];
        assert_eq!(("task_notification", "stopped"), (s(before_last, "subtype").as_str(), s(before_last, "status").as_str()));

        assert_eq!(vec!["user", "assistant", "user", "assistant", "user", "assistant"], reopen_with_subagents(&disk, "File Lister", 2).iter().map(ty).collect::<Vec<_>>());
        assert_eq!(vec!["user", "assistant", "user", "assistant"], reopen_with_subagents(&disk, "Somebody Else", 1).iter().map(ty).collect::<Vec<_>>());
        assert_eq!(vec!["user", "assistant", "user", "assistant"], reopen_with_subagents(&FakeDisk::default(), "File Lister", 1).iter().map(ty).collect::<Vec<_>>());
        let plain = FakeDisk::default();
        plain.helpers(AGY_OTHER, vec![AgySubagent { id: SUB1.into(), role: String::new(), type_name: "self".into(), state: ALIVE.into(), spawn_step: 2 }]);
        plain.keep(SUB1, disk.0.lock().unwrap().kept[SUB1].clone());
        assert!(reopen_with_subagents(&plain, "File Lister", 1).iter().any(|x| ty(x) == "system" && s(x, "subtype") == "task_started"));
        disk.0.lock().unwrap().helpers.get_mut(AGY_OTHER).unwrap().push(AgySubagent { id: SUB2.into(), role: "File Lister".into(), type_name: "self".into(), state: ALIVE.into(), spawn_step: 5 });
        assert_eq!(vec!["user", "assistant", "user", "assistant"], reopen_with_subagents(&disk, "File Lister", 1).iter().map(ty).collect::<Vec<_>>());
    }
}

#[cfg(test)]
mod tests_part_c {
    use super::tests::*;
    use super::*;
    use crate::agy_disk::AgySubagent;
    use crate::agy_disk::tests::{asked, calling, outcome, planned};
    use base64::Engine;
    use chrono::TimeZone;
    use std::collections::HashSet;

    const AGY_RUN: &str = r#"{"sessionUpdate":"tool_call","toolCallId":"call_1797129992166531750","name":"run_command","args":{"CommandLine":"echo acp-lab-one","WaitMsBeforeAsync":5000,"toolSummary":"Echo acp-lab-one"},"status":"in_progress","kind":"execute","title":"echo acp-lab-one","rawInput":{"CommandLine":"echo acp-lab-one","WaitMsBeforeAsync":5000,"toolSummary":"Echo acp-lab-one"}}"#;
    const AGY_RUN_DONE: &str = r#"{"sessionUpdate":"tool_call_update","toolCallId":"call_1797129992166531750","name":"run_command","args":{"CommandLine":"echo acp-lab-one","WaitMsBeforeAsync":5000,"toolSummary":"Echo acp-lab-one"},"status":"completed","kind":"execute","title":"echo acp-lab-one","rawInput":{"CommandLine":"echo acp-lab-one","WaitMsBeforeAsync":5000,"toolSummary":"Echo acp-lab-one"},"rawOutput":{"output":"Created At: 2026-11-13T07:27:48-06:00\nCompleted At: 2026-11-13T07:27:48-06:00\nCommand exited with code 0.\n\nCommand output:\nacp-lab-one\r\n","exit_code":0},"content":[{"type":"content","content":{"type":"text","text":"Created At: 2026-11-13T07:27:48-06:00\nCompleted At: 2026-11-13T07:27:48-06:00\nCommand exited with code 0.\n\nCommand output:\nacp-lab-one\r\n"}}]}"#;
    const AGY_ASK: &str = r#"{"jsonrpc":"2.0","method":"session/request_permission","params":{"sessionId":"@SID@","toolCall":{"sessionUpdate":"tool_call","toolCallId":"call_1797129992166531750","name":"run_command","args":{"CommandLine":"echo acp-lab-one","WaitMsBeforeAsync":5000,"toolSummary":"Echo acp-lab-one"},"status":"pending","kind":"execute","title":"echo acp-lab-one","rawInput":{"CommandLine":"echo acp-lab-one","WaitMsBeforeAsync":5000,"toolSummary":"Echo acp-lab-one"}},"options":[{"optionId":"allow","name":"Allow","kind":"allow_once"},{"optionId":"deny","name":"Deny","kind":"reject_once"}]},"id":"@ID@"}"#;

    fn agy_asking(id: &str) -> String {
        AGY_ASK.replace("@SID@", AGY_ID).replace("@ID@", id)
    }

    /// `GetProperty(name)`: the property must be there.
    fn get(e: &Value, name: &str) -> Value {
        e.get(name).cloned().unwrap_or_else(|| panic!("no {name} in {e}"))
    }

    /// `GetProperty(name).GetBoolean()`.
    fn flag(e: &Value, name: &str) -> bool {
        get(e, name).as_bool().unwrap_or_else(|| panic!("{name} is not a boolean in {e}"))
    }

    /// `page.GetProperty("lines").EnumerateArray().ToList()`.
    fn lines_of(page: &Value) -> Vec<Value> {
        get(page, "lines").as_array().unwrap_or_else(|| panic!("lines is not an array in {page}")).clone()
    }

    fn shown_of(seed: &ChatSeed) -> Vec<Value> {
        seed.lines.iter().map(|b| l(b)).collect()
    }

    /// `l => Sub(l) ?? Type(l)`.
    fn sub_or_type(line: &Value) -> String {
        sub(line).unwrap_or_else(|| ty(line))
    }

    fn somes(names: &[&str]) -> Vec<Option<String>> {
        names.iter().map(|n| Some(n.to_string())).collect()
    }

    fn utc(y: i32, mo: u32, d: u32, h: u32, mi: u32, se: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(y, mo, d, h, mi, se).unwrap()
    }

    fn subagent(id: &str, role: &str, state: &str, spawn_step: i32) -> AgySubagent {
        AgySubagent { id: id.into(), role: role.into(), type_name: "self".into(), state: state.into(), spawn_step }
    }

    /// A chat built with `new AcpChat(...)` and taken through `initialize` and `session/new` the way the C# tests in this part spell it.
    fn opened_by_hand(mut chat: AcpChat) -> (AcpChat, HostRecord) {
        let mut record = HostRecord::default();
        let hello = single(sent(&chat.start()));
        let create = single(sent(&chat.from_cli(&j(&response(id(&hello), AGY_INIT)), &mut record, t0())));
        chat.from_cli(&j(&response(id(&create), &agy_new())), &mut record, t0());
        (chat, record)
    }

    // ---- pages, calls and subagents at the edges ----

    #[test]
    fn a_page_begins_at_a_message_of_the_conversation_and_holds_the_call_of_every_subagent_line_in_it() {
        let (mut chat, mut record, _) = delegated("File Lister", true);
        let mut steps = Vec::new();
        for i in 0..260 {
            steps.push(planned(2 * i + 1, "2026-03-04T10:00:02Z", "", "", &[("run_command", "CommandLine", format!("\"step {i}\"").as_str())]));
            steps.push(outcome(2 * i + 2, "2026-03-04T10:00:03Z", "ok", "DONE"));
        }
        chat.outside(news(AGY_ID, vec![(SUB1, "File Lister", ALIVE, steps_of(&steps))]), &mut record, after(20.0));
        chat.from_cli(&j(&update(AGY_ID, &chunk_of("agent_message_chunk", "It ran them all.", ""))), &mut record, after(30.0));
        let said_line = single(kept(&chat.tick(&mut record, after(33.0))));

        let page = earlier(&mut chat, &s(&said_line, "uuid"));
        let lines = lines_of(&page);
        assert!(lines.len() > PAGE_LINES, "the subagent's lines are more than a page");
        assert!(top(&lines[0]));
        assert_eq!(("call_sp1".to_string(), "Agent".to_string()), (s(&lines[0], "uuid"), s(&block(&lines[0]), "name")));
        for line in lines.iter().filter(|l| ty(l) != "system" && under(l).is_some()) {
            assert_eq!(Some("call_sp1".to_string()), under(line));
        }
        assert_eq!(520, lines.iter().filter(|l| under(l).as_deref() == Some("call_sp1")).count());
        let first = earlier(&mut chat, &s(&lines[0], "uuid"));
        assert!(get(&first, "next").is_null());
        assert_eq!("have a subagent list the files", said(lines_of(&first).iter().find(|l| ty(l) == "user").unwrap()));
    }

    #[test]
    fn a_page_of_subagent_lines_whose_call_is_no_longer_kept_reaches_back_to_the_start_and_ends_there() {
        let (mut chat, mut record, _) = delegated("File Lister", true);
        chat.log_most = 40_000;
        let mut steps = Vec::new();
        for i in 0..300 {
            steps.push(planned(2 * i + 1, "2026-03-04T10:00:02Z", "", "", &[("run_command", "CommandLine", format!("\"step {i}\"").as_str())]));
            steps.push(outcome(2 * i + 2, "2026-03-04T10:00:03Z", "ok", "DONE"));
        }
        chat.outside(news(AGY_ID, vec![(SUB1, "File Lister", ALIVE, steps_of(&steps))]), &mut record, after(20.0));
        chat.log_most = 64 * 1024 * 1024;
        for i in 300..520 {
            let pair = [
                planned(2 * i + 1, "2026-03-04T10:00:02Z", "", "", &[("run_command", "CommandLine", format!("\"step {i}\"").as_str())]),
                outcome(2 * i + 2, "2026-03-04T10:00:03Z", "ok", "DONE"),
            ];
            chat.outside(news(AGY_ID, vec![(SUB1, "File Lister", ALIVE, steps_of(&pair))]), &mut record, after(21.0));
        }
        chat.from_cli(&j(&update(AGY_ID, &chunk_of("agent_message_chunk", "It ran them all.", ""))), &mut record, after(30.0));
        let said_line = single(kept(&chat.tick(&mut record, after(33.0))));

        let page = earlier(&mut chat, &s(&said_line, "uuid"));
        let lines = lines_of(&page);
        assert!(!lines.iter().any(|l| ty(l) == "assistant" && under(l).is_none()));
        assert!(lines.len() > PAGE_LINES);
        assert!(get(&page, "next").is_null());
    }

    #[test]
    fn a_reopened_conversation_never_begins_in_the_middle_of_what_a_subagent_did() {
        let disk = FakeDisk::default();
        disk.helpers(AGY_OTHER, vec![subagent(SUB1, "File Lister", ALIVE, 2)]);
        let mut steps = Vec::new();
        for i in 0..30 {
            steps.push(planned(2 * i + 1, "2026-03-04T10:00:02Z", "", "", &[("run_command", "CommandLine", format!("\"step {i}\"").as_str())]));
            steps.push(outcome(2 * i + 2, "2026-03-04T10:00:03Z", "ok", "DONE"));
        }
        disk.keep(SUB1, steps_of(&steps));

        let (mut chat, mut record) = opened_by_hand(AcpChat::new("Agy", CWD, "", "", "", "").with_budget(3_000).with_disk(Box::new(disk.clone())));
        let load = single(sent(&chat.resume("r1", AGY_OTHER, "viewer-a")));
        chat.from_cli(&j(&update(AGY_OTHER, &chunk_of("user_message_chunk", "have a subagent list the files", ""))), &mut record, t0());
        chat.from_cli(&j(&update(AGY_OTHER, &spawning("call_old", "completed", "File Lister", false))), &mut record, t0());
        chat.from_cli(&j(&update(AGY_OTHER, &chunk_of("agent_message_chunk", "It ran them all.", ""))), &mut record, t0());
        let seed = seeded(&chat.from_cli(&j(&response(id(&load), &agy_loaded())), &mut record, t0()));
        let shown = shown_of(&seed);
        assert!(seed.earlier);
        assert!(top(&shown[0]), "what is shown begins at a message of the conversation itself");
        assert_eq!("It ran them all.", said(shown.last().unwrap()));

        let page = lines_of(&earlier(&mut chat, &s(&shown[0], "uuid")));
        assert_eq!("call_old", s(page.iter().find(|l| ty(l) == "assistant").unwrap(), "uuid"));
        assert_eq!(60, page.iter().filter(|l| ty(l) != "system" && under(l).as_deref() == Some("call_old")).count());
    }

    #[test]
    fn a_call_that_started_no_subagent_is_not_given_the_next_ones() {
        let (mut chat, mut record, _) = open("Agy");
        prompt(&mut chat, &mut record, "a helper");
        chat.from_cli(&j(&update(AGY_ID, &spawning("call_a", "in_progress", "Reader", false))), &mut record, after(1.0));
        chat.from_cli(&j(&update(AGY_ID, &spawning("call_a", "failed", "Reader", true))), &mut record, after(2.0));
        chat.from_cli(&j(&update(AGY_ID, &spawning("call_b", "in_progress", "Reader", false))), &mut record, after(3.0));
        assert_eq!("call_b", s(&single(kept(&chat.outside(news(AGY_ID, vec![(SUB1, "Reader", ALIVE, Vec::new())]), &mut record, after(4.0)))), "tool_use_id"));

        let (mut late, mut late_record, _) = open("Agy");
        prompt(&mut late, &mut late_record, "a helper");
        late.from_cli(&j(&update(AGY_ID, &spawning("call_a", "in_progress", "Reader", false))), &mut late_record, after(1.0));
        late.from_cli(&j(&update(AGY_ID, &spawning("call_a", "completed", "Reader", true))), &mut late_record, after(2.0));
        late.from_cli(&j(&update(AGY_ID, &spawning("call_b", "in_progress", "Reader", false))), &mut late_record, after(200.0));
        assert_eq!("call_b", s(&single(kept(&late.outside(news(AGY_ID, vec![(SUB1, "Reader", ALIVE, Vec::new())]), &mut late_record, after(201.0)))), "tool_use_id"));
    }

    #[test]
    fn a_subagent_that_was_there_long_before_a_call_was_not_started_by_it() {
        let (mut chat, mut record, _) = open("Agy");
        prompt(&mut chat, &mut record, "a helper");
        assert!(kept(&chat.outside(news(AGY_ID, vec![(SUB1, "Reader", ALIVE, steps_of(&[planned(1, "2026-03-04T10:00:02Z", "Hello.", "", &[])]))]), &mut record, after(10.0))).is_empty());
        assert!(kept(&chat.outside(news(AGY_ID, vec![(SUB1, "Reader", ALIVE, steps_of(&[planned(2, "2026-03-04T10:02:00Z", "Still nobody's.", "", &[])]))]), &mut record, after(150.0))).is_empty());
        assert_eq!("Agent", s(&block(&single(kept(&chat.from_cli(&j(&update(AGY_ID, &spawning("call_a", "in_progress", "", false))), &mut record, after(200.0))))), "name"));
        assert!(kept(&chat.outside(news(AGY_ID, vec![(SUB1, "Reader", ALIVE, steps_of(&[planned(3, "2026-03-04T10:03:00Z", "Still here.", "", &[])]))]), &mut record, after(201.0))).is_empty());
        let own = single(kept(&chat.outside(news(AGY_ID, vec![(SUB2, "", ALIVE, Vec::new())]), &mut record, after(202.0))));
        assert_eq!(("task_started".to_string(), "call_a".to_string(), SUB2.to_string()), (s(&own, "subtype"), s(&own, "tool_use_id"), s(&own, "task_id")));
    }

    #[test]
    fn a_move_that_fails_leaves_the_open_conversation_its_subagents_and_its_timers() {
        let (mut chat, mut record, _) = delegated("File Lister", true);
        chat.outside(news(AGY_ID, vec![(SUB1, "File Lister", ALIVE, Vec::new())]), &mut record, after(10.0));
        assert_eq!("scheduled", record.agent_status);
        let load = single(sent(&chat.resume("r1", AGY_OTHER, "viewer-a")));
        let during = kept(&chat.outside(
            news(AGY_ID, vec![(SUB1, "File Lister", ALIVE, steps_of(&[planned(1, "2026-03-04T10:00:02Z", "", "", &[("run_command", "CommandLine", "\"dir\"")])]))]),
            &mut record,
            after(11.0),
        ));
        assert_eq!(Some("call_sp1".to_string()), under(&during[0]));
        let refused = chat.from_cli(&j(&failure(id(&load), "no such conversation")), &mut record, after(12.0));
        assert!(refused.iter().any(|e| e.kind == ChatEffectKind::Reply));
        chat.tick(&mut record, after(13.0));
        assert_eq!("scheduled", record.agent_status);
        let later = kept(&chat.outside(news(AGY_ID, vec![(SUB1, "File Lister", ALIVE, steps_of(&[outcome(2, "2026-03-04T10:00:09Z", "a.txt", "DONE")]))]), &mut record, after(14.0)));
        assert_eq!((Some("call_sp1".to_string()), "a.txt".to_string()), (under(&later[0]), s(&block(&later[0]), "content")));

        let (mut timed, mut timed_record, _) = open("Agy");
        let turn = prompt(&mut timed, &mut timed_record, "in a minute, say it");
        timed.from_cli(&j(&update(AGY_ID, &schedule("call_s1", "in_progress", false))), &mut timed_record, after(3.0));
        timed.from_cli(&j(&response(id(&turn), &stopped("end_turn"))), &mut timed_record, after(6.0));
        assert_eq!("scheduled", timed_record.agent_status);
        let moving = single(sent(&timed.resume("r1", AGY_OTHER, "viewer-a")));
        timed.from_cli(&j(&update(AGY_OTHER, &schedule("call_other", "in_progress", false))), &mut timed_record, after(7.0));
        timed.from_cli(&j(&failure(id(&moving), "no such conversation")), &mut timed_record, after(8.0));
        timed.tick(&mut timed_record, after(9.0));
        assert_eq!("scheduled", timed_record.agent_status);
        timed.from_cli(&j(&update(AGY_ID, &schedule("call_s1", "completed", true))), &mut timed_record, after(60.0));
        assert_eq!("busy", timed_record.agent_status);
        assert_eq!("result", ty(&single(kept(&timed.tick(&mut timed_record, after(91.0))))));
        assert_eq!("idle", timed_record.agent_status);
    }

    #[test]
    fn a_timer_of_the_conversation_moved_away_from_is_not_waited_on_in_the_one_moved_to() {
        let (mut chat, mut record, _) = open("Agy");
        let turn = prompt(&mut chat, &mut record, "in a minute, say it");
        chat.from_cli(&j(&update(AGY_ID, &schedule("call_s1", "in_progress", false))), &mut record, after(3.0));
        chat.from_cli(&j(&response(id(&turn), &stopped("end_turn"))), &mut record, after(6.0));
        assert_eq!("scheduled", record.agent_status);
        let load = single(sent(&chat.resume("r1", AGY_OTHER, "viewer-a")));
        chat.from_cli(&j(&response(id(&load), &agy_loaded())), &mut record, after(8.0));
        assert_eq!("idle", record.agent_status);
        chat.tick(&mut record, after(9.0));
        assert_eq!("idle", record.agent_status);
    }

    #[test]
    fn a_message_that_came_to_nothing_is_still_ended_for_the_viewers_that_saw_it_begin() {
        let (mut chat, mut record) = after_a_turn("Agy");
        let begun = passed(&chat.from_cli(&j(&update(AGY_ID, &chunk_of("agent_message_chunk", "\n\n", ""))), &mut record, after(40.0)));
        assert!(begun.iter().any(|l| ty(l) == "stream_event" && s(&get(l, "event"), "type") == "content_block_start"));
        let ended = single(kept(&chat.tick(&mut record, after(43.0))));
        assert_eq!(("assistant".to_string(), "text".to_string(), "\n\n".to_string()), (ty(&ended), s(&block(&ended), "type"), s(&block(&ended), "text")));
        let next = chat.from_cli(&j(&update(AGY_ID, &chunk_of("agent_message_chunk", "The answer.", ""))), &mut record, after(46.0));
        assert!(passed(&next).iter().any(|l| ty(l) == "stream_event" && s(&get(l, "event"), "type") == "content_block_start"));
        assert_eq!("The answer.", said(&single(kept(&chat.tick(&mut record, after(49.0))))));

        let (mut thinking, mut thinker, _) = open("Agy");
        prompt(&mut thinking, &mut thinker, "go");
        thinking.from_cli(&j(&update(AGY_ID, &chunk_of("agent_thought_chunk", " ", ""))), &mut thinker, after(1.0));
        let closed = single(kept(&thinking.from_cli(&j(&update(AGY_ID, &chunk_of("agent_message_chunk", "Done.", ""))), &mut thinker, after(2.0))));
        assert_eq!(("thinking".to_string(), String::new()), (s(&block(&closed), "type"), s(&block(&closed), "thinking")));
    }

    #[test]
    fn a_blank_message_read_back_from_an_earlier_process_is_left_out() {
        let (mut chat, mut record, _) = open("OpenCode");
        let load = single(sent(&chat.resume("r1", OC_OTHER, "viewer-a")));
        for said_update in [
            chunk_of("user_message_chunk", "first", ""),
            chunk_of("agent_message_chunk", " \n", ""),
            chunk_of("agent_thought_chunk", "  ", ""),
            chunk_of("user_message_chunk", "second", ""),
            chunk_of("agent_message_chunk", "an answer", ""),
        ] {
            chat.from_cli(&j(&update(OC_OTHER, &said_update)), &mut record, t0());
        }
        let lines = shown_of(&seeded(&chat.from_cli(&j(&response(id(&load), &oc_config())), &mut record, t0())));
        assert_eq!(vec!["first", "second", "an answer"], lines.iter().map(said).collect::<Vec<_>>());
    }

    #[test]
    fn a_replay_that_goes_on_after_the_agent_said_the_conversation_was_open_is_still_the_past() {
        let disk = FakeDisk::default();
        disk.keep(
            AGY_OTHER,
            steps_of(&[
                asked(0, "2026-03-04T10:00:05Z", "question 1"),
                planned(1, "2026-03-04T10:00:07Z", "answer 1", "", &[]),
                asked(2, "2026-03-04T18:30:00Z", "question 2"),
                planned(3, "2026-03-04T18:30:09Z", "answer 2", "", &[("run_command", "CommandLine", "\"dir\"")]),
            ]),
        );
        let (mut chat, mut record) = opened_by_hand(AcpChat::new("Agy", CWD, "", "", "", "").with_disk(Box::new(disk.clone())));
        let load = single(sent(&chat.resume("r1", AGY_OTHER, "viewer-a")));
        chat.from_cli(&j(&update(AGY_OTHER, &chunk_of("user_message_chunk", "question 1", ""))), &mut record, t0());
        chat.from_cli(&j(&update(AGY_OTHER, &chunk_of("agent_message_chunk", "answer 1", ""))), &mut record, t0());
        let opened = chat.from_cli(&j(&response(id(&load), &agy_loaded())), &mut record, t0());
        assert_eq!(vec!["question 1", "answer 1"], shown_of(&seeded(&opened)).iter().map(said).collect::<Vec<_>>());

        let mut more = Vec::new();
        more.extend(chat.from_cli(&j(&update(AGY_OTHER, &chunk_of("user_message_chunk", "question 2", ""))), &mut record, after(0.1)));
        more.extend(chat.from_cli(&j(&update(AGY_OTHER, &chunk_of("agent_message_chunk", "answer 2", ""))), &mut record, after(0.2)));
        more.extend(chat.from_cli(&j(&update(AGY_OTHER, AGY_RUN)), &mut record, after(0.3)));
        more.extend(chat.from_cli(&j(&update(AGY_OTHER, r#"{"sessionUpdate":"usage_update","used":4321,"size":1048576}"#)), &mut record, after(0.3)));
        assert!(more.is_empty());
        assert_eq!("idle", record.agent_status);
        assert!(chat.from_viewer(&j(&user_says("and now?")), &mut record, after(0.4)).is_empty());
        assert!(chat.tick(&mut record, after(0.9)).is_empty());
        assert!(chat.from_cli(&j(&update(AGY_OTHER, &chunk_of("agent_message_chunk", "the last of it", ""))), &mut record, after(0.95)).is_empty());
        assert!(chat.tick(&mut record, after(1.5)).is_empty());

        let ended = chat.tick(&mut record, after(2.0));
        let mut kept_lines = kept(&ended);
        assert_eq!(("the last of it".to_string(), true), (said(&kept_lines[3]), flag(&kept_lines[3], "history")));
        kept_lines.remove(3);
        assert_eq!(vec!["user", "assistant", "assistant", "user"], kept_lines.iter().take(4).map(ty).collect::<Vec<_>>());
        assert_eq!(
            ("question 2".to_string(), "answer 2".to_string(), "Shell".to_string()),
            (said(&kept_lines[0]), said(&kept_lines[1]), s(&block(&kept_lines[2]), "name"))
        );
        for line in kept_lines.iter().take(3) {
            assert!(flag(line, "history"));
        }
        assert_eq!(
            vec![Some("2026-03-04T18:30:00.000Z".to_string()), Some("2026-03-04T18:30:09.000Z".to_string()), None],
            kept_lines.iter().take(3).map(when).collect::<Vec<_>>()
        );
        assert!(passed(&ended).iter().filter(|l| ty(l) == "stream_event").count() == 0);
        assert_eq!("and now?", said(&kept_lines[3]));
        assert_eq!("session/prompt", method(&single(sent(&ended))));
        assert_eq!((4321_i64, "busy".to_string()), (record.context_tokens, record.agent_status.clone()));
        assert!(passed(&chat.from_cli(&j(&update(AGY_OTHER, &chunk_of("agent_message_chunk", "Now this.", ""))), &mut record, after(3.0))).iter().any(|l| ty(l) == "stream_event"));
        assert_eq!(
            vec!["question 1", "answer 1", "question 2", "answer 2"],
            lines_of(&earlier(&mut chat, &s(&kept_lines[3], "uuid")))
                .iter()
                .filter(|l| ty(l) != "assistant" || s(&block(l), "type") == "text")
                .take(4)
                .map(said)
                .collect::<Vec<_>>()
        );
    }

    // ---- work that goes on with nothing said: commands in the background, and long silences ----

    #[test]
    fn a_turn_that_ends_with_commands_still_running_is_waiting_on_them_and_goes_on_when_each_reports() {
        let (mut chat, mut record, _) = open("Agy");
        let turn = prompt(&mut chat, &mut record, "run the three reviewers");
        chat.from_cli(&j(&update(AGY_ID, &running("call_a", "in_progress", false))), &mut record, after(1.0));
        chat.from_cli(&j(&update(AGY_ID, &running("call_b", "in_progress", false))), &mut record, after(2.0));
        chat.from_cli(&j(&update(AGY_ID, &chunk_of("agent_message_chunk", "I will wait for both.", ""))), &mut record, after(3.0));
        let ended = kept(&chat.from_cli(&j(&response(id(&turn), &stopped("end_turn"))), &mut record, after(4.0)));
        assert_eq!(vec!["call_a", "call_b"], still_running(&single_where(ended, |l| ty(l) == "result")));
        assert_eq!(("scheduled".to_string(), "Stop".to_string()), (record.agent_status.clone(), record.last_event.clone()));
        assert!(chat.tick(&mut record, after(100.0)).is_empty());
        assert_eq!("scheduled", record.agent_status);

        let back = chat.from_cli(&j(&update(AGY_ID, &running("call_a", "completed", true))), &mut record, after(130.0));
        assert_eq!("busy", record.agent_status);
        assert!(passed(&back).iter().any(|l| ty(l) == "system" && s(l, "subtype") == "init"));
        chat.from_cli(&j(&update(AGY_ID, &chunk_of("agent_message_chunk", "The first is done.", ""))), &mut record, after(140.0));
        assert_eq!("The first is done.", said(&single(kept(&chat.tick(&mut record, after(142.0))))));
        let paused = single(kept(&chat.tick(&mut record, after(171.0))));
        assert_eq!(("result".to_string(), "call_b".to_string()), (ty(&paused), single(still_running(&paused))));
        assert_eq!("scheduled", record.agent_status);

        chat.from_cli(&j(&update(AGY_ID, &running("call_b", "completed", true))), &mut record, after(300.0));
        assert_eq!("busy", record.agent_status);
        chat.from_cli(&j(&update(AGY_ID, &chunk_of("agent_message_chunk", "Both are done.", ""))), &mut record, after(305.0));
        chat.tick(&mut record, after(307.0));
        let done = single(kept(&chat.tick(&mut record, after(336.0))));
        assert!(still_running(&done).is_empty());
        assert_eq!("idle", record.agent_status);
    }

    #[test]
    fn work_that_goes_silent_after_a_call_is_still_work_until_the_agent_has_spoken() {
        let (mut chat, mut record) = after_a_turn("Agy");
        chat.from_cli(&j(&update(AGY_ID, &chunk_of("agent_message_chunk", "One more thing.", ""))), &mut record, after(40.0));
        chat.from_cli(&j(&update(AGY_ID, AGY_RUN)), &mut record, after(41.0));
        chat.from_cli(&j(&update(AGY_ID, AGY_RUN_DONE)), &mut record, after(43.0));
        assert_eq!("busy", record.agent_status);
        for later in [75.0, 200.0, 366.0, 600.0] {
            assert!(!kept(&chat.tick(&mut record, after(later))).iter().any(|l| ty(l) == "result"));
            assert_eq!("busy", record.agent_status);
        }
        chat.from_cli(&j(&update(AGY_ID, &chunk_of("agent_thought_chunk", "Now the summary.", ""))), &mut record, after(610.0));
        assert!(!kept(&chat.tick(&mut record, after(700.0))).iter().any(|l| ty(l) == "result"));
        chat.from_cli(&j(&update(AGY_ID, &chunk_of("agent_message_chunk", "All done.", ""))), &mut record, after(710.0));
        chat.tick(&mut record, after(712.0));
        assert!(chat.tick(&mut record, after(739.0)).is_empty());
        assert_eq!("result", ty(&single(kept(&chat.tick(&mut record, after(740.0))))));
        assert_eq!("idle", record.agent_status);

        let (mut thinking, mut thinker) = after_a_turn("Agy");
        thinking.from_cli(&j(&update(AGY_ID, &chunk_of("agent_message_chunk", "Let me check one thing.", ""))), &mut thinker, after(40.0));
        thinking.from_cli(&j(&update(AGY_ID, &chunk_of("agent_thought_chunk", "Is the count right?", ""))), &mut thinker, after(41.0));
        assert!(!kept(&thinking.tick(&mut thinker, after(44.0))).iter().any(|l| ty(l) == "result"));
        assert!(thinking.tick(&mut thinker, after(120.0)).is_empty());
        assert_eq!("busy", thinker.agent_status);

        let (mut silent, mut stuck) = after_a_turn("Agy");
        silent.from_cli(&j(&update(AGY_ID, AGY_RUN)), &mut stuck, after(41.0));
        silent.from_cli(&j(&update(AGY_ID, AGY_RUN_DONE)), &mut stuck, after(43.0));
        assert!(silent.tick(&mut stuck, after(43.0 + 599.0)).is_empty());
        assert_eq!("result", ty(&single(kept(&silent.tick(&mut stuck, after(43.0 + 600.0))))));
        assert_eq!("idle", stuck.agent_status);
    }

    #[test]
    fn a_call_that_ends_a_moment_after_its_turn_or_in_a_turn_that_was_stopped_is_not_work_in_the_background() {
        let (mut chat, mut record, _) = open("Agy");
        let turn = prompt(&mut chat, &mut record, "run it");
        chat.from_cli(&j(&update(AGY_ID, &running("call_a", "in_progress", false))), &mut record, after(1.0));
        chat.from_cli(&j(&response(id(&turn), &stopped("end_turn"))), &mut record, after(2.0));
        assert!(passed(&chat.from_cli(&j(&update(AGY_ID, &running("call_a", "completed", true))), &mut record, after(2.5))).is_empty());
        chat.tick(&mut record, after(3.0));
        assert_eq!("idle", record.agent_status);

        let (mut cut_chat, mut cut_record, _) = open("Agy");
        let cut = prompt(&mut cut_chat, &mut cut_record, "run it");
        cut_chat.from_cli(&j(&update(AGY_ID, &running("call_a", "in_progress", false))), &mut cut_record, after(1.0));
        cut_chat.from_viewer(&j(&interrupt("i1")), &mut cut_record, after(2.0));
        let end = kept(&cut_chat.from_cli(&j(&response(id(&cut), &stopped("cancelled"))), &mut cut_record, after(3.0)));
        assert!(still_running(&single_where(end, |l| ty(l) == "result")).is_empty());
        assert_eq!("idle", cut_record.agent_status);
        cut_chat.tick(&mut cut_record, after(10.0));
        assert_eq!("idle", cut_record.agent_status);

        let (mut old, mut old_record, _) = open("Agy");
        let long_turn = prompt(&mut old, &mut old_record, "run it");
        old.from_cli(&j(&update(AGY_ID, &running("call_a", "in_progress", false))), &mut old_record, after(1.0));
        old.from_cli(&j(&response(id(&long_turn), &stopped("end_turn"))), &mut old_record, after(2.0));
        old.tick(&mut old_record, after(7199.0));
        assert_eq!("scheduled", old_record.agent_status);
        old.tick(&mut old_record, after(7202.0));
        assert_eq!("idle", old_record.agent_status);
    }

    #[test]
    fn no_two_lines_of_a_conversation_have_one_id() {
        let (mut chat, mut record) = after_a_turn("OpenCode");
        chat.from_cli(&j(&update(OC_ID, &chunk_of("agent_message_chunk", "One more thing.", "msg_late"))), &mut record, after(40.0));
        let first = single(kept(&chat.tick(&mut record, after(43.0))));
        chat.from_cli(&j(&update(OC_ID, &chunk_of("agent_message_chunk", "And another.", "msg_late"))), &mut record, after(44.0));
        let second = single(kept(&chat.tick(&mut record, after(47.0))));
        assert_eq!(("One more thing.".to_string(), "And another.".to_string()), (said(&first), said(&second)));
        assert_ne!(s(&first, "uuid"), s(&second, "uuid"));
        assert_eq!("One more thing.", said(lines_of(&earlier(&mut chat, &s(&second, "uuid"))).iter().rev().find(|l| ty(l) == "assistant").unwrap()));

        let (mut helped, mut helped_record, _) = delegated("File Lister", true);
        let lines = kept(&helped.outside(
            news(
                AGY_ID,
                vec![(
                    SUB1,
                    "File Lister",
                    ALIVE,
                    steps_of(&[
                        r#"{"type":"PLANNER_RESPONSE","content":"First.","tool_calls":[{"name":"run_command","args":{"CommandLine":"\"dir\""}}]}"#.to_string(),
                        r#"{"type":"GENERIC","content":"ok"}"#.to_string(),
                        r#"{"type":"PLANNER_RESPONSE","content":"Second.","tool_calls":[{"name":"run_command","args":{"CommandLine":"\"dir\""}}]}"#.to_string(),
                    ]),
                )],
            ),
            &mut helped_record,
            after(10.0),
        ));
        let ids: Vec<String> = lines.iter().filter(|l| ty(l) != "system").map(|l| s(l, "uuid")).collect();
        assert_eq!(5, ids.len());
        assert_eq!(ids.len(), ids.iter().collect::<HashSet<_>>().len());
    }

    #[test]
    fn what_a_subagents_call_came_back_with_belongs_to_a_call_of_the_step_before_it() {
        let (mut chat, mut record, _) = delegated("File Lister", true);
        let lines = kept(&chat.outside(
            news(
                AGY_ID,
                vec![(
                    SUB1,
                    "File Lister",
                    ALIVE,
                    steps_of(&[
                        planned(1, "2026-03-04T10:00:02Z", "", "", &[("run_command", "CommandLine", "\"first\"")]),
                        planned(2, "2026-03-04T10:00:03Z", "", "", &[("run_command", "CommandLine", "\"second\"")]),
                        outcome(3, "2026-03-04T10:00:04Z", "from the second", "DONE"),
                    ]),
                )],
            ),
            &mut record,
            after(10.0),
        ));
        let calls: Vec<Value> = lines.iter().filter(|l| ty(l) == "assistant").cloned().collect();
        let result = single_where(lines.clone(), |l| ty(l) == "user");
        assert_eq!(vec!["first", "second"], calls.iter().map(|c| s(&get(&block(c), "input"), "command")).collect::<Vec<_>>());
        assert_eq!(s(&block(&calls[1]), "id"), s(&block(&result), "tool_use_id"));
    }

    #[test]
    fn a_page_with_word_of_a_subagents_task_holds_the_call_it_is_about() {
        let (mut chat, mut record, _) = delegated("File Lister", true);
        chat.outside(news(AGY_ID, vec![(SUB1, "File Lister", ALIVE, Vec::new())]), &mut record, after(10.0));
        for i in 1..=150 {
            let turn = prompt(&mut chat, &mut record, &format!("question {i}"));
            chat.from_cli(&j(&update(AGY_ID, &chunk_of("agent_message_chunk", &format!("answer {i}"), ""))), &mut record, after(20.0));
            chat.from_cli(&j(&response(id(&turn), &stopped("end_turn"))), &mut record, after(20.0));
        }
        chat.outside(news(AGY_ID, vec![(SUB1, "File Lister", "SUBAGENT_STATE_KILLED", Vec::new())]), &mut record, after(30.0));
        let last = prompt(&mut chat, &mut record, "and then?");
        chat.from_cli(&j(&update(AGY_ID, &chunk_of("agent_message_chunk", "That is all.", ""))), &mut record, after(31.0));
        let said_line = kept(&chat.from_cli(&j(&response(id(&last), &stopped("end_turn"))), &mut record, after(32.0)))[0].clone();

        let lines = lines_of(&earlier(&mut chat, &s(&said_line, "uuid")));
        assert!(lines.iter().any(|l| ty(l) == "system" && s(l, "subtype") == "task_notification"));
        assert_eq!("call_sp1", s(&lines[0], "uuid"));
    }

    #[test]
    fn a_swarms_posts_and_roster_become_lines_each_kept_once_and_the_posts_in_order() {
        let (mut chat, mut record) = rested();
        let said_at = utc(2026, 11, 13, 13, 0, 7);
        let docs = worker("docs", "waiting", "", 0, None, "worker");
        let first = kept(&chat.outside(
            swarm_news(
                AGY_ID,
                Some(vec![docs.clone(), worker("parser", "working", "Read lexer.rs", 4, None, "worker")]),
                vec![posted(2, "parser", "on it", None), posted(1, "coordinator", "**Brief**", Some(said_at))],
            ),
            &mut record,
            after(8.0),
        ));
        assert_eq!(somes(&["swarm_roster", "swarm_post", "swarm_post"]), first.iter().map(sub).collect::<Vec<_>>());
        let roster = &first[0];
        assert_eq!("Made-up swarm", s(roster, "title"));
        assert_eq!(
            vec!["name", "role", "state", "activity", "steps", "failed"],
            get(roster, "members")[0].as_object().unwrap().keys().map(String::as_str).collect::<Vec<_>>()
        );
        assert_eq!(
            vec![
                ("docs".to_string(), "worker".to_string(), "waiting".to_string(), String::new(), 0_i64, false),
                ("parser".to_string(), "worker".to_string(), "working".to_string(), "Read lexer.rs".to_string(), 4_i64, false),
            ],
            get(roster, "members")
                .as_array()
                .unwrap()
                .iter()
                .map(|m| (s(m, "name"), s(m, "role"), s(m, "state"), s(m, "activity"), get(m, "steps").as_i64().unwrap(), flag(m, "failed")))
                .collect::<Vec<_>>()
        );
        assert_eq!(
            (1_i64, "coordinator".to_string(), "**Brief**".to_string(), Some("2026-11-13T13:00:07.000Z".to_string())),
            (seq(&first[1]), s(&first[1], "agent"), s(&first[1], "text"), when(&first[1]))
        );
        assert_eq!((2_i64, "on it".to_string(), None::<String>), (seq(&first[2]), s(&first[2], "text"), when(&first[2])));
        assert!(first[1].get("history").is_none());

        assert!(kept(&chat.outside(swarm_news(AGY_ID, None, vec![posted(1, "coordinator", "**Brief**", Some(said_at)), posted(2, "parser", "on it", None)]), &mut record, after(9.0))).is_empty());
        assert_eq!(
            vec![3_i64],
            kept(&chat.outside(swarm_news(AGY_ID, None, vec![posted(2, "parser", "on it", None), posted(3, "coordinator", "@parser next", None)]), &mut record, after(10.0)))
                .iter()
                .map(seq)
                .collect::<Vec<_>>()
        );
        assert!(kept(&chat.outside(swarm_news(AGY_ID, Some(vec![docs.clone(), worker("parser", "working", "Read lexer.rs", 4, Some(after(11.0)), "worker")]), Vec::new()), &mut record, after(11.0))).is_empty());
        let moved = single(kept(&chat.outside(swarm_news(AGY_ID, Some(vec![docs.clone(), worker("parser", "working", "Run the tests", 5, Some(after(12.0)), "worker")]), Vec::new()), &mut record, after(12.0))));
        assert_eq!((Some("swarm_roster".to_string()), "Run the tests".to_string()), (sub(&moved), s(&get(&moved, "members")[1], "activity")));
        assert!(chat.outside(swarm_news(AGY_OTHER, Some(vec![docs.clone()]), vec![posted(9, "x", "y", None)]), &mut record, after(13.0)).is_empty());
    }

    #[test]
    fn while_a_member_this_process_saw_write_is_at_work_the_session_is_scheduled() {
        let (mut chat, mut record) = rested();
        chat.outside(swarm_news(AGY_ID, Some(vec![worker("parser", "working", "", 1, Some(after(10.0)), "worker")]), Vec::new()), &mut record, after(10.0));
        assert_eq!("scheduled", record.agent_status);
        chat.outside(swarm_news(AGY_ID, Some(vec![worker("parser", "waiting", "", 2, Some(after(20.0)), "worker")]), Vec::new()), &mut record, after(20.0));
        assert_eq!("idle", record.agent_status);
        chat.outside(swarm_news(AGY_ID, Some(vec![worker("parser", "working", "", 3, Some(after(30.0)), "worker")]), Vec::new()), &mut record, after(30.0));
        assert_eq!("scheduled", record.agent_status);
        chat.tick(&mut record, after((30 + 29 * 60) as f64));
        assert_eq!("scheduled", record.agent_status);
        chat.tick(&mut record, after((30 + 30 * 60) as f64));
        assert_eq!("idle", record.agent_status);

        let (mut killed, mut killed_record) = rested();
        killed.outside(swarm_news(AGY_ID, Some(vec![worker("parser", "working", "", 1, Some(after(10.0)), "worker")]), Vec::new()), &mut killed_record, after(10.0));
        killed.outside(swarm_news(AGY_ID, Some(vec![worker("parser", "killed", "", 2, Some(after(11.0)), "worker")]), Vec::new()), &mut killed_record, after(11.0));
        assert_eq!("idle", killed_record.agent_status);

        let (mut left, mut left_record) = rested();
        left.outside(swarm_news(AGY_ID, Some(vec![worker("parser", "working", "", 1, None, "worker")]), Vec::new()), &mut left_record, after(10.0));
        assert_eq!("idle", left_record.agent_status);

        let (mut during, mut during_record, _) = open("Agy");
        let turn = prompt(&mut during, &mut during_record, "start a swarm");
        during.outside(swarm_news(AGY_ID, Some(vec![worker("parser", "working", "", 1, Some(after(3.0)), "worker")]), Vec::new()), &mut during_record, after(3.0));
        assert_eq!("busy", during_record.agent_status);
        during.from_cli(&j(&response(id(&turn), &stopped("end_turn"))), &mut during_record, after(5.0));
        assert_eq!("scheduled", during_record.agent_status);
    }

    #[test]
    fn a_reopened_conversation_shows_its_swarms_posts_and_latest_roster_from_disk_and_none_of_them_again() {
        let disk = FakeDisk::default();
        disk.keep(
            AGY_OTHER,
            steps_of(&[
                asked(0, "2026-03-04T10:00:05Z", "start a swarm"),
                planned(1, "2026-03-04T10:00:30Z", "The swarm is up.", "", &[]),
                asked(2, "2026-03-04T10:20:00Z", "how is it going"),
                planned(3, "2026-03-04T10:20:09Z", "Two posts so far.", "", &[]),
            ]),
        );
        let members = vec![worker("parser", "working", "", 7, None, "worker")];
        let posts = vec![
            posted(2, "parser", "[done] parsed", Some(utc(2026, 3, 4, 10, 25, 0))),
            posted(1, "coordinator", "**Brief**", Some(utc(2026, 3, 4, 10, 5, 0))),
        ];
        disk.swarm(AGY_OTHER, AgySwarmNews { title: "Made-up swarm".into(), members: Some(members.clone()), posts: posts.clone() });

        fn reopen(disk: &FakeDisk, budget: usize) -> (AcpChat, HostRecord, Vec<Value>, Vec<Value>) {
            let (mut chat, mut record) = opened_by_hand(AcpChat::new("Agy", CWD, "", "", "", "").with_budget(budget).with_disk(Box::new(disk.clone())));
            let load = single(sent(&chat.resume("r1", AGY_OTHER, "viewer-a")));
            chat.from_cli(&j(&update(AGY_OTHER, &chunk_of("user_message_chunk", "start a swarm", ""))), &mut record, t0());
            chat.from_cli(&j(&update(AGY_OTHER, &swarm_call("call_sw1"))), &mut record, t0());
            chat.from_cli(&j(&update(AGY_OTHER, &chunk_of("agent_message_chunk", "The swarm is up.", ""))), &mut record, t0());
            chat.from_cli(&j(&update(AGY_OTHER, &chunk_of("user_message_chunk", "how is it going", ""))), &mut record, t0());
            chat.from_cli(&j(&update(AGY_OTHER, &chunk_of("agent_message_chunk", "Two posts so far.", ""))), &mut record, t0());
            let seed = shown_of(&seeded(&chat.from_cli(&j(&response(id(&load), &agy_loaded())), &mut record, t0())));
            let mut lines = seed.clone();
            lines.extend(kept(&chat.tick(&mut record, after(2.0))));
            (chat, record, lines, seed)
        }

        let (mut reopened_chat, mut record, lines, seed_lines) = reopen(&disk, 1_000_000);
        assert_eq!(lines.len() - 1, seed_lines.len());
        assert_eq!(
            vec!["user", "assistant", "user", "swarm_roster", "assistant", "swarm_post", "user", "assistant", "swarm_post"],
            lines.iter().map(sub_or_type).collect::<Vec<_>>()
        );
        assert_eq!(("Swarm".to_string(), 1_i64, 2_i64), (s(&block(&lines[1]), "name"), seq(&lines[5]), seq(&lines[8])));
        assert_eq!(
            ("parser".to_string(), 7_i64),
            (s(&get(&lines[3], "members")[0], "name"), get(&get(&lines[3], "members")[0], "steps").as_i64().unwrap())
        );
        assert_eq!(Some("2026-03-04T10:05:00.000Z".to_string()), when(&lines[5]));
        for line in &lines {
            assert!(flag(line, "history"));
        }
        assert_eq!("idle", record.agent_status);

        assert!(kept(&reopened_chat.outside(swarm_news(AGY_OTHER, Some(members.clone()), posts.clone()), &mut record, after(1.0))).is_empty());
        let mut more_posts = posts.clone();
        more_posts.push(posted(3, "coordinator", "@parser more", None));
        assert_eq!(vec![3_i64], kept(&reopened_chat.outside(swarm_news(AGY_OTHER, Some(members.clone()), more_posts), &mut record, after(2.0))).iter().map(seq).collect::<Vec<_>>());

        let (_, _, cut, _) = reopen(&disk, 700);
        assert_eq!("user", ty(&cut[0]));
        assert_eq!(1, cut.iter().filter(|l| sub(l).as_deref() == Some("swarm_roster")).count());
        assert!(!cut.iter().any(|l| ty(l) == "assistant" && s(&block(l), "type") == "tool_use"));

        disk.0.lock().unwrap().swarms.clear();
        assert!(!reopen(&disk, 1_000_000).2.iter().any(|l| ty(l) == "system"));
    }

    #[test]
    fn a_swarm_set_up_in_the_part_of_a_replay_that_comes_after_the_answer_is_placed_among_that_part() {
        let disk = FakeDisk::default();
        disk.keep(
            AGY_OTHER,
            steps_of(&[
                asked(0, "2026-03-04T09:00:05Z", "question 1"),
                planned(1, "2026-03-04T09:00:07Z", "answer 1", "", &[]),
                asked(2, "2026-03-04T10:00:05Z", "start a swarm"),
                planned(3, "2026-03-04T10:00:30Z", "The swarm is up.", "", &[]),
                asked(4, "2026-03-04T10:20:00Z", "how is it going"),
                planned(5, "2026-03-04T10:20:09Z", "Two posts so far.", "", &[]),
            ]),
        );
        disk.swarm(
            AGY_OTHER,
            AgySwarmNews {
                title: "Made-up swarm".into(),
                members: Some(vec![worker("parser", "working", "", 1, None, "worker")]),
                posts: vec![
                    posted(1, "coordinator", "**Brief**", Some(utc(2026, 3, 4, 10, 5, 0))),
                    posted(2, "parser", "[done] parsed", Some(utc(2026, 3, 4, 10, 25, 0))),
                ],
            },
        );

        fn replayed(disk: &FakeDisk, budget: usize) -> (AcpChat, HostRecord, Vec<Value>, Vec<Value>) {
            let (mut chat, mut record) = opened_by_hand(AcpChat::new("Agy", CWD, "", "", "", "").with_budget(budget).with_disk(Box::new(disk.clone())));
            let load = single(sent(&chat.resume("r1", AGY_OTHER, "viewer-a")));
            chat.from_cli(&j(&update(AGY_OTHER, &chunk_of("user_message_chunk", "question 1", ""))), &mut record, t0());
            chat.from_cli(&j(&update(AGY_OTHER, &chunk_of("agent_message_chunk", "answer 1", ""))), &mut record, t0());
            let seed = shown_of(&seeded(&chat.from_cli(&j(&response(id(&load), &agy_loaded())), &mut record, t0())));
            chat.from_cli(&j(&update(AGY_OTHER, &chunk_of("user_message_chunk", "start a swarm", ""))), &mut record, after(0.1));
            chat.from_cli(&j(&update(AGY_OTHER, &swarm_call("call_sw1"))), &mut record, after(0.1));
            chat.from_cli(&j(&update(AGY_OTHER, &chunk_of("agent_message_chunk", "The swarm is up.", ""))), &mut record, after(0.1));
            chat.from_cli(&j(&update(AGY_OTHER, &chunk_of("user_message_chunk", "how is it going", ""))), &mut record, after(0.2));
            chat.from_cli(&j(&update(AGY_OTHER, &chunk_of("agent_message_chunk", "Two posts so far.", ""))), &mut record, after(0.2));
            let late = kept(&chat.tick(&mut record, after(2.0)));
            (chat, record, seed, late)
        }

        let (mut chat, mut record, seed, late) = replayed(&disk, 2 * 1024 * 1024);
        assert_eq!(vec!["user", "assistant"], seed.iter().map(ty).collect::<Vec<_>>());
        assert_eq!(
            vec!["user", "assistant", "user", "swarm_roster", "assistant", "swarm_post", "user", "assistant", "swarm_post"],
            late.iter().map(sub_or_type).collect::<Vec<_>>()
        );
        assert_eq!(("Swarm".to_string(), 1_i64, 2_i64), (s(&block(&late[1]), "name"), seq(&late[5]), seq(&late[8])));
        for line in &late {
            assert!(flag(line, "history"));
        }
        assert!(kept(&chat.tick(&mut record, after(3.0))).is_empty());
        assert!(kept(&chat.outside(
            swarm_news(AGY_OTHER, Some(vec![worker("parser", "working", "", 1, None, "worker")]), vec![posted(1, "coordinator", "**Brief**", None), posted(2, "parser", "[done] parsed", None)]),
            &mut record,
            after(4.0),
        ))
        .is_empty());

        let (_, _, _, longer) = replayed(&disk, 600);
        assert_eq!(2, longer.iter().filter(|l| sub(l).as_deref() == Some("swarm_roster")).count());
        assert_eq!(Some("swarm_roster".to_string()), sub(longer.last().unwrap()));

        let mut cut = AcpChat::new("Agy", CWD, "", "", "", "").with_disk(Box::new(disk.clone()));
        let mut cut_record = HostRecord::default();
        let hello = single(sent(&cut.start()));
        let made = single(sent(&cut.from_cli(&j(&response(id(&hello), AGY_INIT)), &mut cut_record, t0())));
        cut.from_cli(&j(&response(id(&made), &agy_new())), &mut cut_record, t0());
        let opening = single(sent(&cut.resume("r1", AGY_OTHER, "viewer-a")));
        cut.from_cli(&j(&update(AGY_OTHER, &chunk_of("user_message_chunk", "start a swarm", ""))), &mut cut_record, t0());
        cut.from_cli(&j(&update(AGY_OTHER, &swarm_call("call_sw1"))), &mut cut_record, t0());
        assert!(!shown_of(&seeded(&cut.from_cli(&j(&response(id(&opening), &agy_loaded())), &mut cut_record, t0()))).iter().any(|l| ty(l) == "system"));
        cut.from_cli(&j(&update(AGY_OTHER, &chunk_of("agent_message_chunk", "The swarm is up.", ""))), &mut cut_record, after(0.1));
        assert_eq!(vec!["swarm_roster", "assistant", "swarm_post", "swarm_post"], kept(&cut.tick(&mut cut_record, after(2.0))).iter().map(sub_or_type).collect::<Vec<_>>());
    }

    #[test]
    fn moving_to_another_conversation_leaves_the_last_ones_swarm_behind() {
        let (mut chat, mut record) = rested();
        let members = vec![worker("parser", "working", "", 1, Some(after(8.0)), "worker")];
        assert_eq!(3, kept(&chat.outside(swarm_news(AGY_ID, Some(members.clone()), vec![posted(1, "coordinator", "brief", None), posted(2, "parser", "on it", None)]), &mut record, after(8.0))).len());
        assert_eq!("scheduled", record.agent_status);
        let load = single(sent(&chat.resume("r1", AGY_OTHER, "viewer-a")));
        chat.from_cli(&j(&response(id(&load), &agy_loaded())), &mut record, after(12.0));
        assert_eq!("idle", record.agent_status);
        assert!(chat.outside(swarm_news(AGY_ID, Some(members.clone()), vec![posted(3, "coordinator", "more", None)]), &mut record, after(13.0)).is_empty());
        assert_eq!(
            somes(&["swarm_roster", "swarm_post", "swarm_post"]),
            kept(&chat.outside(swarm_news(AGY_OTHER, Some(members.clone()), vec![posted(1, "coordinator", "brief", None), posted(2, "parser", "on it", None)]), &mut record, after(14.0)))
                .iter()
                .map(sub)
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn antigravity_steers_a_running_turn_with_a_second_prompt_and_keeps_the_turn_open_until_it_finishes() {
        let (mut chat, mut record, _) = open("Agy");
        let first = prompt(&mut chat, &mut record, "start swarm");
        assert_eq!("busy", record.agent_status);

        let steered = chat.from_viewer(&j(&user_says("check this right away")), &mut record, after(2.0));
        let second = single(sent(&steered));
        assert_eq!(("session/prompt".to_string(), "check this right away".to_string()), (method(&second), s(&get(&params(&second), "prompt")[0], "text")));
        assert_eq!("check this right away", said(&single(kept(&steered))));
        assert_eq!("busy", record.agent_status);

        let yielded = chat.from_cli(&j(&response(id(&first), &stopped("end_turn"))), &mut record, after(3.0));
        assert!(kept(&yielded).is_empty());
        assert_eq!("busy", record.agent_status);

        chat.from_cli(&j(&update(AGY_ID, &chunk_of("agent_message_chunk", "on it", ""))), &mut record, after(4.0));
        let done = chat.from_cli(&j(&response(id(&second), &stopped("end_turn"))), &mut record, after(5.0));
        assert_eq!(vec!["assistant", "result"], kept(&done).iter().map(ty).collect::<Vec<_>>());
        assert_eq!("on it", said(&kept(&done)[0]));
        assert_eq!(("idle".to_string(), "Stop".to_string(), Some(after(5.0))), (record.agent_status.clone(), record.last_event.clone(), record.status_at));
    }

    #[test]
    fn antigravity_holds_a_steer_while_a_permission_card_is_open_and_sends_it_once_answered() {
        let (mut chat, mut record, _) = open("Agy");
        let first = prompt(&mut chat, &mut record, "run command");
        chat.from_cli(&j(&update(AGY_ID, AGY_RUN)), &mut record, t0());
        chat.from_cli(&j(&agy_asking("1")), &mut record, after(1.0));
        assert_eq!("waiting", record.agent_status);

        assert!(chat.from_viewer(&j(&user_says("after that check logs")), &mut record, after(2.0)).is_empty());

        let answered = chat.from_viewer(&j(&reply_to("acp-1", r#"{"behavior":"allow","updatedInput":{}}"#)), &mut record, after(3.0));
        let sent_now = sent(&answered);
        assert_eq!(2, sent_now.len());
        assert_eq!("session/prompt", method(&sent_now[1]));
        assert_eq!("after that check logs", s(&get(&params(&sent_now[1]), "prompt")[0], "text"));
        assert_eq!("busy", record.agent_status);

        assert!(kept(&chat.from_cli(&j(&response(id(&first), &stopped("end_turn"))), &mut record, after(4.0))).is_empty());
        assert_eq!("busy", record.agent_status);

        chat.from_cli(&j(&update(AGY_ID, AGY_RUN_DONE)), &mut record, after(4.0));
        let done = chat.from_cli(&j(&response(id(&sent_now[1]), &stopped("end_turn"))), &mut record, after(5.0));
        assert_eq!(vec!["result"], kept(&done).iter().map(ty).collect::<Vec<_>>());
        assert_eq!("idle", record.agent_status);
    }

    #[test]
    fn antigravity_waits_for_an_interrupt_before_sending_a_new_prompt() {
        let (mut chat, mut record, _) = open("Agy");
        let first = prompt(&mut chat, &mut record, "long task");
        chat.from_viewer(&j(&interrupt("i1")), &mut record, after(1.0));

        assert!(chat.from_viewer(&j(&user_says("do this instead")), &mut record, after(2.0)).is_empty());

        let cancelled = chat.from_cli(&j(&response(id(&first), &stopped("cancelled"))), &mut record, after(3.0));
        let next = single(sent(&cancelled));
        assert_eq!(("session/prompt".to_string(), "do this instead".to_string()), (method(&next), s(&get(&params(&next), "prompt")[0], "text")));
        assert!(kept(&cancelled).iter().any(|l| ty(l) == "user" && said(l) == "[Request interrupted by user]"));
        assert_eq!("busy", record.agent_status);
    }

    #[test]
    fn antigravity_surfaces_a_rejected_steer_without_ending_the_running_turn() {
        let (mut chat, mut record, _) = open("Agy");
        let first = prompt(&mut chat, &mut record, "working");
        let second = single(sent(&chat.from_viewer(&j(&user_says("steer now")), &mut record, after(1.0))));

        let rejected = chat.from_cli(&j(&failure(id(&second), "the running prompt is waiting for a permission or question answer")), &mut record, after(2.0));
        let note = single(kept(&rejected));
        assert_eq!(("host".to_string(), "note".to_string()), (ty(&note), s(&note, "subtype")));
        assert!(s(&note, "text").contains("waiting for a permission"));
        assert_eq!("busy", record.agent_status);

        let done = chat.from_cli(&j(&response(id(&first), &stopped("end_turn"))), &mut record, after(3.0));
        assert_eq!(vec!["result"], kept(&done).iter().map(ty).collect::<Vec<_>>());
        assert_eq!("idle", record.agent_status);
    }

    #[test]
    fn wanted_effort_waits_for_a_startup_model_switch_when_only_the_target_model_offers_it() {
        let initial = r#"{"sessionId":"2b0cd842-17f7-4199-9be1-89dfd0161b95","configOptions":[{"id":"model","name":"Model","category":"model","type":"select","currentValue":"gemini-4-carbon","options":[{"value":"gemini-4-carbon","name":"Gemini 4 Carbon"},{"value":"gemini-4-neon","name":"Gemini 4 Neon"}]},{"id":"thought_level","name":"Thinking Level","category":"thought_level","type":"select","currentValue":"medium","options":[{"value":"low","name":"Low"},{"value":"medium","name":"Medium"},{"value":"high","name":"High"}]}]}"#;
        let after_model = r#"{"configOptions":[{"id":"model","name":"Model","category":"model","type":"select","currentValue":"gemini-4-neon","options":[{"value":"gemini-4-carbon","name":"Gemini 4 Carbon"},{"value":"gemini-4-neon","name":"Gemini 4 Neon"}]},{"id":"thought_level","name":"Thinking Level","category":"thought_level","type":"select","currentValue":"high","options":[{"value":"low","name":"Low"},{"value":"medium","name":"Medium"},{"value":"high","name":"High"},{"value":"xhigh","name":"Extra"}]}]}"#;
        let after_effort = r#"{"configOptions":[{"id":"model","name":"Model","category":"model","type":"select","currentValue":"gemini-4-neon","options":[{"value":"gemini-4-carbon","name":"Gemini 4 Carbon"},{"value":"gemini-4-neon","name":"Gemini 4 Neon"}]},{"id":"thought_level","name":"Thinking Level","category":"thought_level","type":"select","currentValue":"xhigh","options":[{"value":"low","name":"Low"},{"value":"medium","name":"Medium"},{"value":"high","name":"High"},{"value":"xhigh","name":"Extra"}]}]}"#;

        let mut chat = AcpChat::new("Agy", CWD, "", "gemini-4-neon", "xhigh", "");
        let mut record = HostRecord::default();
        let hello = single(sent(&chat.start()));
        let create = single(sent(&chat.from_cli(&j(&response(id(&hello), AGY_INIT)), &mut record, t0())));
        let model_req = single(sent(&chat.from_cli(&j(&response(id(&create), initial)), &mut record, t0())));
        assert_eq!(
            ("session/set_config_option".to_string(), "model".to_string(), "gemini-4-neon".to_string()),
            (method(&model_req), s(&params(&model_req), "configId"), s(&params(&model_req), "value"))
        );

        let effort_req = single(sent(&chat.from_cli(&j(&response(id(&model_req), after_model)), &mut record, t0())));
        assert_eq!(
            ("session/set_config_option".to_string(), "thought_level".to_string(), "xhigh".to_string()),
            (method(&effort_req), s(&params(&effort_req), "configId"), s(&params(&effort_req), "value"))
        );

        assert!(sent(&chat.from_cli(&j(&response(id(&effort_req), after_effort)), &mut record, t0())).is_empty());
        assert_eq!(("gemini-4-neon".to_string(), "xhigh".to_string()), (record.model.clone(), record.effort.clone()));
    }

    #[test]
    fn an_initial_prompt_waits_for_startup_config_options_to_apply_before_sending() {
        let initial = r#"{"sessionId":"2b0cd842-17f7-4199-9be1-89dfd0161b95","configOptions":[{"id":"model","name":"Model","category":"model","type":"select","currentValue":"gemini-4-neon","options":[{"value":"gemini-4-neon","name":"Gemini 4 Neon"}]},{"id":"thought_level","name":"Thinking Level","category":"thought_level","type":"select","currentValue":"high","options":[{"value":"high","name":"High"},{"value":"xhigh","name":"Extra"}]}]}"#;
        let after_effort = r#"{"configOptions":[{"id":"model","name":"Model","category":"model","type":"select","currentValue":"gemini-4-neon","options":[{"value":"gemini-4-neon","name":"Gemini 4 Neon"}]},{"id":"thought_level","name":"Thinking Level","category":"thought_level","type":"select","currentValue":"xhigh","options":[{"value":"high","name":"High"},{"value":"xhigh","name":"Extra"}]}]}"#;

        let mut chat = AcpChat::new("Agy", CWD, "", "gemini-4-neon", "xhigh", "");
        let mut record = HostRecord::default();
        let hello = single(sent(&chat.start()));
        assert!(chat.from_viewer(&j(&user_says("continue the build")), &mut record, t0()).is_empty());
        let create = single(sent(&chat.from_cli(&j(&response(id(&hello), AGY_INIT)), &mut record, t0())));

        let after_open = sent(&chat.from_cli(&j(&response(id(&create), initial)), &mut record, t0()));
        let effort_req = single(after_open);
        assert_eq!(
            ("session/set_config_option".to_string(), "thought_level".to_string(), "xhigh".to_string()),
            (method(&effort_req), s(&params(&effort_req), "configId"), s(&params(&effort_req), "value"))
        );

        let prompt_req = single(sent(&chat.from_cli(&j(&response(id(&effort_req), after_effort)), &mut record, t0())));
        assert_eq!(("session/prompt".to_string(), "continue the build".to_string()), (method(&prompt_req), s(&get(&params(&prompt_req), "prompt")[0], "text")));
        assert_eq!(
            ("gemini-4-neon".to_string(), "xhigh".to_string(), "busy".to_string()),
            (record.model.clone(), record.effort.clone(), record.agent_status.clone())
        );
    }

    #[test]
    fn acp_plan_updates_are_forwarded_as_plan_steps_system_lines() {
        let (mut chat, mut record, _) = open("Agy");
        prompt(&mut chat, &mut record, "do the work");
        let updated = chat.from_cli(
            &j(&update(AGY_ID, r#"{"sessionUpdate":"plan","entries":[{"content":"Read files","status":"completed","priority":"high"},{"content":"Edit code","status":"in_progress","priority":"medium"}]}"#)),
            &mut record,
            t0(),
        );
        let plan_line = single(kept(&updated));
        assert_eq!(("system".to_string(), "plan_steps".to_string()), (ty(&plan_line), s(&plan_line, "subtype")));
        let steps = get(&plan_line, "steps");
        assert_eq!(2, steps.as_array().unwrap().len());
        assert_eq!(("Read files".to_string(), "done".to_string()), (s(&steps[0], "title"), s(&steps[0], "status")));
        assert_eq!(("Edit code".to_string(), "in_progress".to_string()), (s(&steps[1], "title"), s(&steps[1], "status")));
    }

    #[test]
    fn antigravity_with_multimodal_prompt_capabilities_sends_pdfs_and_audio_inline_and_strips_bytes_from_scrollback() {
        let agy_multimodal_init = r#"{"protocolVersion":1,"agentCapabilities":{"loadSession":true,"promptCapabilities":{"image":true,"audio":true,"embeddedContext":true},"sessionCapabilities":{"resume":{},"close":{},"load":{},"list":{},"fork":{}}},"agentInfo":{"name":"Antigravity ACP Server","version":"1.6.0"}}"#;
        let mut chat = AcpChat::new("Agy", CWD, "", "", "", "");
        let mut record = HostRecord::default();
        let hello = single(sent(&chat.start()));
        let create = single(sent(&chat.from_cli(&j(&response(id(&hello), agy_multimodal_init)), &mut record, t0())));
        let opened = chat.from_cli(&j(&response(id(&create), &agy_new())), &mut record, t0());
        assert!(flag(&single_where(frames(&opened), |f| ty(f) == "catalog"), "audio"));

        let pdf_b64 = base64::engine::general_purpose::STANDARD.encode("%PDF-1.4\nnative".as_bytes());
        let wav_b64 = base64::engine::general_purpose::STANDARD.encode("RIFFxxxxWAVE".as_bytes());
        let viewer_line = j(&r#"{"type":"user","message":{"role":"user","content":[{"type":"text","text":"inspect both"},{"type":"document","title":"specs/q4 report.pdf","source":{"type":"base64","media_type":"application/pdf","data":"PDF"}},{"type":"audio","title":"clip.wav","source":{"type":"base64","media_type":"audio/wav","data":"WAV"}}]}}"#
            .replace("PDF", &pdf_b64)
            .replace("WAV", &wav_b64));
        let sent_effects = chat.from_viewer(&viewer_line, &mut record, t0());

        let blocks = get(&params(&single(sent(&sent_effects))), "prompt");
        assert_eq!(3, blocks.as_array().unwrap().len());
        assert_eq!(("text".to_string(), "inspect both".to_string()), (s(&blocks[0], "type"), s(&blocks[0], "text")));
        assert_eq!("resource", s(&blocks[1], "type"));
        let res = get(&blocks[1], "resource");
        assert_eq!(
            ("file:///q4%20report.pdf".to_string(), "application/pdf".to_string(), pdf_b64.clone()),
            (s(&res, "uri"), s(&res, "mimeType"), s(&res, "blob"))
        );
        assert_eq!(("audio".to_string(), "audio/wav".to_string(), wav_b64.clone()), (s(&blocks[2], "type"), s(&blocks[2], "mimeType"), s(&blocks[2], "data")));

        let shown = get(&get(&single(kept(&sent_effects)), "message"), "content");
        assert_eq!(("text".to_string(), "inspect both".to_string()), (s(&shown[0], "type"), s(&shown[0], "text")));
        assert_eq!(
            ("document".to_string(), "q4 report.pdf".to_string(), "application/pdf".to_string(), String::new()),
            (s(&shown[1], "type"), s(&shown[1], "title"), s(&get(&shown[1], "source"), "media_type"), s(&get(&shown[1], "source"), "data"))
        );
        assert_eq!(
            ("audio".to_string(), "audio/wav".to_string(), String::new()),
            (s(&shown[2], "type"), s(&get(&shown[2], "source"), "media_type"), s(&get(&shown[2], "source"), "data"))
        );
    }

    #[test]
    fn antigravity_session_fork_sends_jetbrains_air_message_id_and_loads_the_forked_branch() {
        let agy_fork_init = r#"{"protocolVersion":1,"agentCapabilities":{"loadSession":true,"sessionCapabilities":{"resume":{},"list":{},"fork":{}}},"agentInfo":{"name":"Antigravity ACP Server","version":"1.6.0"}}"#;
        let mut chat = AcpChat::new("Agy", CWD, "", "", "", "");
        let mut record = HostRecord::default();
        let hello = single(sent(&chat.start()));
        let create = single(sent(&chat.from_cli(&j(&response(id(&hello), agy_fork_init)), &mut record, t0())));
        let opened = chat.from_cli(&j(&response(id(&create), &agy_new())), &mut record, t0());
        assert!(flag(&single_where(frames(&opened), |f| ty(f) == "catalog"), "fork"));

        let fork_req = single(sent(&chat.fork("f1", "msg-42", "", "v1")));
        assert_eq!("session/fork", method(&fork_req));
        let fp = params(&fork_req);
        assert_eq!("msg-42", get(&get(&get(&fp, "_meta"), "jetbrains.air.fork"), "messageId").as_str().unwrap());

        let forked = chat.from_cli(&j(&response(id(&fork_req), r#"{"sessionId":"00000000-0000-0000-0000-000000000099"}"#)), &mut record, t0());
        let reply = single(forked.iter().filter(|e| e.kind == ChatEffectKind::Reply).collect::<Vec<_>>());
        let rf = l(&reply.data);
        assert_eq!(
            ("v1".to_string(), "forked".to_string(), "f1".to_string(), true, "00000000-0000-0000-0000-000000000099".to_string()),
            (reply.tag.clone(), ty(&rf), s(&rf, "request"), flag(&rf, "ok"), s(&rf, "session"))
        );
        assert_eq!("session/load", method(&single(sent(&forked))));
        assert_eq!("00000000-0000-0000-0000-000000000099", get(&params(&single(sent(&forked))), "sessionId").as_str().unwrap());
    }

    #[test]
    fn antigravity_run_workflow_streams_live_progress_and_attaches_child_subagents_under_the_workflow_call() {
        let (mut chat, mut record, _) = open("Agy");

        let started = chat.from_cli(
            &j(&update(AGY_ID, r#"{"sessionUpdate":"tool_call","toolCallId":"wf-1","name":"run_workflow","title":"Running workflow","status":"in_progress","rawInput":{"Description":"Audit all 4 modules","ScriptPath":"C:\\work\\audit.py"}}"#)),
            &mut record,
            t0(),
        );
        let call = block(&single(kept(&started)));
        assert_eq!(("Workflow".to_string(), "Audit all 4 modules".to_string()), (s(&call, "name"), s(&get(&call, "input"), "description")));

        let prog = chat.from_cli(
            &j(&update(AGY_ID, r#"{"sessionUpdate":"tool_call_update","toolCallId":"wf-1","title":"Phase 2: Reviewing diffs","status":"in_progress","content":[{"type":"content","content":{"type":"text","text":"[phase 2] 2/4 done\n"}}]}"#)),
            &mut record,
            after(1.0),
        );
        let live = passed(&prog);
        assert!(live.iter().any(|l| s(l, "subtype") == "tool_progress" && s(l, "tool_use_id") == "wf-1" && s(l, "message") == "Phase 2: Reviewing diffs"));
        assert!(live.iter().any(|l| s(l, "subtype") == "tool_output_delta" && s(l, "tool_use_id") == "wf-1" && s(l, "delta").contains("[phase 2]")));

        let found = news(
            AGY_ID,
            vec![
                (SUB1, "Reviewer A", ALIVE, steps_of(&[calling(1, "2026-03-04T10:00:02Z", "view_file", &[("AbsolutePath", r#""C:\\work\\a.cs""#)])])),
                (SUB2, "Reviewer B", ALIVE, steps_of(&[calling(1, "2026-03-04T10:00:03Z", "view_file", &[("AbsolutePath", r#""C:\\work\\b.cs""#)])])),
            ],
        );
        let attached = chat.outside(found, &mut record, after(2.0));
        let lines = kept(&attached);
        assert_eq!(2, lines.iter().filter(|l| ty(l) == "assistant" && parent(l).as_deref() == Some("wf-1")).count());
        assert!(lines.iter().any(|l| ty(l) == "system" && s(l, "subtype") == "task_progress" && s(l, "tool_use_id") == "wf-1" && s(l, "description").starts_with("Reviewer A:")));
        assert!(lines.iter().any(|l| ty(l) == "system" && s(l, "subtype") == "task_progress" && s(l, "tool_use_id") == "wf-1" && s(l, "description").starts_with("Reviewer B:")));
    }
}
