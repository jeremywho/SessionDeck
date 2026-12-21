//! Antigravity's own on-disk record of a conversation, read and never written (`Host/AgyDisk.cs`).
//!
//! Over ACP Antigravity replays a conversation with no times and says nothing of a subagent after
//! starting it; on disk it keeps both (measured, 1.5.13):
//! `brain/<conversation>/.system_generated/logs/transcript.jsonl` is one JSON object per step,
//! appended as the step happens and never rewritten, and `subagents/<id>.json` names each subagent
//! started. The format is the agent's and not a promise: whatever does not read as expected is as
//! if it were not there.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use chrono::{DateTime, Local, NaiveDate, NaiveDateTime, TimeZone, Utc};
use serde_json::Value;

use crate::agy_swarm::{AgyPost, AgyRoster, AgySwarmNews, AgySwarmReader};
use crate::chat_frames::is_session_id;

/// A transcript longer than this is not read: it is held whole while it is.
const MOST: u64 = 256 * 1024 * 1024;

/// A tool call a step made: its name and what it was given, in the order given.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgyCall {
    pub name: String,
    pub args: Vec<(String, String)>,
}

impl AgyCall {
    pub fn arg(&self, name: &str) -> Option<&str> {
        self.args.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
    }
}

/// One step of a conversation as Antigravity writes it to its own transcript.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgyStep {
    pub index: i32,
    pub kind: String,
    pub at: Option<DateTime<Utc>>,
    pub content: String,
    pub thinking: String,
    pub calls: Vec<AgyCall>,
    pub status: String,
    pub error: String,
}

impl AgyStep {
    pub const USER_INPUT: &'static str = "USER_INPUT";
    pub const PLANNER: &'static str = "PLANNER_RESPONSE";
    pub const OUTCOME: &'static str = "GENERIC";
    pub const SYSTEM: &'static str = "SYSTEM_MESSAGE";
    pub const ERROR_MESSAGE: &'static str = "ERROR_MESSAGE";

    /// The step a line of the transcript holds; none for anything that is not one.
    pub fn parse(line: &[u8]) -> Option<AgyStep> {
        let root = first_value(line)?;
        if !root.is_object() {
            return None;
        }
        let kind = text(&root, "type");
        if kind.is_empty() {
            return None;
        }
        let index = root.get("step_index").and_then(as_i32).unwrap_or(-1);
        let at = parse_utc(text(&root, "created_at"));
        let mut calls = Vec::new();
        if let Some(Value::Array(made)) = root.get("tool_calls") {
            for call in made {
                let name = text(call, "name");
                if name.is_empty() {
                    continue;
                }
                let mut args = Vec::new();
                if let Some(Value::Object(given)) = call.get("args") {
                    for (k, v) in given {
                        args.push((k.clone(), plain(v)));
                    }
                }
                calls.push(AgyCall { name: name.to_string(), args });
            }
        }
        Some(AgyStep {
            index,
            kind: kind.to_string(),
            at,
            content: text(&root, "content").to_string(),
            thinking: text(&root, "thinking").to_string(),
            calls,
            status: text(&root, "status").to_string(),
            error: text(&root, "error").to_string(),
        })
    }
}

/// Antigravity writes an argument as JSON inside a string (`"\"echo hi\""`): the value itself is what is meant.
fn plain(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::String(text) => {
            if text.len() < 2 || !text.starts_with('"') || !text.ends_with('"') {
                return text.clone();
            }
            serde_json::from_str::<String>(text).unwrap_or_else(|_| text.clone())
        }
        other => other.to_string(),
    }
}

/// A subagent a conversation started, as the file Antigravity keeps for it says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgySubagent {
    pub id: String,
    pub role: String,
    pub type_name: String,
    pub state: String,
    pub spawn_step: i32,
}

/// What an agent keeps on disk about a conversation, for what its protocol does not say.
pub trait AgentDisk: Send {
    /// Every step of the conversation written so far; none when there is no transcript that can be read.
    fn steps(&self, conversation: &str) -> Vec<AgyStep>;
    /// The subagents the conversation has started, in the order it started them.
    fn subagents(&self, conversation: &str) -> Vec<AgySubagent>;
    /// The swarm the conversation coordinates, read whole. None when it has none.
    fn swarm(&self, conversation: &str) -> Option<AgySwarmNews>;
}

pub struct NoAgentDisk;

impl AgentDisk for NoAgentDisk {
    fn steps(&self, _conversation: &str) -> Vec<AgyStep> {
        Vec::new()
    }

    fn subagents(&self, _conversation: &str) -> Vec<AgySubagent> {
        Vec::new()
    }

    fn swarm(&self, _conversation: &str) -> Option<AgySwarmNews> {
        None
    }
}

/// `(mtime as .NET ticks, length)`, or `(0, -1)` when the file is not there.
pub type FileStamp = (i64, i64);

#[derive(Clone, Debug)]
pub struct AgyDisk {
    root: PathBuf,
}

impl Default for AgyDisk {
    fn default() -> Self {
        Self::new(None::<PathBuf>)
    }
}

impl AgyDisk {
    pub fn new(root: Option<impl Into<PathBuf>>) -> Self {
        let root = match root {
            Some(r) => r.into(),
            None => home_dir().join(".gemini").join("antigravity-cli").join("brain"),
        };
        Self { root }
    }

    pub fn at(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Antigravity names a conversation with a UUID. Anything else is not made into a path.
    pub fn is_conversation(id: &str) -> bool {
        is_session_id(id)
    }

    fn kept(&self, conversation: &str) -> PathBuf {
        self.root.join(conversation).join(".system_generated")
    }

    fn transcript(&self, conversation: &str) -> PathBuf {
        self.kept(conversation).join("logs").join("transcript.jsonl")
    }

    /// Whether Antigravity has written a transcript on disk for this conversation id.
    pub fn has_transcript(&self, conversation: &str) -> bool {
        Self::is_conversation(conversation) && self.transcript(conversation).is_file()
    }

    pub fn default_has_transcript(conversation: &str) -> bool {
        AgyDisk::default().has_transcript(conversation)
    }

    /// The steps written after byte `offset`, which moves past the whole lines read: a line still
    /// being written is left for the next look.
    pub fn since(&self, conversation: &str, offset: &mut u64) -> Vec<AgyStep> {
        if !Self::is_conversation(conversation) {
            return Vec::new();
        }
        lines(&self.transcript(conversation), offset, AgyStep::parse)
    }

    fn swarm_dir(&self, conversation: &str) -> PathBuf {
        self.kept(conversation).join("swarm")
    }

    /// The swarm's folder is under the coordinator's conversation only: a worker's conversation has none.
    pub fn has_swarm(&self, conversation: &str) -> bool {
        Self::is_conversation(conversation) && self.swarm_dir(conversation).is_dir()
    }

    /// Antigravity's pane allows for the board being written again: one shorter than what was read is read from the start.
    pub fn posts(&self, conversation: &str, offset: &mut u64) -> Vec<AgyPost> {
        if !Self::is_conversation(conversation) {
            return Vec::new();
        }
        let path = self.swarm_dir(conversation).join("board.jsonl");
        if let Ok(meta) = std::fs::metadata(&path)
            && meta.is_file()
            && meta.len() < *offset
        {
            *offset = 0;
        }
        lines(&path, offset, AgyPost::parse)
    }

    pub fn roster(&self, conversation: &str) -> Option<AgyRoster> {
        if !Self::is_conversation(conversation) {
            return None;
        }
        let bytes = read_small(&self.swarm_dir(conversation).join("members.json"), 1024 * 1024)?;
        let root: Value = serde_json::from_slice(strip_bom(&bytes)).ok()?;
        AgyRoster::parse(&root)
    }

    pub fn swarm_plan_text(&self, conversation: &str) -> Option<String> {
        if !Self::is_conversation(conversation) {
            return None;
        }
        let bytes = read_small(&self.swarm_dir(conversation).join("plan.json"), 64 * 1024)?;
        Some(String::from_utf8_lossy(strip_bom(&bytes)).into_owned())
    }

    pub fn swarm_stamp(&self, conversation: &str, file: &str) -> FileStamp {
        if Self::is_conversation(conversation) {
            stamp_of(&self.swarm_dir(conversation).join(file))
        } else {
            (0, -1)
        }
    }

    pub fn transcript_stamp(&self, conversation: &str) -> FileStamp {
        if Self::is_conversation(conversation) {
            stamp_of(&self.transcript(conversation))
        } else {
            (0, -1)
        }
    }

    /// The subagents the conversation has started, in the order it started them.
    pub fn subagents(&self, conversation: &str) -> Vec<AgySubagent> {
        let mut found = Vec::new();
        if !Self::is_conversation(conversation) {
            return found;
        }
        let folder = self.kept(conversation).join("subagents");
        let Ok(entries) = std::fs::read_dir(&folder) else {
            return found;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let is_json = path.extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("json"));
            if !is_json || !path.is_file() {
                continue;
            }
            let Some(bytes) = read_small(&path, 1024 * 1024) else {
                continue;
            };
            let Ok(root) = serde_json::from_slice::<Value>(strip_bom(&bytes)) else {
                continue;
            };
            if let Some(one) = Self::subagent(&root) {
                found.push(one);
            }
        }
        found.sort_by(|a, b| a.spawn_step.cmp(&b.spawn_step).then_with(|| a.id.cmp(&b.id)));
        found
    }

    pub fn subagent(root: &Value) -> Option<AgySubagent> {
        let id = root.get("conversationId")?.as_str()?;
        if !Self::is_conversation(id) {
            return None;
        }
        let descriptor = root.get("subagentDescriptor").unwrap_or(&Value::Null);
        let spawn = root.get("spawnStepIndex").and_then(as_i32).unwrap_or(i32::MAX);
        Some(AgySubagent {
            id: id.to_string(),
            role: text(descriptor, "role").to_string(),
            type_name: text(descriptor, "typeName").to_string(),
            state: text(root, "state").to_string(),
            spawn_step: spawn,
        })
    }
}

impl AgyDisk {
    /// Every step of the conversation written so far.
    pub fn steps(&self, conversation: &str) -> Vec<AgyStep> {
        let mut from = 0;
        self.since(conversation, &mut from)
    }

    /// The swarm the conversation coordinates, read whole.
    pub fn swarm(&self, conversation: &str) -> Option<AgySwarmNews> {
        AgySwarmReader::new(self.clone(), conversation).read(Utc::now())
    }
}

impl AgentDisk for AgyDisk {
    fn steps(&self, conversation: &str) -> Vec<AgyStep> {
        AgyDisk::steps(self, conversation)
    }

    fn subagents(&self, conversation: &str) -> Vec<AgySubagent> {
        AgyDisk::subagents(self, conversation)
    }

    fn swarm(&self, conversation: &str) -> Option<AgySwarmNews> {
        AgyDisk::swarm(self, conversation)
    }
}

fn lines<T>(path: &Path, offset: &mut u64, parse: fn(&[u8]) -> Option<T>) -> Vec<T> {
    let mut found = Vec::new();
    let Ok(mut file) = File::open(path) else {
        return found;
    };
    let Ok(length) = file.metadata().map(|m| m.len()) else {
        return found;
    };
    if length <= *offset || length - *offset > MOST {
        return found;
    }
    if file.seek(SeekFrom::Start(*offset)).is_err() {
        return found;
    }
    let mut bytes = Vec::with_capacity((length - *offset) as usize);
    if file.take(length - *offset).read_to_end(&mut bytes).is_err() {
        return found;
    }
    let mut start = 0;
    for i in 0..bytes.len() {
        if bytes[i] != b'\n' {
            continue;
        }
        if let Some(one) = parse(&bytes[start..i]) {
            found.push(one);
        }
        start = i + 1;
    }
    *offset += start as u64;
    found
}

fn read_small(path: &Path, most: u64) -> Option<Vec<u8>> {
    let mut file = File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    if len == 0 || len > most {
        return None;
    }
    let mut bytes = Vec::with_capacity(len as usize);
    file.read_to_end(&mut bytes).ok()?;
    Some(bytes)
}

fn strip_bom(bytes: &[u8]) -> &[u8] {
    bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes)
}

fn stamp_of(path: &Path) -> FileStamp {
    match std::fs::metadata(path) {
        Ok(meta) if meta.is_file() => {
            let ticks = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| UNIX_EPOCH_TICKS + (d.as_nanos() / 100) as i64)
                .unwrap_or(0);
            (ticks, meta.len() as i64)
        }
        _ => (0, -1),
    }
}

fn home_dir() -> PathBuf {
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .unwrap_or_default()
}

// ---- shared helpers for the Antigravity modules ----

/// .NET ticks (100 ns since 0001-01-01) at the Unix epoch.
pub(crate) const UNIX_EPOCH_TICKS: i64 = 621_355_968_000_000_000;

/// .NET ticks of a time, as `DateTime.Ticks` gives them.
pub(crate) fn ticks_of(at: DateTime<Utc>) -> i64 {
    let nanos = at.timestamp_subsec_nanos() as i64;
    UNIX_EPOCH_TICKS + at.timestamp() * 10_000_000 + nanos / 100
}

/// A UTC time from .NET ticks.
pub(crate) fn from_ticks(ticks: i64) -> Option<DateTime<Utc>> {
    let since = ticks - UNIX_EPOCH_TICKS;
    let secs = since.div_euclid(10_000_000);
    let nanos = (since.rem_euclid(10_000_000) * 100) as u32;
    DateTime::from_timestamp(secs, nanos)
}

/// A UTC time as .NET's round-trip format (`"O"`) writes it: seven fractional digits and `Z`.
pub(crate) fn round_trip(at: DateTime<Utc>) -> String {
    format!("{}.{:07}Z", at.format("%Y-%m-%dT%H:%M:%S"), at.timestamp_subsec_nanos() / 100)
}

/// A UTC time with milliseconds, as the chat lines carry it.
pub(crate) fn millis(at: DateTime<Utc>) -> String {
    at.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()
}

const NAIVE_FORMATS: &[&str] = &[
    "%Y-%m-%dT%H:%M:%S%.f",
    "%Y-%m-%d %H:%M:%S%.f",
    "%Y-%m-%dT%H:%M",
    "%Y-%m-%d %H:%M",
    "%Y/%m/%d %H:%M:%S%.f",
];

fn naive(said: &str) -> Option<NaiveDateTime> {
    NAIVE_FORMATS
        .iter()
        .find_map(|f| NaiveDateTime::parse_from_str(said, f).ok())
        .or_else(|| NaiveDate::parse_from_str(said, "%Y-%m-%d").ok().and_then(|d| d.and_hms_opt(0, 0, 0)))
}

/// A time as `DateTime.TryParse` reads it with `AssumeUniversal | AdjustToUniversal`: a zone said is honoured, none is UTC.
pub(crate) fn parse_utc(said: &str) -> Option<DateTime<Utc>> {
    let said = said.trim();
    if said.is_empty() {
        return None;
    }
    if let Ok(at) = DateTime::parse_from_rfc3339(said) {
        return Some(at.with_timezone(&Utc));
    }
    if let Ok(at) = DateTime::parse_from_str(said, "%Y-%m-%d %H:%M:%S%.f%:z") {
        return Some(at.with_timezone(&Utc));
    }
    if let Some(stripped) = said.strip_suffix('Z').or_else(|| said.strip_suffix('z'))
        && let Some(n) = naive(stripped.trim_end())
    {
        return Some(Utc.from_utc_datetime(&n));
    }
    naive(said).map(|n| Utc.from_utc_datetime(&n))
}

/// A time with no zone, taken as this machine's local time, in UTC (`AssumeLocal | AdjustToUniversal`).
pub(crate) fn parse_local(said: &str) -> Option<DateTime<Utc>> {
    let said = said.trim();
    if said.is_empty() {
        return None;
    }
    if let Ok(at) = DateTime::parse_from_rfc3339(said) {
        return Some(at.with_timezone(&Utc));
    }
    let n = naive(said)?;
    Local.from_local_datetime(&n).earliest().map(|at| at.with_timezone(&Utc))
}

/// The first JSON value of a line, as `Utf8JsonReader` + `JsonDocument.ParseValue` read it.
pub(crate) fn first_value(line: &[u8]) -> Option<Value> {
    serde_json::Deserializer::from_slice(line).into_iter::<Value>().next()?.ok()
}

pub(crate) fn as_i32(v: &Value) -> Option<i32> {
    v.as_i64().and_then(|n| i32::try_from(n).ok())
}

/// A string property of an object, and empty for anything that is not one.
pub(crate) fn text<'a>(e: &'a Value, name: &str) -> &'a str {
    e.get(name).and_then(Value::as_str).unwrap_or("")
}

/// The length of a string in UTF-16 code units, as .NET counts it.
pub(crate) fn utf16_len(s: &str) -> usize {
    s.chars().map(char::len_utf16).sum()
}

/// The longest prefix of `s` that is at most `most` UTF-16 code units, never cutting a character.
pub(crate) fn utf16_prefix(s: &str, most: usize) -> &str {
    let mut units = 0;
    for (i, c) in s.char_indices() {
        units += c.len_utf16();
        if units > most {
            return &s[..i];
        }
    }
    s
}

/// The rest of `s` after its first `skip` UTF-16 code units.
pub(crate) fn utf16_suffix(s: &str, skip: usize) -> &str {
    let head = utf16_prefix(s, skip);
    &s[head.len()..]
}

/// `OrdinalIgnoreCase` order, which compares upper-cased characters.
pub(crate) fn cmp_ignore_case(a: &str, b: &str) -> std::cmp::Ordering {
    a.chars().flat_map(char::to_uppercase).cmp(b.chars().flat_map(char::to_uppercase))
}

pub(crate) fn eq_ignore_case(a: &str, b: &str) -> bool {
    cmp_ignore_case(a, b) == std::cmp::Ordering::Equal
}

/// The file name of a Windows path, as `Path.GetFileName` gives it.
pub(crate) fn file_name(path: &str) -> &str {
    let tail = path.rsplit(['\\', '/']).next().unwrap_or(path);
    let bytes = tail.as_bytes();
    if bytes.len() >= 2 && bytes[1] == b':' && bytes[0].is_ascii_alphabetic() { &tail[2..] } else { tail }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::agy_watch::AgyWatch;
    use serde_json::{Map, json};
    use std::collections::HashMap;

    pub(crate) const TALK: &str = "11111111-2222-4333-8444-555555555555";
    const HELPER: &str = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";
    const OTHER: &str = "99999999-8888-4777-8666-555555555555";

    pub(crate) fn asked(index: i32, at: &str, words: &str) -> String {
        json!({
            "step_index": index, "source": "USER_EXPLICIT", "type": "USER_INPUT", "status": "DONE", "created_at": at,
            "content": format!("<USER_REQUEST>\n{words}\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nThe current local time is: somewhen.\n</ADDITIONAL_METADATA>"),
        })
        .to_string()
    }

    pub(crate) fn planned(index: i32, at: &str, content: &str, thinking: &str, calls: &[(&str, &str, &str)]) -> String {
        let mut step = Map::new();
        step.insert("step_index".into(), json!(index));
        step.insert("source".into(), json!("MODEL"));
        step.insert("type".into(), json!("PLANNER_RESPONSE"));
        step.insert("status".into(), json!("DONE"));
        step.insert("created_at".into(), json!(at));
        step.insert("model".into(), json!("some-model"));
        if !thinking.is_empty() {
            step.insert("thinking".into(), json!(thinking));
        }
        if !content.is_empty() {
            step.insert("content".into(), json!(content));
        }
        if !calls.is_empty() {
            let made: Vec<Value> = calls.iter().map(|(n, a, v)| json!({ "name": n, "args": { *a: v } })).collect();
            step.insert("tool_calls".into(), Value::Array(made));
        }
        Value::Object(step).to_string()
    }

    pub(crate) fn calling(index: i32, at: &str, name: &str, args: &[(&str, &str)]) -> String {
        let mut given = Map::new();
        for (k, v) in args {
            given.insert((*k).to_string(), json!(v));
        }
        json!({
            "step_index": index, "source": "MODEL", "type": "PLANNER_RESPONSE", "status": "DONE", "created_at": at, "model": "some-model",
            "tool_calls": [{ "name": name, "args": given }],
        })
        .to_string()
    }

    pub(crate) fn outcome(index: i32, at: &str, content: &str, status: &str) -> String {
        json!({ "step_index": index, "source": "MODEL", "type": "GENERIC", "status": status, "created_at": at, "content": content }).to_string()
    }

    pub(crate) fn notice(index: i32, at: &str, content: &str) -> String {
        json!({ "step_index": index, "source": "SYSTEM", "type": "SYSTEM_MESSAGE", "status": "DONE", "created_at": at, "content": content }).to_string()
    }

    pub(crate) fn member(conversation: &str, role: &str, wake: &str, killed: bool, desired: &str) -> Value {
        json!({
            "conversation_id": conversation, "role": role, "desired_state": desired, "desired_model": "some-model", "applied_model": "some-model",
            "workspace_mode": "inherit", "phase": "RUNNING", "wake_mode": wake, "wait_since": 0, "last_read_seq": 0, "last_nudged_seq": 0,
            "last_park_blocked_seq": 0, "killed": killed, "model": "some-model",
        })
    }

    pub(crate) fn worker(conversation: &str) -> Value {
        member(conversation, "worker", "working", false, "RUNNING")
    }

    pub(crate) fn post(seq: i64, agent: &str, text: &str, time: &str) -> String {
        json!({ "seq": seq, "agent": agent, "text": text, "time": time, "kind": "post", "request_id": format!("00000000-0000-4000-8000-0000000000{seq:02}") }).to_string()
    }

    pub(crate) struct Brain {
        pub dir: tempfile::TempDir,
    }

    impl Brain {
        pub fn new() -> Self {
            Self { dir: tempfile::tempdir().expect("temp dir") }
        }

        pub fn root(&self) -> PathBuf {
            self.dir.path().to_path_buf()
        }

        pub fn disk(&self) -> AgyDisk {
            AgyDisk::at(self.root())
        }

        pub fn kept(&self, conversation: &str, under: &[&str]) -> PathBuf {
            let mut p = self.root().join(conversation).join(".system_generated");
            for u in under {
                p = p.join(u);
            }
            p
        }

        pub fn transcript(&self, conversation: &str, text: &str) {
            std::fs::create_dir_all(self.kept(conversation, &["logs"])).unwrap();
            std::fs::write(self.kept(conversation, &["logs", "transcript.jsonl"]), text).unwrap();
        }

        pub fn append(&self, path: &Path, text: &str) {
            use std::io::Write;
            let mut f = std::fs::OpenOptions::new().append(true).create(true).open(path).unwrap();
            f.write_all(text.as_bytes()).unwrap();
        }

        pub fn subagent(&self, conversation: &str, id: &str, role: &str, spawn: i32, state: &str) {
            std::fs::create_dir_all(self.kept(conversation, &["subagents"])).unwrap();
            std::fs::write(
                self.kept(conversation, &["subagents", &format!("{id}.json")]),
                format!("{{\"conversationId\":\"{id}\", \"subagentDescriptor\":{{\"typeName\":\"self\", \"role\":\"{role}\"}}, \"state\":\"{state}\", \"spawnStepIndex\":{spawn}}}"),
            )
            .unwrap();
        }

        pub fn roster(&self, coordinator: &str, title: &str, members: &[(&str, Value)]) {
            std::fs::create_dir_all(self.kept(coordinator, &["swarm"])).unwrap();
            let mut all = Map::new();
            for (name, m) in members {
                all.insert((*name).to_string(), m.clone());
            }
            std::fs::write(self.kept(coordinator, &["swarm", "members.json"]), json!({ "title": title, "members": all }).to_string()).unwrap();
        }

        pub fn board(&self, coordinator: &str, text: &str) {
            std::fs::create_dir_all(self.kept(coordinator, &["swarm"])).unwrap();
            std::fs::write(self.kept(coordinator, &["swarm", "board.jsonl"]), text).unwrap();
        }

        pub fn coordinated(&self, workers: &[(&str, Value)]) {
            self.transcript(TALK, &format!("{}\n", asked(0, "2026-03-04T10:00:05Z", "start a swarm")));
            let mut all = vec![("coordinator", member(TALK, "coordinator", "mentions", false, "RUNNING"))];
            all.extend(workers.iter().cloned());
            self.roster(TALK, "Made-up swarm", &all);
        }
    }

    fn utc(y: i32, mo: u32, d: u32, h: u32, mi: u32, s: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(y, mo, d, h, mi, s).unwrap()
    }

    fn s0() -> DateTime<Utc> {
        utc(2026, 3, 4, 10, 0, 0)
    }

    fn secs(n: i64) -> chrono::TimeDelta {
        chrono::TimeDelta::seconds(n)
    }

    fn local_board_time(h: u32, m: u32, s: u32) -> DateTime<Utc> {
        Local.with_ymd_and_hms(2026, 3, 4, h, m, s).earliest().unwrap().with_timezone(&Utc)
    }

    // ---- a step ----

    #[test]
    fn a_step_is_read_with_its_time_its_words_and_its_calls() {
        let asked = AgyStep::parse(asked(0, "2026-03-04T10:00:05Z", "count the files").as_bytes()).unwrap();
        assert_eq!((asked.index, asked.kind.as_str(), asked.at), (0, AgyStep::USER_INPUT, Some(utc(2026, 3, 4, 10, 0, 5))));
        assert!(asked.content.contains("count the files"));

        let planned = AgyStep::parse(
            planned(1, "2026-03-04T10:00:06Z", "", "I will list them.", &[("run_command", "CommandLine", "\"dir /b\""), ("view_file", "AbsolutePath", "C:\\x.txt")]).as_bytes(),
        )
        .unwrap();
        assert_eq!((planned.thinking.as_str(), planned.content.as_str()), ("I will list them.", ""));
        let calls: Vec<(&str, &str)> = planned.calls.iter().map(|c| (c.name.as_str(), c.args[0].1.as_str())).collect();
        assert_eq!(calls, vec![("run_command", "dir /b"), ("view_file", "C:\\x.txt")]);
    }

    #[test]
    fn what_is_not_a_step_is_none() {
        for line in ["", "not json", "[1,2]", "{\"step_index\":3}", "{\"type\":7}"] {
            assert!(AgyStep::parse(line.as_bytes()).is_none(), "{line}");
        }
    }

    #[test]
    fn a_step_with_no_time_that_reads_has_none() {
        assert!(AgyStep::parse(b"{\"type\":\"GENERIC\",\"created_at\":\"lately\"}").unwrap().at.is_none());
        assert_eq!(AgyStep::parse(b"{\"type\":\"GENERIC\"}").unwrap().index, -1);
    }

    // ---- the transcript ----

    #[test]
    fn a_transcript_is_read_a_whole_line_at_a_time_from_where_the_last_look_ended() {
        let brain = Brain::new();
        let disk = brain.disk();
        let first = asked(0, "2026-03-04T10:00:05Z", "hello") + "\n";
        let second = planned(1, "2026-03-04T10:00:06Z", "hi", "", &[]) + "\n";
        let third = planned(2, "2026-03-04T10:00:09Z", "still here", "", &[]);
        brain.transcript(TALK, &format!("{first}{second}{}", &third[..20]));
        let mut at = 0;
        assert_eq!(disk.since(TALK, &mut at).iter().map(|s| s.index).collect::<Vec<_>>(), vec![0, 1]);
        assert_eq!(at as usize, first.len() + second.len());
        assert!(disk.since(TALK, &mut at).is_empty());
        assert_eq!(at as usize, first.len() + second.len());

        brain.transcript(TALK, &format!("{first}{second}{third}\n"));
        assert_eq!(disk.since(TALK, &mut at).iter().map(|s| s.index).collect::<Vec<_>>(), vec![2]);
        assert!(disk.since(TALK, &mut at).is_empty());
        assert_eq!(AgentDisk::steps(&disk, TALK).iter().map(|s| s.index).collect::<Vec<_>>(), vec![0, 1, 2]);
    }

    #[test]
    fn a_line_that_is_not_a_step_is_passed_over_and_the_rest_is_read() {
        let brain = Brain::new();
        brain.transcript(TALK, &format!("{}\nnot a step\n{}\n", asked(0, "2026-03-04T10:00:05Z", "hello"), planned(2, "2026-03-04T10:00:06Z", "hi", "", &[])));
        assert_eq!(AgentDisk::steps(&brain.disk(), TALK).iter().map(|s| s.index).collect::<Vec<_>>(), vec![0, 2]);
    }

    #[test]
    fn only_a_conversation_id_is_ever_made_into_a_path() {
        let talk_up = format!("..\\{TALK}");
        for id in ["..", talk_up.as_str(), "C:", "", "ses_e2ae77411ffe3oE5bZaI08qWmI"] {
            let brain = Brain::new();
            brain.transcript(TALK, &format!("{}\n", asked(0, "2026-03-04T10:00:05Z", "hello")));
            let stray = brain.root().join(".system_generated").join("logs");
            std::fs::create_dir_all(&stray).unwrap();
            std::fs::copy(brain.kept(TALK, &["logs", "transcript.jsonl"]), stray.join("transcript.jsonl")).unwrap();
            for folder in [brain.root().join(".system_generated").join("subagents"), brain.kept(TALK, &["subagents"])] {
                std::fs::create_dir_all(&folder).unwrap();
                std::fs::write(
                    folder.join(format!("{HELPER}.json")),
                    format!("{{\"conversationId\":\"{HELPER}\", \"state\":\"SUBAGENT_STATE_ALIVE\", \"spawnStepIndex\":1}}"),
                )
                .unwrap();
            }
            let disk = AgyDisk::at(brain.root().join(TALK));
            assert!(AgentDisk::steps(&disk, id).is_empty(), "{id}");
            assert!(disk.subagents(id).is_empty(), "{id}");
            assert!(!AgyDisk::is_conversation(id), "{id}");
        }
    }

    #[test]
    fn a_conversation_with_nothing_on_disk_has_no_steps_and_no_subagents() {
        let brain = Brain::new();
        let disk = brain.disk();
        assert!(AgentDisk::steps(&disk, TALK).is_empty());
        assert!(disk.subagents(TALK).is_empty());
        assert!(AgentDisk::steps(&AgyDisk::at(brain.root().join("nowhere")), TALK).is_empty());
    }

    // ---- subagents ----

    #[test]
    fn subagents_are_the_ones_the_conversation_started_in_the_order_it_started_them() {
        let brain = Brain::new();
        std::fs::create_dir_all(brain.kept(TALK, &["subagents"])).unwrap();
        let entry = |id: &str, role: &str, spawn: i32, state: &str| {
            format!(
                "{{\"conversationId\":\"{id}\", \"subagentDescriptor\":{{\"typeName\":\"self\", \"role\":\"{role}\"}}, \"state\":\"{state}\", \"spawnStepIndex\":{spawn}, \"workspaceUris\":[\"file:///C:/somewhere\"]}}"
            )
        };
        let write = |name: &str, text: String| std::fs::write(brain.kept(TALK, &["subagents", name]), text).unwrap();
        write(&format!("{OTHER}.json"), entry(OTHER, "Second", 9, "SUBAGENT_STATE_KILLED"));
        write(&format!("{HELPER}.json"), entry(HELPER, "First", 2, "SUBAGENT_STATE_ALIVE"));
        write("half.json", format!("{{\"conversationId\":\"{HELPER}"));
        write("elsewhere.json", entry("..\\\\..\\\\x", "Nobody", 1, "SUBAGENT_STATE_ALIVE"));
        write("notes.txt", "not one".to_string());

        let found: Vec<_> = brain
            .disk()
            .subagents(TALK)
            .into_iter()
            .map(|s| (s.id, s.role, s.type_name, s.state, s.spawn_step))
            .collect();
        assert_eq!(
            found,
            vec![
                (HELPER.to_string(), "First".to_string(), "self".to_string(), "SUBAGENT_STATE_ALIVE".to_string(), 2),
                (OTHER.to_string(), "Second".to_string(), "self".to_string(), "SUBAGENT_STATE_KILLED".to_string(), 9),
            ]
        );
    }

    // ---- what the subagents write, a look at a time ----

    #[test]
    fn a_subagent_that_appears_while_watching_is_told_of_once_and_then_only_what_it_writes() {
        let brain = Brain::new();
        let mut watch = AgyWatch::new(brain.disk());
        brain.transcript(TALK, &format!("{}\n", asked(0, "2026-03-04T10:00:05Z", "delegate")));
        assert!(watch.look(TALK, Utc::now()).is_none());
        assert!(watch.look(TALK, Utc::now()).is_none());

        brain.subagent(TALK, HELPER, "File Lister", 2, "SUBAGENT_STATE_ALIVE");
        brain.transcript(HELPER, &format!("{}\n", notice(0, "2026-03-04T10:00:06Z", "your task")));
        let appeared = watch.look(TALK, Utc::now()).unwrap();
        assert_eq!(appeared.conversation, TALK);
        assert_eq!(appeared.subagents.len(), 1);
        let one = &appeared.subagents[0];
        assert_eq!(
            (one.subagent.id.as_str(), one.subagent.role.as_str(), one.subagent.state.as_str(), one.subagent.spawn_step, one.steps.len()),
            (HELPER, "File Lister", "SUBAGENT_STATE_ALIVE", 2, 1)
        );
        assert!(watch.look(TALK, Utc::now()).is_none());

        let step = planned(1, "2026-03-04T10:00:08Z", "Working.", "", &[]);
        let path = brain.kept(HELPER, &["logs", "transcript.jsonl"]);
        brain.append(&path, &step[..15]);
        assert!(watch.look(TALK, Utc::now()).is_none());
        brain.append(&path, &format!("{}\n", &step[15..]));
        let news = watch.look(TALK, Utc::now()).unwrap();
        assert_eq!(news.subagents[0].steps.iter().map(|s| s.index).collect::<Vec<_>>(), vec![1]);
        assert!(watch.look(TALK, Utc::now()).is_none());

        brain.subagent(TALK, HELPER, "File Lister", 2, "SUBAGENT_STATE_KILLED");
        let killed = watch.look(TALK, Utc::now()).unwrap();
        assert_eq!((killed.subagents[0].subagent.state.as_str(), killed.subagents[0].steps.len()), ("SUBAGENT_STATE_KILLED", 0));
        assert!(watch.look(TALK, Utc::now()).is_none());
    }

    #[test]
    fn subagents_already_there_at_the_first_look_belong_to_an_earlier_process_and_are_left_alone() {
        let brain = Brain::new();
        brain.subagent(TALK, HELPER, "File Lister", 2, "SUBAGENT_STATE_ALIVE");
        brain.transcript(HELPER, &format!("{}\n", notice(0, "2026-03-04T10:00:06Z", "your task")));
        let mut watch = AgyWatch::new(brain.disk());
        assert!(watch.look(TALK, Utc::now()).is_none());
        brain.append(&brain.kept(HELPER, &["logs", "transcript.jsonl"]), &format!("{}\n", planned(1, "2026-03-04T10:00:08Z", "Working.", "", &[])));
        assert!(watch.look(TALK, Utc::now()).is_none());
        brain.subagent(TALK, OTHER, "Second", 9, "SUBAGENT_STATE_ALIVE");
        assert_eq!(watch.look(TALK, Utc::now()).unwrap().subagents[0].subagent.id, OTHER);

        const ELSEWHERE: &str = "12121212-3434-4565-8787-909090909090";
        brain.subagent(ELSEWHERE, OTHER, "Second", 1, "SUBAGENT_STATE_ALIVE");
        assert!(watch.look(ELSEWHERE, Utc::now()).is_none());
        assert!(watch.look(TALK, Utc::now()).is_none());
        assert!(watch.look(TALK, Utc::now()).is_none());
        assert!(watch.look("not a conversation", Utc::now()).is_none());
        assert!(watch.look("", Utc::now()).is_none());
    }

    const PARSER: &str = "c1c1c1c1-0000-4000-8000-000000000001";
    const DOCS: &str = "c2c2c2c2-0000-4000-8000-000000000002";
    const VERIFIER: &str = "c3c3c3c3-0000-4000-8000-000000000003";

    #[test]
    fn a_swarms_posts_are_told_of_once_each_in_order_from_the_first_look_and_one_half_written_waits() {
        let brain = Brain::new();
        brain.coordinated(&[("parser", worker(PARSER))]);
        brain.board(
            TALK,
            &format!("{}\n{}\n", post(1, "coordinator", "**Brief**\nparse it", "2026-03-04 11:00:05"), post(2, "parser", "on it", "2026-03-04 11:01:00")),
        );
        let mut watch = AgyWatch::new(brain.disk());
        let first = watch.look(TALK, s0()).unwrap().swarm.unwrap();
        let posts: Vec<(i64, &str, &str)> = first.posts.iter().map(|p| (p.seq, p.agent.as_str(), p.text.as_str())).collect();
        assert_eq!(posts, vec![(1, "coordinator", "**Brief**\nparse it"), (2, "parser", "on it")]);
        assert_eq!(first.posts[0].at, Some(local_board_time(11, 0, 5)));
        assert!(watch.look(TALK, s0() + secs(1)).is_none());

        let third = post(3, "coordinator", "@parser next", "2026-03-04 11:02:00");
        let board = brain.kept(TALK, &["swarm", "board.jsonl"]);
        brain.append(&board, &third[..20]);
        assert!(watch.look(TALK, s0() + secs(2)).is_none());
        brain.append(&board, &format!("{}\n", &third[20..]));
        let next = watch.look(TALK, s0() + secs(3)).unwrap().swarm.unwrap();
        assert_eq!(next.posts.iter().map(|p| p.seq).collect::<Vec<_>>(), vec![3]);
        assert!(next.members.is_none());

        brain.board(TALK, &format!("{}\n{}\n", post(1, "coordinator", "x", "2026-03-04 11:00:05"), post(3, "coordinator", "y", "2026-03-04 11:02:00")));
        assert!(watch.look(TALK, s0() + secs(4)).is_none());
        brain.append(&board, &format!("{}\n", post(4, "parser", "z", "2026-03-04 11:03:00")));
        assert_eq!(watch.look(TALK, s0() + secs(5)).unwrap().swarm.unwrap().posts.iter().map(|p| p.seq).collect::<Vec<_>>(), vec![4]);
        assert_eq!(AgentDisk::swarm(&brain.disk(), TALK).unwrap().posts.iter().map(|p| p.seq).collect::<Vec<_>>(), vec![1, 3, 4]);
    }

    #[test]
    fn a_swarms_roster_leaves_the_coordinator_out_and_is_told_of_only_when_what_it_shows_changes() {
        let brain = Brain::new();
        brain.coordinated(&[
            ("parser", worker(PARSER)),
            ("docs", member(DOCS, "worker", "mentions", false, "RUNNING")),
            ("lead", member(VERIFIER, "coordinator", "working", false, "RUNNING")),
        ]);
        brain.transcript(PARSER, &format!("{}\n", notice(0, "2026-03-04T10:00:06Z", "your brief")));
        let mut watch = AgyWatch::new(brain.disk());
        let roster = watch.look(TALK, s0()).unwrap().swarm.unwrap();
        assert_eq!(roster.title, "Made-up swarm");
        assert!(roster.posts.is_empty());
        let shown: Vec<_> = roster.members.unwrap().iter().map(|m| (m.name.clone(), m.role.clone(), m.state.clone(), m.steps)).collect();
        assert_eq!(
            shown,
            vec![
                ("docs".to_string(), "worker".to_string(), "waiting".to_string(), 0),
                ("parser".to_string(), "worker".to_string(), "working".to_string(), 1)
            ]
        );
        assert!(watch.look(TALK, s0() + secs(1)).is_none());

        let path = brain.kept(PARSER, &["logs", "transcript.jsonl"]);
        brain.append(
            &path,
            &format!("{}\n", planned(1, "2026-03-04T10:00:09Z", "", "**Reading the grammar**", &[("run_command", "toolSummary", "\"Print the grammar\"")])),
        );
        let members = watch.look(TALK, s0() + secs(2)).unwrap().swarm.unwrap().members.unwrap();
        let moved = members.iter().find(|m| m.name == "parser").unwrap();
        assert_eq!((moved.state.as_str(), moved.activity.as_str(), moved.steps), ("working", "Print the grammar", 2));
        brain.append(
            &path,
            &format!(
                "{}\n{}\n{}\n",
                outcome(2, "2026-03-04T10:00:10Z", "grammar", "DONE"),
                planned(3, "2026-03-04T10:00:11Z", "", "Weighing it.\n\n**Choosing a parser**\n\nRecursive descent fits.", &[]),
                notice(4, "2026-03-04T10:00:12Z", "a task ended")
            ),
        );
        let members = watch.look(TALK, s0() + secs(3)).unwrap().swarm.unwrap().members.unwrap();
        let thinking = members.iter().find(|m| m.name == "parser").unwrap();
        assert_eq!((thinking.state.as_str(), thinking.activity.as_str(), thinking.steps), ("working", "Choosing a parser", 5));
        assert!(watch.look(TALK, s0() + secs(4)).is_none());
    }

    #[test]
    fn a_member_is_working_until_its_run_stops_on_a_reply_or_on_a_wait_that_is_done() {
        let brain = Brain::new();
        let steps = |lines: &[String]| lines.join("\n") + "\n";
        const REPLIER: &str = "d1d1d1d1-0000-4000-8000-000000000001";
        const PARKED: &str = "d2d2d2d2-0000-4000-8000-000000000002";
        const BACKGROUND: &str = "d3d3d3d3-0000-4000-8000-000000000003";
        const STILL_WAITING: &str = "d4d4d4d4-0000-4000-8000-000000000004";
        const BUSY: &str = "d5d5d5d5-0000-4000-8000-000000000005";
        const WOKEN: &str = "d6d6d6d6-0000-4000-8000-000000000006";
        const FAILING: &str = "d7d7d7d7-0000-4000-8000-000000000007";
        const ERRED: &str = "d8d8d8d8-0000-4000-8000-000000000008";
        const BAD_WAIT: &str = "dadadada-0000-4000-8000-00000000000a";
        const SUMMARISED: &str = "d9d9d9d9-0000-4000-8000-000000000009";
        brain.transcript(
            REPLIER,
            &steps(&[
                notice(0, "2026-03-04T10:00:00Z", "brief"),
                planned(1, "2026-03-04T10:00:01Z", "", "", &[("run_command", "CommandLine", "\"build\"")]),
                outcome(2, "2026-03-04T10:00:02Z", "ok", "DONE"),
                planned(3, "2026-03-04T10:00:03Z", "Built.", "", &[]),
            ]),
        );
        brain.transcript(
            PARKED,
            &steps(&[
                notice(0, "2026-03-04T10:00:00Z", "brief"),
                planned(1, "2026-03-04T10:00:01Z", "", "", &[("swarm_wait", "since", "\"2\"")]),
                outcome(2, "2026-03-04T10:00:02Z", "woken", "DONE"),
            ]),
        );
        let two_calls =
            |i: i32| planned(i, "2026-03-04T10:00:01Z", "", "", &[("run_command", "toolSummary", "\"Serve the docs\""), ("swarm_wait", "since", "\"2\"")]);
        brain.transcript(
            BACKGROUND,
            &steps(&[two_calls(0), outcome(1, "2026-03-04T10:00:02Z", "started", "RUNNING"), outcome(2, "2026-03-04T10:00:03Z", "woken", "DONE")]),
        );
        brain.transcript(STILL_WAITING, &steps(&[two_calls(0), outcome(1, "2026-03-04T10:00:02Z", "started", "RUNNING")]));
        brain.transcript(
            BUSY,
            &steps(&[
                notice(0, "2026-03-04T10:00:00Z", "brief"),
                planned(1, "2026-03-04T10:00:01Z", "", "**Reading the lexer**", &[("view_file", "AbsolutePath", "\"C:\\\\src\\\\lexer.rs\"")]),
            ]),
        );
        brain.transcript(
            WOKEN,
            &steps(&[
                planned(0, "2026-03-04T10:00:01Z", "", "", &[("swarm_wait", "since", "\"2\"")]),
                outcome(1, "2026-03-04T10:00:02Z", "woken", "DONE"),
                notice(2, "2026-03-04T10:00:03Z", "a background task finished"),
            ]),
        );
        brain.transcript(
            FAILING,
            &steps(&[planned(0, "2026-03-04T10:00:01Z", "", "", &[("run_command", "CommandLine", "\"test\"")]), outcome(1, "2026-03-04T10:00:02Z", "exit 1", "ERROR")]),
        );
        brain.transcript(
            ERRED,
            &steps(&[
                planned(0, "2026-03-04T10:00:01Z", "", "", &[("run_command", "CommandLine", "\"test\"")]),
                json!({ "step_index": 1, "source": "SYSTEM", "type": "ERROR_MESSAGE", "status": "DONE", "created_at": "2026-03-04T10:00:02Z", "error": "quota" }).to_string(),
            ]),
        );
        brain.transcript(
            BAD_WAIT,
            &steps(&[
                planned(0, "2026-03-04T10:00:01Z", "", "", &[("swarm_wait", "since", "\"2\"")]),
                outcome(1, "2026-03-04T10:00:02Z", "invalid since", "ERROR"),
            ]),
        );
        brain.transcript(
            SUMMARISED,
            &steps(&[planned(0, "2026-03-04T10:00:01Z", "", "**Planning**", &[("run_command", "toolSummary", "\"Build the `parser`  crate\"")])]),
        );
        brain.coordinated(&[
            ("replier", worker(REPLIER)),
            ("parked", worker(PARKED)),
            ("background", worker(BACKGROUND)),
            ("stillwaiting", worker(STILL_WAITING)),
            ("busy", worker(BUSY)),
            ("summarised", worker(SUMMARISED)),
            ("badwait", worker(BAD_WAIT)),
            ("woken", member(WOKEN, "worker", "mentions", false, "RUNNING")),
            ("failing", worker(FAILING)),
            ("erred", worker(ERRED)),
            ("killed", member(VERIFIER, "worker", "working", true, "RUNNING")),
            ("ended", member(DOCS, "worker", "working", false, "KILLED")),
            ("unwritten", member("e1e1e1e1-0000-4000-8000-000000000001", "worker", "mentions", false, "RUNNING")),
            ("starting", worker("e2e2e2e2-0000-4000-8000-000000000002")),
        ]);

        let members: HashMap<String, _> = AgentDisk::swarm(&brain.disk(), TALK).unwrap().members.unwrap().into_iter().map(|m| (m.name.clone(), m)).collect();
        let state = |n: &str| (members[n].state.clone(), members[n].activity.clone());
        assert_eq!(state("replier"), ("waiting".into(), "".into()));
        assert_eq!(members["parked"].state, "waiting");
        assert_eq!(members["background"].state, "waiting");
        assert_eq!(members["badwait"].state, "working");
        assert_eq!(state("stillwaiting"), ("working".into(), "".into()));
        assert_eq!((state("busy"), members["busy"].steps), (("working".into(), "Read lexer.rs".into()), 2));
        assert_eq!(state("summarised"), ("working".into(), "Build the parser crate".into()));
        assert_eq!(state("woken"), ("working".into(), "".into()));
        assert_eq!((members["killed"].state.as_str(), members["ended"].state.as_str()), ("killed", "killed"));
        assert_eq!((members["unwritten"].state.as_str(), members["starting"].state.as_str()), ("waiting", "working"));
        assert!(members["erred"].failed);
        assert!(members["failing"].failed);
        assert!(!members["busy"].failed);
        let mut watch = AgyWatch::new(brain.disk());
        let failing = |m: Vec<crate::agy_swarm::AgyMember>| m.into_iter().find(|m| m.name == "failing").unwrap().failed;
        assert!(!failing(watch.look(TALK, utc(2026, 3, 4, 10, 0, 30)).unwrap().swarm.unwrap().members.unwrap()));
        assert!(failing(watch.look(TALK, utc(2026, 3, 4, 10, 1, 5)).unwrap().swarm.unwrap().members.unwrap()));
    }

    #[test]
    fn only_a_member_seen_writing_by_this_process_is_heard_from() {
        let brain = Brain::new();
        brain.coordinated(&[("parser", worker(PARSER))]);
        brain.transcript(PARSER, &format!("{}\n", notice(0, "2026-03-04T10:00:06Z", "your brief")));
        let mut watch = AgyWatch::new(brain.disk());
        assert!(watch.look(TALK, s0()).unwrap().swarm.unwrap().members.unwrap()[0].heard_at.is_none());
        brain.append(&brain.kept(PARSER, &["logs", "transcript.jsonl"]), &format!("{}\n", planned(1, "2026-03-04T10:00:09Z", "", "Looking.", &[])));
        assert_eq!(watch.look(TALK, s0() + secs(5)).unwrap().swarm.unwrap().members.unwrap()[0].heard_at, Some(s0() + secs(5)));
        brain.coordinated(&[("parser", worker(PARSER)), ("docs", worker(DOCS))]);
        let both: HashMap<String, _> = watch.look(TALK, s0() + secs(9)).unwrap().swarm.unwrap().members.unwrap().into_iter().map(|m| (m.name.clone(), m)).collect();
        assert_eq!((both["parser"].heard_at, both["docs"].heard_at), (Some(s0() + secs(5)), Some(s0() + secs(9))));
        assert!(AgentDisk::swarm(&brain.disk(), TALK).unwrap().members.unwrap().iter().all(|m| m.heard_at.is_none()));
    }

    #[test]
    fn what_is_half_written_or_missing_is_passed_over_and_the_rest_is_read() {
        let brain = Brain::new();
        let mut watch = AgyWatch::new(brain.disk());
        brain.transcript(TALK, &format!("{}\n", asked(0, "2026-03-04T10:00:05Z", "start a swarm")));
        assert!(watch.look(TALK, s0()).is_none());
        assert!(AgentDisk::swarm(&brain.disk(), TALK).is_none());
        brain.board(TALK, &format!("not json\n{{\"agent\":\"coordinator\",\"text\":\"no seq\"}}\n{}\n[1]\n", post(1, "coordinator", "brief", "sometime")));
        let posts = watch.look(TALK, s0() + secs(1)).unwrap().swarm.unwrap();
        assert_eq!(posts.posts.len(), 1);
        assert_eq!((posts.posts[0].seq, posts.posts[0].at), (1, None));
        assert!(posts.members.is_none());
        std::fs::write(brain.kept(TALK, &["swarm", "members.json"]), format!("{{\"title\":\"Made-up swarm\",\"members\":{{\"parser\":{{\"conversation_id\":\"{PARSER}")).unwrap();
        assert!(watch.look(TALK, s0() + secs(2)).is_none());
        brain.coordinated(&[("parser", worker(PARSER)), ("odd", member("..\\..\\x", "worker", "mentions", false, "RUNNING")), ("docs", worker(DOCS))]);
        let half = planned(1, "2026-03-04T10:00:09Z", "", "Looking.", &[]);
        brain.transcript(PARSER, &format!("{}\n{}", notice(0, "2026-03-04T10:00:06Z", "your brief"), &half[..30]));
        let members: HashMap<String, _> = watch.look(TALK, s0() + secs(3)).unwrap().swarm.unwrap().members.unwrap().into_iter().map(|m| (m.name.clone(), m)).collect();
        assert_eq!((members["parser"].steps, members["parser"].state.as_str()), (1, "working"));
        assert_eq!((members["odd"].steps, members["odd"].state.as_str()), (0, "waiting"));
        assert_eq!((members["docs"].steps, members["docs"].state.as_str()), (0, "working"));
        std::fs::write(brain.kept(TALK, &["swarm", "members.json"]), "[1,2]").unwrap();
        assert!(watch.look(TALK, s0() + secs(4)).is_none());
        assert!(AgentDisk::swarm(&brain.disk(), TALK).unwrap().members.is_none());
    }

    #[test]
    fn ticks_round_trip_and_format_as_dotnet_does() {
        let at = utc(2026, 3, 4, 10, 0, 5) + chrono::TimeDelta::nanoseconds(1_234_500);
        assert_eq!(from_ticks(ticks_of(at)), Some(at));
        assert_eq!(round_trip(at), "2026-03-04T10:00:05.0012345Z");
        assert_eq!(ticks_of(DateTime::<Utc>::UNIX_EPOCH), UNIX_EPOCH_TICKS);
    }
}
