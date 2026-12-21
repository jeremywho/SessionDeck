//! An Antigravity swarm read from the coordinator's `swarm/` folder (`Host/AgySwarm.cs`).
//!
//! Follows Antigravity's own Swarm pane (`builtin/plugins/swarm/sidecars/swarm_board`, README and
//! `main.mjs`, 1.5.13).

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use chrono::{DateTime, TimeDelta, Utc};
use regex::Regex;
use serde_json::{Value, json};

use crate::agy_disk::{AgyCall, AgyDisk, AgyStep, cmp_ignore_case, file_name, first_value, parse_local, text, utf16_len, utf16_prefix};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgyPost {
    pub seq: i64,
    pub agent: String,
    pub text: String,
    pub at: Option<DateTime<Utc>>,
    pub channel: String,
    pub kind: String,
    pub is_control: bool,
}

impl AgyPost {
    pub const MOST: usize = 64 * 1024;

    pub fn parse(line: &[u8]) -> Option<AgyPost> {
        let root = first_value(line)?;
        if !root.is_object() {
            return None;
        }
        let seq = root.get("seq")?.as_i64()?;
        let mut said = text(&root, "text").to_string();
        if utf16_len(&said) > Self::MOST {
            said = format!("{}\n\n…", utf16_prefix(&said, Self::MOST));
        }
        let control = matches!(root.get("control"), Some(Value::Object(_)));
        Some(AgyPost {
            seq,
            agent: text(&root, "agent").to_string(),
            text: said,
            at: Self::time(text(&root, "time")),
            channel: text(&root, "channel").to_string(),
            kind: text(&root, "kind").to_string(),
            is_control: control,
        })
    }

    /// The board's times are the agent's local time with no zone ("2026-11-28 21:04:05"), and the agent runs on this machine.
    pub fn time(said: &str) -> Option<DateTime<Utc>> {
        parse_local(said)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgyRosterEntry {
    pub name: String,
    pub conversation: String,
    pub role: String,
    pub killed: bool,
    pub wake_mode: String,
    pub model: String,
    pub last_read_seq: i64,
    pub workspace_mode: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgyRoster {
    pub title: String,
    pub members: Vec<AgyRosterEntry>,
}

impl AgyRoster {
    pub fn parse(root: &Value) -> Option<AgyRoster> {
        let Some(Value::Object(members)) = root.get("members") else {
            return None;
        };
        if !root.is_object() {
            return None;
        }
        let mut found = Vec::new();
        for (name, m) in members {
            if name.is_empty() || !m.is_object() {
                continue;
            }
            let killed = m.get("killed") == Some(&Value::Bool(true)) || text(m, "desired_state") == "KILLED" || text(m, "phase") == "KILLED";
            let mut model = text(m, "model");
            if model.is_empty() {
                model = text(m, "applied_model");
            }
            if model.is_empty() {
                model = text(m, "desired_model");
            }
            let last_read = m.get("last_read_seq").and_then(Value::as_i64).unwrap_or(0);
            found.push(AgyRosterEntry {
                name: name.clone(),
                conversation: text(m, "conversation_id").to_string(),
                role: text(m, "role").to_string(),
                killed,
                wake_mode: text(m, "wake_mode").to_string(),
                model: model.to_string(),
                last_read_seq: last_read,
                workspace_mode: text(m, "workspace_mode").to_string(),
            });
        }
        Some(AgyRoster { title: text(root, "title").to_string(), members: found })
    }
}

/// `heard_at` is none until this process sees the member write a step: an earlier process's steps say nothing of whether it runs now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgyMember {
    pub name: String,
    pub role: String,
    pub state: String,
    pub activity: String,
    pub steps: i32,
    pub failed: bool,
    pub heard_at: Option<DateTime<Utc>>,
}

/// `members` is none when nothing shown of them changed since the last news.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgySwarmNews {
    pub title: String,
    pub members: Option<Vec<AgyMember>>,
    pub posts: Vec<AgyPost>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgyMemberSnapshot {
    pub state: String,
    pub activity: String,
    pub steps: i32,
    pub failed: bool,
    pub fail_kind: String,
    pub fail_text: String,
    pub pending_failure: bool,
}

pub const WORKING: &str = "working";
pub const WAITING: &str = "waiting";
pub const KILLED: &str = "killed";

/// The agent retries after most failed calls, so one counts only once it has stayed the last step this long (as the pane does).
pub fn fail_settles() -> TimeDelta {
    TimeDelta::seconds(60)
}

struct Track {
    at: u64,
    count: i32,
    top: i32,
    last: Option<AgyStep>,
    last_read: Option<DateTime<Utc>>,
    planned: bool,
    broken: bool,
    calls: Vec<String>,
    results: Vec<String>,
    activity: String,
    heard_at: Option<DateTime<Utc>>,
}

/// A member not yet read has no newest step: `top` is -1 until one is.
impl Default for Track {
    fn default() -> Self {
        Self {
            at: 0,
            count: 0,
            top: -1,
            last: None,
            last_read: None,
            planned: false,
            broken: false,
            calls: Vec::new(),
            results: Vec::new(),
            activity: String::new(),
            heard_at: None,
        }
    }
}

pub struct AgySwarmReader {
    disk: AgyDisk,
    conversation: String,
    board_at: u64,
    told: i64,
    looked: bool,
    shown: String,
    tracks: HashMap<String, Track>,
}

impl AgySwarmReader {
    pub fn new(disk: AgyDisk, conversation: &str) -> Self {
        Self { disk, conversation: conversation.to_string(), board_at: 0, told: i64::MIN, looked: false, shown: String::new(), tracks: HashMap::new() }
    }

    pub fn read(&mut self, now: DateTime<Utc>) -> Option<AgySwarmNews> {
        let first = !self.looked;
        self.looked = true;
        if !self.disk.has_swarm(&self.conversation) {
            return None;
        }
        let mut seen = HashSet::new();
        let mut posts: Vec<AgyPost> =
            self.disk.posts(&self.conversation, &mut self.board_at).into_iter().filter(|p| p.seq > self.told && seen.insert(p.seq)).collect();
        posts.sort_by_key(|p| p.seq);
        if let Some(last) = posts.last() {
            self.told = last.seq;
        }

        let mut title = String::new();
        let mut members: Option<Vec<AgyMember>> = None;
        if let Some(roster) = self.disk.roster(&self.conversation) {
            title = roster.title.clone();
            let mut all = Vec::new();
            for m in &roster.members {
                if m.conversation != self.conversation && m.role != "coordinator" {
                    all.push(self.member(m, first, now));
                }
            }
            all.sort_by(|a, b| cmp_ignore_case(&a.name, &b.name));
            members = Some(all);
        }
        let mut changed = false;
        if let Some(members) = &members {
            let shown = json!({
                "title": title,
                "members": members.iter().map(|m| json!({ "Name": m.name, "Role": m.role, "State": m.state, "Activity": m.activity, "Steps": m.steps, "Failed": m.failed })).collect::<Vec<_>>(),
            })
            .to_string();
            changed = shown != self.shown;
            self.shown = shown;
        }
        if posts.is_empty() && !changed {
            return None;
        }
        Some(AgySwarmNews { title, members: if changed { members } else { None }, posts })
    }

    fn member(&mut self, entry: &AgyRosterEntry, first: bool, now: DateTime<Utc>) -> AgyMember {
        let key = format!("{}\n{}", entry.name, entry.conversation);
        let made = !self.tracks.contains_key(&key);
        let track = self.tracks.entry(key).or_default();
        let steps = self.disk.since(&entry.conversation, &mut track.at);
        let any = !steps.is_empty();
        for step in steps {
            walk(track, step, now);
        }
        if !first && (made || any) {
            track.heard_at = Some(now);
        }
        let state = state_of(entry, track);
        let failed = !entry.killed
            && track.last.as_ref().is_some_and(|last| {
                last.kind == AgyStep::ERROR_MESSAGE
                    || (last.status == "ERROR" && last.at.or(track.last_read).is_some_and(|at| now - at >= fail_settles()))
            });
        AgyMember {
            name: entry.name.clone(),
            role: entry.role.clone(),
            activity: if state == WORKING { track.activity.clone() } else { String::new() },
            state: state.to_string(),
            steps: track.count.max(track.top + 1),
            failed,
            heard_at: track.heard_at,
        }
    }

    pub fn inspect(entry: &AgyRosterEntry, steps: &[AgyStep], now: DateTime<Utc>, fallback_mtime: Option<DateTime<Utc>>) -> AgyMemberSnapshot {
        let mut track = Track::default();
        for step in steps {
            walk(&mut track, step.clone(), fallback_mtime.unwrap_or(now));
        }
        let state = state_of(entry, &track);
        let model_error = !entry.killed && track.last.as_ref().is_some_and(|l| l.kind == AgyStep::ERROR_MESSAGE);
        let tool_error = !entry.killed && !model_error && track.last.as_ref().is_some_and(|l| l.status == "ERROR");
        let err_at = track.last.as_ref().and_then(|l| l.at).or(fallback_mtime).unwrap_or(now);
        let settled_tool_error = tool_error && now - err_at >= fail_settles();
        let failed = model_error || settled_tool_error;
        let pending = tool_error && !settled_tool_error;
        let mut fail_text = String::new();
        let mut fail_kind = String::new();
        if failed && let Some(last) = &track.last {
            fail_text = if !last.error.is_empty() {
                one_line(&last.error, 240)
            } else if model_error {
                "model error".to_string()
            } else {
                "step failed".to_string()
            };
            fail_kind = if quota_error().is_match(&fail_text) { "quota" } else { "error" }.to_string();
        }
        AgyMemberSnapshot {
            activity: if state == WORKING { track.activity.clone() } else { String::new() },
            state: state.to_string(),
            steps: track.count.max(track.top + 1),
            failed,
            fail_kind,
            fail_text,
            pending_failure: pending,
        }
    }

    /// What a call is doing, in a few words.
    pub fn described(call: &AgyCall) -> String {
        if let Some(board) = on_the_board(&call.name) {
            return board.to_string();
        }
        let arg = |name: &str| call.arg(name).map(str::trim).unwrap_or("");
        let about = if !arg("toolSummary").is_empty() { arg("toolSummary") } else { arg("toolAction") };
        if !about.is_empty() {
            return one_line(about, 96);
        }
        let path = if !arg("Path").is_empty() {
            arg("Path")
        } else if !arg("AbsolutePath").is_empty() {
            arg("AbsolutePath")
        } else {
            arg("TargetFile")
        };
        let verb = match call.name.as_str() {
            "read_file" | "view_file" => "Read",
            "write_file" => "Write",
            "edit_file" => "Edit",
            _ => "",
        };
        if !path.is_empty() && !verb.is_empty() {
            return format!("{verb} {}", file_name(&path.replace('/', "\\")));
        }
        if call.name == "code_search" && !arg("Query").is_empty() {
            return one_line(&format!("Search {}", arg("Query")), 96);
        }
        if call.name == "swarm" && !arg("action").is_empty() {
            return one_line(&format!("swarm {} {}", arg("action"), arg("name")), 96);
        }
        call.name.clone()
    }

    /// The gist of a thought: its last heading, else its first sentence.
    pub fn gist(thinking: &str) -> String {
        if thinking.is_empty() {
            return String::new();
        }
        let mut heading = None;
        for line in thinking.split('\n') {
            let line = line.trim();
            if let Some(inner) = line.strip_prefix("**").and_then(|l| l.strip_suffix("**"))
                && !inner.contains('*')
                && (3..=96).contains(&utf16_len(inner))
            {
                heading = Some(inner);
            }
        }
        if let Some(h) = heading {
            return one_line(h, 96);
        }
        let first = thinking.split('\n').map(str::trim).find(|l| !l.is_empty()).unwrap_or("");
        match first.find(". ") {
            Some(end) if end > 0 => one_line(&first[..end + 1], 96),
            _ => one_line(first, 96),
        }
    }
}

fn state_of(entry: &AgyRosterEntry, track: &Track) -> &'static str {
    if entry.killed {
        KILLED
    } else if track.count == 0 {
        if matches!(entry.wake_mode.as_str(), "mentions" | "anything") { WAITING } else { WORKING }
    } else if ended(track) {
        WAITING
    } else {
        WORKING
    }
}

/// Antigravity's pane takes activity from the current turn only, which starts after a request or after a batch that waited on the board.
fn walk(track: &mut Track, step: AgyStep, now: DateTime<Utc>) {
    track.count += 1;
    if step.index >= 0 {
        track.top = track.top.max(step.index);
    }
    track.last_read = Some(now);
    match step.kind.as_str() {
        AgyStep::PLANNER => {
            track.planned = true;
            track.broken = false;
            track.calls = step.calls.iter().map(|c| c.name.clone()).collect();
            track.results.clear();
            if track.calls.iter().any(|c| c == "swarm_wait") {
                track.activity.clear();
            } else {
                let doing = doing(&step);
                if !doing.is_empty() {
                    track.activity = doing;
                }
            }
        }
        AgyStep::OUTCOME => track.results.push(step.status.clone()),
        AgyStep::USER_INPUT => {
            track.activity.clear();
            track.broken = true;
        }
        _ => track.broken = true,
    }
    track.last = Some(step);
}

/// Antigravity ends a turn on a `swarm_wait` batch only once the wait's own result is `DONE`; a call sent to the background is logged `RUNNING` and does not hold it.
fn ended(track: &Track) -> bool {
    if !track.planned || track.broken {
        return false;
    }
    if track.calls.is_empty() {
        return track.results.is_empty();
    }
    match track.calls.iter().position(|c| c == "swarm_wait") {
        Some(wait) => track.results.len() >= track.calls.len() && track.results[wait] == "DONE",
        None => false,
    }
}

fn on_the_board(name: &str) -> Option<&'static str> {
    match name {
        "swarm_wait" => Some("Waiting for posts"),
        "read_board" => Some("Reading the board"),
        "post_message" => Some("Posting to the board"),
        _ => None,
    }
}

fn doing(step: &AgyStep) -> String {
    for call in step.calls.iter().rev() {
        let said = AgySwarmReader::described(call);
        if !said.is_empty() {
            return said;
        }
    }
    AgySwarmReader::gist(&step.thinking)
}

fn quota_error() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)RESOURCE_EXHAUSTED|quota|\b429\b|exhausted your capacity|rate.?limit").expect("valid regex"))
}

fn ticks() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new("`([^`]+)`").expect("valid regex"))
}

fn bold() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\*\*([^*]+)\*\*").expect("valid regex"))
}

fn space() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\s+").expect("valid regex"))
}

/// A text on one line with its markdown marks taken out, at most `most` UTF-16 units.
pub fn one_line(text: &str, most: usize) -> String {
    let untick = ticks().replace_all(text, "$1");
    let unbold = bold().replace_all(&untick, "$1");
    let line = space().replace_all(&unbold, " ");
    let line = line.trim();
    if utf16_len(line) > most {
        format!("{}…", utf16_prefix(line, most.saturating_sub(1)).trim_end())
    } else {
        line.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(name: &str, args: &[(&str, &str)]) -> AgyCall {
        AgyCall { name: name.to_string(), args: args.iter().map(|(k, v)| ((*k).to_string(), (*v).to_string())).collect() }
    }

    #[test]
    fn a_call_is_described_by_its_summary_its_file_or_its_name() {
        assert_eq!(AgySwarmReader::described(&call("swarm_wait", &[])), "Waiting for posts");
        assert_eq!(AgySwarmReader::described(&call("run_command", &[("toolSummary", " Build the `parser`  crate ")])), "Build the parser crate");
        assert_eq!(AgySwarmReader::described(&call("view_file", &[("AbsolutePath", "C:/src/lexer.rs")])), "Read lexer.rs");
        assert_eq!(AgySwarmReader::described(&call("code_search", &[("Query", "fn main")])), "Search fn main");
        assert_eq!(AgySwarmReader::described(&call("swarm", &[("action", "spawn"), ("name", "docs")])), "swarm spawn docs");
        assert_eq!(AgySwarmReader::described(&call("mystery", &[])), "mystery");
    }

    #[test]
    fn a_thought_is_told_by_its_last_heading_or_its_first_sentence() {
        assert_eq!(AgySwarmReader::gist("Weighing it.\n\n**Choosing a parser**\n\nRecursive descent fits."), "Choosing a parser");
        assert_eq!(AgySwarmReader::gist("  \nFirst thing. Second thing."), "First thing.");
        assert_eq!(AgySwarmReader::gist("**ab**\nplain"), "ab");
        assert_eq!(AgySwarmReader::gist(""), "");
    }

    #[test]
    fn a_long_line_is_cut_on_a_character_with_an_ellipsis() {
        let long = "é".repeat(200);
        let cut = one_line(&long, 96);
        assert_eq!(utf16_len(&cut), 96);
        assert!(cut.ends_with('…'));
    }

    #[test]
    fn a_failure_is_told_as_quota_or_error_once_it_has_settled() {
        let entry = AgyRosterEntry {
            name: "w".into(),
            conversation: "c".into(),
            role: "worker".into(),
            killed: false,
            wake_mode: "working".into(),
            model: String::new(),
            last_read_seq: 0,
            workspace_mode: String::new(),
        };
        let at = DateTime::parse_from_rfc3339("2026-03-04T10:00:02Z").unwrap().with_timezone(&Utc);
        let failed = AgyStep {
            index: 1,
            kind: AgyStep::OUTCOME.into(),
            at: Some(at),
            content: "exit 1".into(),
            thinking: String::new(),
            calls: Vec::new(),
            status: "ERROR".into(),
            error: "RESOURCE_EXHAUSTED: try later".into(),
        };
        let early = AgySwarmReader::inspect(&entry, std::slice::from_ref(&failed), at + TimeDelta::seconds(10), None);
        assert!((!early.failed, early.pending_failure) == (true, true));
        let late = AgySwarmReader::inspect(&entry, std::slice::from_ref(&failed), at + TimeDelta::seconds(61), None);
        assert_eq!((late.failed, late.fail_kind.as_str(), late.pending_failure), (true, "quota", false));
    }
}
