//! Read-only live view of an Antigravity swarm for the deck's desktop browser and paired phones
//! (`/swarm board` and `Alt+S`), ported from `Host/AgySwarmBoard.cs`.
//!
//! Reads only the coordinator's `swarm/` folder and its members' transcripts on disk, so it works on
//! already-running AGY chats without restarting their host or disturbing a live swarm.

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use chrono::{DateTime, Utc};
use regex::Regex;
use serde_json::{Map, Value, json};

use crate::agy_disk::{AgyCall, AgyDisk, AgyStep, FileStamp, cmp_ignore_case, eq_ignore_case, from_ticks, round_trip, text, utf16_len, utf16_prefix};
use crate::agy_swarm::{AgyPost, AgyRoster, AgyRosterEntry, AgySwarmReader, WORKING};

const MAX_POSTS: usize = 400;
const MAX_MEMBER_STEPS: usize = 150;
const MAX_STEP_TEXT: usize = 12 * 1024;
const MAX_CALL_RESULT: usize = 4 * 1024;
const MAX_MEMBER_PAYLOAD_CHARS: usize = 240 * 1024;

fn done_mark() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)(?:^|\s)\[done\](?:\s|$|[.,:;!?])").expect("valid regex"))
}

fn user_request() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"<USER_REQUEST>\s*([\s\S]*?)\s*</USER_REQUEST>").expect("valid regex"))
}

fn name_copy() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(.+)-\d+$").expect("valid regex"))
}

/// The brain folder the board reads: `SD_AGY_BRAIN` when set, else Antigravity's own.
pub fn default_disk() -> AgyDisk {
    match std::env::var("SD_AGY_BRAIN") {
        Ok(dir) if !dir.is_empty() => AgyDisk::at(dir),
        _ => AgyDisk::default(),
    }
}

/// JSON snapshot for the swarm coordinated by `conversation`. `{"exists":false,"etag":"none"}`
/// when no swarm folder exists yet, and `{"exists":true,"unchanged":true,"etag":"..."}` when
/// `if_none_match` matches every file's stat.
pub fn read_board(disk: &AgyDisk, conversation: &str, if_none_match: Option<&str>) -> String {
    read_board_at(disk, conversation, if_none_match, Utc::now())
}

fn stamp(s: FileStamp) -> String {
    format!("{}:{}", s.0, s.1)
}

fn mtime_of(s: FileStamp) -> Option<DateTime<Utc>> {
    if s.0 > 0 { from_ticks(s.0) } else { None }
}

fn matches(if_none_match: Option<&str>, etag: &str) -> bool {
    if_none_match.is_some_and(|m| !m.is_empty() && m == etag)
}

pub fn read_board_at(disk: &AgyDisk, conversation: &str, if_none_match: Option<&str>, now: DateTime<Utc>) -> String {
    if !AgyDisk::is_conversation(conversation) || !disk.has_swarm(conversation) {
        return json!({ "exists": false, "etag": "none" }).to_string();
    }
    let members_stamp = disk.swarm_stamp(conversation, "members.json");
    let board_stamp = disk.swarm_stamp(conversation, "board.jsonl");
    let plan_stamp = disk.swarm_stamp(conversation, "plan.json");

    let roster = disk.roster(conversation).unwrap_or(AgyRoster { title: String::new(), members: Vec::new() });
    let mut ordered: Vec<&AgyRosterEntry> = roster.members.iter().collect();
    ordered.sort_by(|a, b| {
        let rank = |m: &AgyRosterEntry| if m.role == "coordinator" { 0 } else { 1 };
        rank(a).cmp(&rank(b)).then_with(|| cmp_ignore_case(&a.name, &b.name))
    });

    let mut stamps = format!("{}|{}|{}", stamp(members_stamp), stamp(board_stamp), stamp(plan_stamp));
    let mut transcript_stamps: HashMap<String, FileStamp> = HashMap::new();
    for entry in &ordered {
        let st = disk.transcript_stamp(&entry.conversation);
        transcript_stamps.insert(format!("{}\n{}", entry.name, entry.conversation), st);
        stamps.push_str(&format!("|{}={}", entry.name, stamp(st)));
    }
    let stat_key = stamps;
    // A pending tool error settles after 60 s without any file changing, so its etag carries `:p` and bypasses the pure-stat shortcut.
    if matches(if_none_match, &stat_key) {
        return json!({ "exists": true, "unchanged": true, "etag": stat_key }).to_string();
    }

    let mut offset = 0;
    let mut seen = HashSet::new();
    let mut all_posts: Vec<AgyPost> = disk.posts(conversation, &mut offset).into_iter().filter(|p| !p.is_control && seen.insert(p.seq)).collect();
    all_posts.sort_by_key(|p| p.seq);

    let head = all_posts.last().map_or(0, |p| p.seq);
    let names: Vec<String> = ordered.iter().map(|e| e.name.clone()).collect();

    let key = |s: &str| s.chars().flat_map(char::to_uppercase).collect::<String>();
    let mut post_counts: HashMap<String, i64> = HashMap::new();
    let mut last_post_seq: HashMap<String, i64> = HashMap::new();
    let mut last_post_at: HashMap<String, DateTime<Utc>> = HashMap::new();
    let mut done_agents: HashSet<String> = HashSet::new();
    let mut channels = vec!["main".to_string()];
    let mut channel_set: HashSet<String> = HashSet::from([key("main")]);

    for post in &all_posts {
        let ch = if post.channel.is_empty() { "main" } else { post.channel.as_str() };
        if channel_set.insert(key(ch)) {
            channels.push(ch.to_string());
        }
        if post.agent.is_empty() {
            continue;
        }
        let agent = key(&post.agent);
        *post_counts.entry(agent.clone()).or_insert(0) += 1;
        last_post_seq.insert(agent.clone(), post.seq);
        if let Some(at) = post.at {
            last_post_at.insert(agent.clone(), at);
        }
        if done_mark().is_match(&post.text) {
            done_agents.insert(agent);
        } else if post.kind == "brief" {
            done_agents.remove(&agent);
        }
    }

    let mut any_pending = false;
    let mut member_dtos = Vec::with_capacity(ordered.len());
    for entry in &ordered {
        let st = transcript_stamps[&format!("{}\n{}", entry.name, entry.conversation)];
        let steps = disk.steps(&entry.conversation);
        let snap = AgySwarmReader::inspect(entry, &steps, now, mtime_of(st));
        any_pending |= snap.pending_failure;
        let unread = if entry.killed { 0 } else { (head - entry.last_read_seq).max(0) };
        let name = key(&entry.name);
        let done = entry.role != "coordinator" && done_agents.contains(&name) && snap.state != WORKING && !snap.failed;
        member_dtos.push(json!({
            "name": entry.name,
            "conversation": entry.conversation,
            "role": entry.role,
            "model": entry.model,
            "workspaceMode": entry.workspace_mode,
            "wakeMode": entry.wake_mode,
            "state": snap.state,
            "activity": snap.activity,
            "steps": snap.steps,
            "posts": post_counts.get(&name).copied().unwrap_or(0),
            "unread": unread,
            "lastPostSeq": last_post_seq.get(&name).copied().unwrap_or(0),
            "lastPostAt": last_post_at.get(&name).map(|at| round_trip(*at)),
            "failed": snap.failed,
            "failKind": snap.fail_kind,
            "failText": snap.fail_text,
            "done": done,
            "killed": entry.killed,
        }));
    }

    let etag = if any_pending { format!("{stat_key}:p") } else { stat_key };
    if matches(if_none_match, &etag) {
        return json!({ "exists": true, "unchanged": true, "etag": etag }).to_string();
    }

    let skipped = all_posts.len().saturating_sub(MAX_POSTS);
    let shown_posts: Vec<Value> = all_posts[skipped..]
        .iter()
        .map(|p| {
            let (mentions, all) = mentions_of(&p.text, &names);
            json!({
                "seq": p.seq,
                "agent": p.agent,
                "channel": if p.channel.is_empty() { "main" } else { p.channel.as_str() },
                "kind": p.kind,
                "text": p.text,
                "timestamp": p.at.map(round_trip),
                "mentions": mentions,
                "all": all,
            })
        })
        .collect();

    let plan = parse_plan(disk.swarm_plan_text(conversation).as_deref());

    json!({
        "exists": true,
        "unchanged": false,
        "etag": etag,
        "conversation": conversation,
        "title": roster.title,
        "head": head,
        "totalPosts": all_posts.len(),
        "omittedPosts": skipped,
        "channels": channels,
        "plan": plan,
        "members": member_dtos,
        "posts": shown_posts,
    })
    .to_string()
}

/// Read-only transcript snapshot for one member of `coordinator`'s swarm. None when `member` is
/// not listed in that swarm's roster.
pub fn read_member(disk: &AgyDisk, coordinator: &str, member: &str, if_none_match: Option<&str>) -> Option<String> {
    read_member_at(disk, coordinator, member, if_none_match, Utc::now())
}

pub fn read_member_at(disk: &AgyDisk, coordinator: &str, member: &str, if_none_match: Option<&str>, now: DateTime<Utc>) -> Option<String> {
    if !AgyDisk::is_conversation(coordinator) || !AgyDisk::is_conversation(member) {
        return None;
    }
    let roster = disk.roster(coordinator)?;
    let entry = roster.members.iter().find(|m| eq_ignore_case(&m.conversation, member))?;

    let m_stamp = disk.swarm_stamp(coordinator, "members.json");
    let t_stamp = disk.transcript_stamp(&entry.conversation);
    let stat_key = format!("{}|{}", stamp(m_stamp), stamp(t_stamp));
    if matches(if_none_match, &stat_key) {
        return Some(json!({ "unchanged": true, "etag": stat_key }).to_string());
    }

    let all_steps = disk.steps(&entry.conversation);
    let snap = AgySwarmReader::inspect(entry, &all_steps, now, mtime_of(t_stamp));
    let etag = if snap.pending_failure { format!("{stat_key}:p") } else { stat_key };
    if matches(if_none_match, &etag) {
        return Some(json!({ "unchanged": true, "etag": etag }).to_string());
    }

    let (items, shown) = build_member_items(&all_steps);
    Some(
        json!({
            "unchanged": false,
            "etag": etag,
            "member": {
                "name": entry.name,
                "conversation": entry.conversation,
                "role": entry.role,
                "model": entry.model,
                "workspaceMode": entry.workspace_mode,
                "state": snap.state,
                "activity": snap.activity,
                "steps": snap.steps,
                "failed": snap.failed,
                "failKind": snap.fail_kind,
                "failText": snap.fail_text,
                "killed": entry.killed,
            },
            "totalSteps": all_steps.len(),
            "shownSteps": shown,
            "items": items,
        })
        .to_string(),
    )
}

struct MemberCall {
    name: String,
    brief: String,
    args: String,
    status: String,
    output: String,
}

enum Built {
    Said { item: Value, size: usize },
    Planner { index: i32, timestamp: Option<String>, thinking: String, content: String, calls: Vec<usize> },
}

/// Pairs each tool-result `GENERIC` step with its preceding `PLANNER_RESPONSE` call, then keeps the newest tail within budget.
fn build_member_items(all_steps: &[AgyStep]) -> (Vec<Value>, usize) {
    let mut built: Vec<Built> = Vec::new();
    let mut arena: Vec<MemberCall> = Vec::new();
    let mut pending: Vec<usize> = Vec::new();
    let mut cursor = 0usize;

    for step in all_steps {
        if step.kind == AgyStep::OUTCOME {
            if cursor < pending.len() {
                let target = &mut arena[pending[cursor]];
                cursor += 1;
                target.status = step.status.clone();
                let detail = if !step.error.is_empty() { &step.error } else { &step.content };
                target.output = clip(detail, MAX_CALL_RESULT);
            }
            continue;
        }
        pending.clear();
        cursor = 0;

        let ts = step.at.map(round_trip);
        let said = |kind: &str, text: String| {
            let size = utf16_len(&text) + 64;
            Built::Said { item: json!({ "kind": kind, "index": step.index, "timestamp": ts, "text": text }), size }
        };
        match step.kind.as_str() {
            AgyStep::USER_INPUT => {
                let text = extract_user_request(&step.content);
                if !text.is_empty() {
                    built.push(said("user", clip(&text, MAX_STEP_TEXT)));
                }
            }
            AgyStep::SYSTEM => {
                let text = step.content.trim();
                if !text.is_empty() {
                    built.push(said("system", clip(text, MAX_STEP_TEXT)));
                }
            }
            AgyStep::ERROR_MESSAGE => {
                let text = if !step.error.is_empty() { step.error.as_str() } else { step.content.as_str() };
                built.push(said("error", clip(if text.is_empty() { "Model error" } else { text }, MAX_STEP_TEXT)));
            }
            AgyStep::PLANNER => {
                let thinking = clip(step.thinking.trim(), MAX_STEP_TEXT);
                let content = clip(step.content.trim(), MAX_STEP_TEXT);
                let mut calls = Vec::with_capacity(step.calls.len());
                for c in &step.calls {
                    arena.push(MemberCall {
                        name: c.name.clone(),
                        brief: AgySwarmReader::described(c),
                        args: preview_args(c),
                        status: String::new(),
                        output: String::new(),
                    });
                    calls.push(arena.len() - 1);
                    pending.push(arena.len() - 1);
                }
                if thinking.is_empty() && content.is_empty() && calls.is_empty() {
                    continue;
                }
                built.push(Built::Planner { index: step.index, timestamp: ts, thinking, content, calls });
            }
            _ => {}
        }
    }

    let size_of = |b: &Built| match b {
        Built::Said { size, .. } => *size,
        Built::Planner { thinking, content, calls, .. } => {
            utf16_len(thinking)
                + utf16_len(content)
                + calls.iter().map(|&i| utf16_len(&arena[i].brief) + utf16_len(&arena[i].args) + utf16_len(&arena[i].output) + 64).sum::<usize>()
                + 64
        }
    };
    let mut tail: Vec<&Built> = Vec::new();
    let mut chars = 0usize;
    for b in built.iter().rev() {
        if tail.len() >= MAX_MEMBER_STEPS {
            break;
        }
        let next = size_of(b);
        if !tail.is_empty() && chars + next > MAX_MEMBER_PAYLOAD_CHARS {
            break;
        }
        chars += next;
        tail.push(b);
    }
    tail.reverse();
    let shown = tail.len();
    let items = tail
        .into_iter()
        .map(|b| match b {
            Built::Said { item, .. } => item.clone(),
            Built::Planner { index, timestamp, thinking, content, calls } => json!({
                "kind": "planner",
                "index": index,
                "timestamp": timestamp,
                "thinking": thinking,
                "gist": if thinking.is_empty() { String::new() } else { AgySwarmReader::gist(thinking) },
                "content": content,
                "calls": calls.iter().map(|&i| {
                    let c = &arena[i];
                    json!({ "name": c.name, "brief": c.brief, "args": c.args, "status": c.status, "output": c.output })
                }).collect::<Vec<_>>(),
            }),
        })
        .collect();
    (items, shown)
}

fn preview_args(call: &AgyCall) -> String {
    let mut parts = Vec::new();
    for (k, v) in &call.args {
        if k == "toolSummary" || k == "toolAction" || v.is_empty() {
            continue;
        }
        parts.push(format!("{k}: {}", clip(v, 300)));
        if parts.len() >= 4 {
            break;
        }
    }
    parts.join("\n")
}

fn extract_user_request(content: &str) -> String {
    if content.trim().is_empty() {
        return String::new();
    }
    match user_request().captures(content) {
        Some(caps) => caps.get(1).map_or("", |m| m.as_str()).trim().to_string(),
        None => content.trim().to_string(),
    }
}

fn clip(text: &str, max: usize) -> String {
    if utf16_len(text) <= max { text.to_string() } else { format!("{}\n\n…", utf16_prefix(text, max).trim_end()) }
}

fn parse_plan(text: Option<&str>) -> Value {
    let Some(text) = text.filter(|t| !t.trim().is_empty()) else {
        return Value::Null;
    };
    let Ok(root) = serde_json::from_str::<Value>(text) else {
        return Value::Null;
    };
    if !root.is_object() {
        return Value::Null;
    }
    let mut goal = Value::Null;
    if let Some(g) = root.get("goal").filter(|g| g.is_object()) {
        let (title, line) = (text_of(g, "title"), text_of(g, "line"));
        if !title.is_empty() || !line.is_empty() {
            goal = json!({ "title": title, "line": line });
        }
    }
    let mut tasks = Map::new();
    if let Some(Value::Object(t)) = root.get("tasks") {
        for (name, value) in t {
            if let Some(desc) = value.as_str().filter(|d| !d.is_empty()) {
                tasks.insert(name.clone(), Value::String(desc.to_string()));
            }
        }
    }
    let mut threads = Vec::new();
    if let Some(Value::Array(th)) = root.get("threads") {
        for item in th.iter().filter(|i| i.is_object()) {
            let title = text_of(item, "title");
            let members: Vec<&str> = match item.get("tasks") {
                Some(Value::Array(tm)) => tm.iter().filter_map(Value::as_str).filter(|s| !s.is_empty()).collect(),
                _ => Vec::new(),
            };
            if !title.is_empty() || !members.is_empty() {
                threads.push(json!({ "id": text_of(item, "id"), "title": title, "goal": text_of(item, "goal"), "tasks": members }));
            }
        }
    }
    if goal.is_null() && tasks.is_empty() && threads.is_empty() {
        return Value::Null;
    }
    json!({ "goal": goal, "tasks": tasks, "threads": threads })
}

fn text_of<'a>(e: &'a Value, name: &str) -> &'a str {
    text(e, name)
}

/// Matches Antigravity's board mention rules (`@name`, copy prefix `@worker` for `worker-1`, and `@all`).
pub fn mentions_of(text: &str, names: &[String]) -> (Vec<String>, bool) {
    if text.is_empty() || !text.contains('@') {
        return (Vec::new(), false);
    }
    let lower = text.to_lowercase();
    let hit = names.iter().filter(|n| named(&lower, &n.to_lowercase())).cloned().collect();
    (hit, named_token(&lower, "all"))
}

fn named(lower_text: &str, lower_name: &str) -> bool {
    if named_token(lower_text, lower_name) {
        return true;
    }
    match name_copy().captures(lower_name) {
        Some(caps) => named_token(lower_text, caps.get(1).map_or("", |m| m.as_str())),
        None => false,
    }
}

fn named_token(lower_text: &str, lower_name: &str) -> bool {
    if lower_name.is_empty() {
        return false;
    }
    for (i, _) in lower_text.match_indices('@') {
        if lower_text[..i].chars().next_back().is_some_and(is_name_char) {
            continue;
        }
        let start = i + 1;
        if !lower_text[start..].starts_with(lower_name) {
            continue;
        }
        let end = start + lower_name.len();
        if !lower_text[end..].chars().next().is_some_and(is_name_char) {
            return true;
        }
    }
    false
}

fn is_name_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '-'
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    const COORD: &str = "a1a1a1a1-0000-4000-8000-000000000001";
    const PARSER: &str = "b1b1b1b1-0000-4000-8000-000000000001";
    const DOCS: &str = "b2b2b2b2-0000-4000-8000-000000000002";
    const VERIFIER: &str = "b3b3b3b3-0000-4000-8000-000000000003";
    const OUTSIDER: &str = "e9e9e9e9-0000-4000-8000-000000000099";

    fn t0() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 3, 4, 10, 0, 0).unwrap()
    }

    fn secs(n: i64) -> chrono::TimeDelta {
        chrono::TimeDelta::seconds(n)
    }

    struct Root(tempfile::TempDir);

    impl Root {
        fn new() -> Self {
            Self(tempfile::tempdir().unwrap())
        }

        fn kept(&self, conv: &str, parts: &[&str]) -> std::path::PathBuf {
            let mut p = self.0.path().join(conv).join(".system_generated");
            for part in parts {
                p = p.join(part);
            }
            p
        }

        fn swarm_file(&self, conv: &str, name: &str, content: &str) {
            std::fs::create_dir_all(self.kept(conv, &["swarm"])).unwrap();
            std::fs::write(self.kept(conv, &["swarm", name]), content).unwrap();
        }

        fn transcript(&self, conv: &str, lines: &[Value]) {
            std::fs::create_dir_all(self.kept(conv, &["logs"])).unwrap();
            let text: Vec<String> = lines.iter().map(Value::to_string).collect();
            std::fs::write(self.kept(conv, &["logs", "transcript.jsonl"]), text.join("\n") + "\n").unwrap();
        }

        fn disk(&self) -> AgyDisk {
            AgyDisk::at(self.0.path())
        }
    }

    fn member(conv: &str, role: &str, wake: &str, killed: bool, model: &str, last_read: i64, workspace: &str) -> Value {
        json!({ "conversation_id": conv, "role": role, "wake_mode": wake, "killed": killed, "model": model, "last_read_seq": last_read, "workspace_mode": workspace })
    }

    fn worker(conv: &str) -> Value {
        member(conv, "worker", "working", false, "gemini-3-pro", 0, "inherit")
    }

    fn parse(s: &str) -> Value {
        serde_json::from_str(s).unwrap()
    }

    fn by_name(root: &Value) -> HashMap<String, Value> {
        root["members"].as_array().unwrap().iter().map(|m| (m["name"].as_str().unwrap().to_string(), m.clone())).collect()
    }

    #[test]
    fn a_conversation_without_a_swarm_or_with_a_bad_id_reports_no_swarm() {
        let root = Root::new();
        let disk = root.disk();
        let up = format!("..\\{COORD}");
        for id in [COORD, "", "..", up.as_str(), "not-a-uuid"] {
            let doc = parse(&read_board_at(&disk, id, None, t0()));
            assert_eq!(doc["exists"], json!(false));
            assert_eq!(doc["etag"], json!("none"));
            assert!(read_member_at(&disk, id, PARSER, None, t0()).is_none());
        }
    }

    #[test]
    fn read_board_reads_plan_channels_mentions_done_members_and_etag_shortcuts() {
        let root = Root::new();
        root.swarm_file(
            COORD,
            "members.json",
            &json!({
                "title": "Parser rewrite",
                "members": {
                    "coordinator": member(COORD, "coordinator", "mentions", false, "gemini-3-pro", 3, "inherit"),
                    "parser-1": member(PARSER, "worker", "working", false, "gemini-4-neon", 1, "share"),
                    "docs": member(DOCS, "worker", "mentions", false, "claude-opus-5", 3, "inherit"),
                    "old": member(VERIFIER, "worker", "mentions", true, "gemini-3-flash", 0, "inherit"),
                },
            })
            .to_string(),
        );
        root.swarm_file(
            COORD,
            "plan.json",
            &json!({
                "goal": { "title": "Rewrite parser", "line": "Replace lexer and add docs." },
                "tasks": { "parser-1": "Implement lexer", "docs": "Document grammar" },
                "threads": [{ "id": "t-core", "title": "Core", "goal": "Lexer + docs", "tasks": ["parser-1", "docs"] }],
            })
            .to_string(),
        );
        root.swarm_file(
            COORD,
            "board.jsonl",
            &([
                json!({ "seq": 1, "agent": "coordinator", "kind": "brief", "channel": "main", "text": "@parser take src/lexer.cs", "time": "2026-03-04 11:00:00" }),
                json!({ "seq": 2, "agent": "coordinator", "kind": "control", "channel": "parser", "text": "", "control": { "op": "create", "channel": "parser" }, "time": "2026-03-04 11:00:30" }),
                json!({ "seq": 3, "agent": "docs", "kind": "post", "channel": "parser", "text": "@coordinator [done] Docs updated for @all", "time": "2026-03-04 11:01:00" }),
            ]
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n")
                + "\n"),
        );
        root.transcript(
            PARSER,
            &[
                json!({ "step_index": 0, "type": "USER_INPUT", "created_at": "2026-03-04T10:00:01Z", "content": "<USER_REQUEST>Build lexer</USER_REQUEST>" }),
                json!({ "step_index": 1, "type": "PLANNER_RESPONSE", "created_at": "2026-03-04T10:00:05Z", "thinking": "**Testing tokens**", "content": "", "tool_calls": [{ "name": "run_command", "args": { "toolSummary": "\"Run lexer tests\"" } }] }),
            ],
        );
        root.transcript(DOCS, &[json!({ "step_index": 0, "type": "PLANNER_RESPONSE", "created_at": "2026-03-04T10:00:02Z", "content": "Done.", "tool_calls": [] })]);

        let disk = root.disk();
        let doc = parse(&read_board_at(&disk, COORD, None, t0()));
        assert_eq!(doc["exists"], json!(true));
        assert_eq!(doc["unchanged"], json!(false));
        assert_eq!(doc["title"], json!("Parser rewrite"));
        assert_eq!(doc["head"], json!(3));
        assert_eq!(doc["channels"], json!(["main", "parser"]));
        assert_eq!(doc["plan"]["goal"]["title"], json!("Rewrite parser"));

        let posts = doc["posts"].as_array().unwrap();
        assert_eq!(posts.len(), 2);
        assert_eq!(posts[0]["mentions"], json!(["parser-1"]));
        assert_eq!(posts[0]["all"], json!(false));
        assert_eq!(posts[1]["all"], json!(true));
        assert_eq!(posts[1]["channel"], json!("parser"));

        let members = by_name(&doc);
        assert_eq!(members["parser-1"]["state"], json!("working"));
        assert_eq!(members["parser-1"]["activity"], json!("Run lexer tests"));
        assert_eq!(members["parser-1"]["workspaceMode"], json!("share"));
        assert_eq!(members["parser-1"]["unread"], json!(2));
        assert_eq!(members["parser-1"]["done"], json!(false));
        assert_eq!(members["docs"]["state"], json!("waiting"));
        assert_eq!(members["docs"]["done"], json!(true));
        assert_eq!(members["docs"]["posts"], json!(1));
        assert_eq!(members["old"]["state"], json!("killed"));
        assert_eq!(members["old"]["unread"], json!(0));

        let etag = doc["etag"].as_str().unwrap().to_string();
        let same = parse(&read_board_at(&disk, COORD, Some(&etag), t0() + secs(5)));
        assert_eq!(same["unchanged"], json!(true));

        let board = root.kept(COORD, &["swarm", "board.jsonl"]);
        let mut text = std::fs::read_to_string(&board).unwrap();
        text.push_str(&format!("{}\n", json!({ "seq": 4, "agent": "parser-1", "text": "tests green", "time": "2026-03-04 11:02:00" })));
        std::fs::write(&board, text).unwrap();
        let updated = parse(&read_board_at(&disk, COORD, Some(&etag), t0() + secs(10)));
        assert_eq!(updated["unchanged"], json!(false));
        assert_eq!(updated["head"], json!(4));
        assert_eq!(updated["posts"].as_array().unwrap().len(), 3);
    }

    #[test]
    fn a_tool_error_waits_for_settle_before_marking_failed_and_never_sticks_on_etag() {
        let root = Root::new();
        root.swarm_file(COORD, "members.json", &json!({ "title": "Error check", "members": { "worker": worker(PARSER), "quota": worker(DOCS) } }).to_string());
        root.transcript(
            PARSER,
            &[
                json!({ "step_index": 0, "type": "PLANNER_RESPONSE", "created_at": "2026-03-04T10:00:00Z", "tool_calls": [{ "name": "run_command", "args": { "toolSummary": "\"Build\"" } }] }),
                json!({ "step_index": 1, "type": "GENERIC", "created_at": "2026-03-04T10:00:05Z", "status": "ERROR", "error": "exit code 1" }),
            ],
        );
        root.transcript(DOCS, &[json!({ "step_index": 0, "type": "ERROR_MESSAGE", "created_at": "2026-03-04T10:00:02Z", "error": "429 RESOURCE_EXHAUSTED quota exceeded" })]);

        let disk = root.disk();
        let early = parse(&read_board_at(&disk, COORD, None, t0() + secs(30)));
        let early_members = by_name(&early);
        assert_eq!(early_members["quota"]["failed"], json!(true));
        assert_eq!(early_members["quota"]["failKind"], json!("quota"));
        assert_eq!(early_members["worker"]["failed"], json!(false));
        let pending = early["etag"].as_str().unwrap().to_string();
        assert!(pending.ends_with(":p"));

        let settled = parse(&read_board_at(&disk, COORD, Some(&pending), t0() + secs(70)));
        assert_eq!(settled["unchanged"], json!(false));
        let settled_members = by_name(&settled);
        assert_eq!(settled_members["worker"]["failed"], json!(true));
        assert_eq!(settled_members["worker"]["failKind"], json!("error"));
        assert_eq!(settled_members["worker"]["failText"], json!("exit code 1"));
        assert!(!settled["etag"].as_str().unwrap().contains(":p"));
    }

    #[test]
    fn read_member_returns_paired_transcript_steps_for_roster_members_and_refuses_outsiders() {
        let root = Root::new();
        root.swarm_file(
            COORD,
            "members.json",
            &json!({ "title": "Member inspect", "members": { "parser": member(PARSER, "worker", "working", false, "gemini-4-neon", 0, "inherit") } }).to_string(),
        );
        root.transcript(
            PARSER,
            &[
                json!({ "step_index": 0, "type": "USER_INPUT", "created_at": "2026-03-04T10:00:00Z", "content": "Header\n<USER_REQUEST>\nFix lexer.cs\n</USER_REQUEST>\nFooter" }),
                json!({ "step_index": 1, "type": "PLANNER_RESPONSE", "created_at": "2026-03-04T10:00:05Z", "thinking": "**Checking lexer**\nDetails.", "content": "", "tool_calls": [{ "name": "read_file", "args": { "Path": "\"C:/repo/lexer.cs\"" } }] }),
                json!({ "step_index": 2, "type": "GENERIC", "created_at": "2026-03-04T10:00:06Z", "status": "DONE", "content": "line 1\nline 2" }),
                json!({ "step_index": 3, "type": "PLANNER_RESPONSE", "created_at": "2026-03-04T10:00:10Z", "thinking": "", "content": "Fixed it.", "tool_calls": [] }),
            ],
        );
        root.transcript(OUTSIDER, &[json!({ "step_index": 0, "type": "USER_INPUT", "created_at": "2026-03-04T10:00:00Z", "content": "secret conversation" })]);

        let disk = root.disk();
        assert!(read_member_at(&disk, COORD, OUTSIDER, None, t0()).is_none());

        let doc = parse(&read_member_at(&disk, COORD, PARSER, None, t0()).unwrap());
        assert_eq!(doc["unchanged"], json!(false));
        assert_eq!(doc["member"]["name"], json!("parser"));
        assert_eq!(doc["member"]["state"], json!("waiting"));
        let items = doc["items"].as_array().unwrap();
        assert_eq!(items.len(), 3);
        assert_eq!(items[0]["text"], json!("Fix lexer.cs"));
        assert_eq!(items[1]["gist"], json!("Checking lexer"));
        let call = &items[1]["calls"][0];
        assert_eq!(call["brief"], json!("Read lexer.cs"));
        assert_eq!(call["status"], json!("DONE"));
        assert_eq!(call["output"], json!("line 1\nline 2"));
        assert_eq!(items[2]["content"], json!("Fixed it."));

        let etag = doc["etag"].as_str().unwrap().to_string();
        let same = parse(&read_member_at(&disk, COORD, PARSER, Some(&etag), t0() + secs(5)).unwrap());
        assert_eq!(same["unchanged"], json!(true));
    }

    #[test]
    fn read_member_caps_payload_including_attached_tool_outputs() {
        let root = Root::new();
        root.swarm_file(COORD, "members.json", &json!({ "title": "Large transcript", "members": { "parser": worker(PARSER) } }).to_string());
        let big = "x".repeat(5000);
        let mut lines = Vec::new();
        for i in 0..120 {
            lines.push(json!({ "step_index": i * 2, "type": "PLANNER_RESPONSE", "created_at": "2026-03-04T10:00:00Z", "tool_calls": [{ "name": "run_command", "args": { "toolSummary": "\"Check\"" } }] }));
            lines.push(json!({ "step_index": i * 2 + 1, "type": "GENERIC", "created_at": "2026-03-04T10:00:01Z", "status": "DONE", "content": big }));
        }
        root.transcript(PARSER, &lines);
        let json = read_member_at(&root.disk(), COORD, PARSER, None, t0()).unwrap();
        assert!(json.len() < 320 * 1024, "expected bounded payload, got {} bytes", json.len());
        assert!(parse(&json)["shownSteps"].as_i64().unwrap() < 120);
    }

    #[test]
    fn mentions_follow_the_boards_rules() {
        let names = vec!["parser-1".to_string(), "docs".to_string()];
        assert_eq!(mentions_of("ping @Parser and @docs.", &names), (names.clone(), false));
        assert_eq!(mentions_of("mail me@docs or @all", &names), (Vec::new(), true));
        assert_eq!(mentions_of("@docsy is someone else", &names), (Vec::new(), false));
        assert_eq!(mentions_of("no mention", &names), (Vec::new(), false));
    }
}
