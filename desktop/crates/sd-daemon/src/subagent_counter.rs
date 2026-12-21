//! Incremental count/activity cache for Claude's append-only subagent transcripts
//! (`SubagentCounter.cs`). A full enumeration discovers new and deleted agents; between
//! enumerations only recently active files are stat'd.
//!
//! An agent is active if its transcript was written within [`ACTIVE_WINDOW`], or if its last entry
//! leaves it mid-turn (a tool call awaiting its result, a result going back to the model, a reply
//! still streaming): a transcript is written only between API turns, so an agent inside a long
//! tool call goes quiet for minutes while still running. [`LONG_RUN_CAP`] bounds how long a
//! mid-turn tail counts, for transcripts abandoned by a killed process.

use std::collections::{HashMap, HashSet};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use chrono::{DateTime, TimeDelta, Utc};
use serde_json::Value;

pub const ACTIVE_WINDOW: TimeDelta = TimeDelta::seconds(30);
pub const RECONCILE_INTERVAL: TimeDelta = TimeDelta::seconds(15);
pub const LONG_RUN_CAP: TimeDelta = TimeDelta::hours(2);
const HOT_GRACE: TimeDelta = TimeDelta::seconds(10);
const TAIL_BYTES: u64 = 64 * 1024;

#[derive(Clone, Debug, Default)]
struct FileState {
    written: Option<DateTime<Utc>>,
    length: u64,
    mid_turn: bool,
}

#[derive(Clone, Debug)]
struct Entry {
    directory_mtime: Option<DateTime<Utc>>,
    reconcile_at: DateTime<Utc>,
    files: HashMap<String, FileState>,
}

#[derive(Default)]
pub struct SubagentCounter {
    entries: HashMap<String, Entry>,
}

fn key(directory: &str) -> String {
    directory.to_lowercase()
}

fn modified(path: &Path) -> Option<(DateTime<Utc>, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    Some((DateTime::<Utc>::from(meta.modified().ok()?), meta.len()))
}

impl SubagentCounter {
    pub fn new() -> Self {
        Self::default()
    }

    /// `(total, active)` for the agents under `directory`.
    pub fn count(&mut self, directory: &str, now: DateTime<Utc>) -> (i32, i32) {
        let k = key(directory);
        let dir = Path::new(directory);
        if !dir.is_dir() {
            self.entries.remove(&k);
            return (0, 0);
        }
        let Ok(directory_mtime) = std::fs::metadata(dir).and_then(|m| m.modified()).map(DateTime::<Utc>::from) else {
            return self.entries.get(&k).map(|e| result(e, now)).unwrap_or((0, 0));
        };

        let stale = match self.entries.get(&k) {
            None => true,
            Some(e) => e.directory_mtime != Some(directory_mtime) || now >= e.reconcile_at,
        };
        if stale {
            let previous = self.entries.remove(&k);
            let entry = reconcile(dir, directory_mtime, now, previous);
            self.entries.insert(k.clone(), entry);
        } else if let Some(entry) = self.entries.get_mut(&k) {
            for (path, state) in entry.files.iter_mut() {
                let hot = state.mid_turn || state.written.is_none_or(|w| now - w <= ACTIVE_WINDOW + HOT_GRACE);
                if !hot {
                    continue;
                }
                if let Some((written, length)) = modified(Path::new(path)) {
                    refresh(state, path, written, length);
                }
            }
        }
        result(&self.entries[&k], now)
    }

    /// Forgets every directory not in `live`.
    pub fn retain(&mut self, live: &HashSet<String>) {
        let live: HashSet<String> = live.iter().map(|d| key(d)).collect();
        self.entries.retain(|k, _| live.contains(k));
    }
}

fn reconcile(dir: &Path, directory_mtime: DateTime<Utc>, now: DateTime<Utc>, previous: Option<Entry>) -> Entry {
    let Ok(read) = std::fs::read_dir(dir) else {
        return previous.unwrap_or(Entry { directory_mtime: Some(directory_mtime), reconcile_at: now + RECONCILE_INTERVAL, files: HashMap::new() });
    };
    let mut known = previous.map(|p| p.files).unwrap_or_default();
    let mut files = HashMap::new();
    for item in read.flatten() {
        let name = item.file_name().to_string_lossy().into_owned();
        let lower = name.to_lowercase();
        if !(lower.starts_with("agent-") && lower.ends_with(".jsonl")) {
            continue;
        }
        let path: PathBuf = item.path();
        let full = path.to_string_lossy().into_owned();
        let Some((written, length)) = modified(&path) else { continue };
        let mut state = known.remove(&full).unwrap_or_default();
        refresh(&mut state, &full, written, length);
        files.insert(full, state);
    }
    Entry { directory_mtime: Some(directory_mtime), reconcile_at: now + RECONCILE_INTERVAL, files }
}

/// Re-reads the tail only when the file actually changed; that is the expensive part.
fn refresh(state: &mut FileState, path: &str, written: DateTime<Utc>, length: u64) {
    if state.written == Some(written) && state.length == length {
        return;
    }
    state.written = Some(written);
    state.length = length;
    state.mid_turn = is_mid_turn(Path::new(path));
}

fn result(entry: &Entry, now: DateTime<Utc>) -> (i32, i32) {
    let active = entry
        .files
        .values()
        .filter(|s| {
            let Some(w) = s.written else { return false };
            let age = now - w;
            age < ACTIVE_WINDOW || (s.mid_turn && age < LONG_RUN_CAP)
        })
        .count();
    (entry.files.len() as i32, active as i32)
}

/// Whether the transcript's last conversation entry leaves the agent mid-turn. Finished means an
/// assistant message that stopped for good; a tool result, a tool call, or a streaming reply with
/// no stop reason means it is still going. A tail with no readable entry counts as finished.
pub fn is_mid_turn(path: &Path) -> bool {
    let Ok(mut f) = std::fs::File::open(path) else { return false };
    let Ok(len) = f.metadata().map(|m| m.len()) else { return false };
    let start = len.saturating_sub(TAIL_BYTES);
    if f.seek(SeekFrom::Start(start)).is_err() {
        return false;
    }
    let mut buf = Vec::new();
    if f.read_to_end(&mut buf).is_err() {
        return false;
    }
    let text = String::from_utf8_lossy(&buf);
    let lines: Vec<&str> = text.split('\n').collect();
    for (i, raw) in lines.iter().enumerate().rev() {
        let line = raw.trim_end_matches('\r');
        if !line.starts_with('{') {
            continue;
        }
        if i == 0 && start > 0 {
            break;
        }
        let Ok(root) = serde_json::from_str::<Value>(line) else { continue };
        match root.get("type").and_then(Value::as_str).unwrap_or("") {
            "user" => return carries_tool_result(&root),
            "assistant" => {
                let stop = root.pointer("/message/stop_reason").and_then(Value::as_str).unwrap_or("");
                return !matches!(stop, "end_turn" | "max_tokens" | "stop_sequence" | "refusal");
            }
            _ => continue,
        }
    }
    false
}

/// A user entry keeps the agent mid-turn only when it hands back a tool result; plain text is a
/// prompt (the timestamp rule covers it) or the interrupt note, after which nothing is written.
fn carries_tool_result(root: &Value) -> bool {
    root.pointer("/message/content")
        .and_then(Value::as_array)
        .is_some_and(|parts| parts.iter().any(|p| p.get("type").and_then(Value::as_str) == Some("tool_result")))
}

/// Sets a file's (or folder's) last-write time.
#[cfg(test)]
pub(crate) fn set_mtime(path: &Path, at: DateTime<Utc>) {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        if path.is_dir() {
            opts.write(false).access_mode(0x100).custom_flags(0x0200_0000);
        }
    }
    let f = opts.open(path).unwrap();
    f.set_modified(std::time::SystemTime::from(at)).unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_agent(dir: &Path, name: &str, written: DateTime<Utc>) -> PathBuf {
        let p = dir.join(name);
        std::fs::write(&p, "{}\n").unwrap();
        set_mtime(&p, written);
        p
    }

    fn s(p: &Path) -> String {
        p.to_string_lossy().into_owned()
    }

    #[test]
    fn counts_inventory_and_ages_activity_from_cached_timestamps() {
        let dir = tempfile::tempdir().unwrap();
        let now = Utc::now();
        write_agent(dir.path(), "agent-old.jsonl", now - TimeDelta::minutes(2));
        write_agent(dir.path(), "agent-live.jsonl", now - TimeDelta::seconds(5));
        let mut counter = SubagentCounter::new();
        assert_eq!(counter.count(&s(dir.path()), now), (2, 1));
        assert_eq!(counter.count(&s(dir.path()), now + TimeDelta::seconds(31)), (2, 0));
    }

    #[test]
    fn directory_change_discovers_a_new_agent_before_periodic_reconciliation() {
        let dir = tempfile::tempdir().unwrap();
        let now = Utc::now();
        write_agent(dir.path(), "agent-one.jsonl", now);
        let mut counter = SubagentCounter::new();
        assert_eq!(counter.count(&s(dir.path()), now), (1, 1));

        write_agent(dir.path(), "agent-two.jsonl", now + TimeDelta::seconds(1));
        set_mtime(dir.path(), now + TimeDelta::seconds(2));
        assert_eq!(counter.count(&s(dir.path()), now + TimeDelta::seconds(2)), (2, 2));
    }

    #[test]
    fn periodic_reconciliation_detects_a_resumed_cold_agent() {
        let dir = tempfile::tempdir().unwrap();
        let now = Utc::now();
        let path = write_agent(dir.path(), "agent-resumed.jsonl", now - TimeDelta::minutes(2));
        let mut counter = SubagentCounter::new();
        assert_eq!(counter.count(&s(dir.path()), now), (1, 0));

        let dir_mtime = DateTime::<Utc>::from(std::fs::metadata(dir.path()).unwrap().modified().unwrap());
        set_mtime(&path, now + TimeDelta::seconds(1));
        set_mtime(dir.path(), dir_mtime);
        assert_eq!(counter.count(&s(dir.path()), now + TimeDelta::seconds(2)), (1, 0));
        assert_eq!(counter.count(&s(dir.path()), now + RECONCILE_INTERVAL), (1, 1));
    }

    #[test]
    fn retain_forgets_closed_session_directories() {
        let dir = tempfile::tempdir().unwrap();
        let now = Utc::now();
        write_agent(dir.path(), "agent-one.jsonl", now);
        let mut counter = SubagentCounter::new();
        assert_eq!(counter.count(&s(dir.path()), now), (1, 1));

        counter.retain(&HashSet::new());
        std::fs::remove_file(dir.path().join("agent-one.jsonl")).unwrap();
        assert_eq!(counter.count(&s(dir.path()), now + TimeDelta::seconds(1)), (0, 0));
    }

    #[test]
    fn an_agent_mid_turn_stays_active_while_its_tool_runs_quietly() {
        let dir = tempfile::tempdir().unwrap();
        let now = Utc::now();
        let running = dir.path().join("agent-running.jsonl");
        std::fs::write(&running, "{\"type\":\"assistant\",\"message\":{\"stop_reason\":\"tool_use\"}}\n{\"type\":\"user\",\"message\":{\"content\":[{\"type\":\"tool_result\"}]}}\n").unwrap();
        set_mtime(&running, now - TimeDelta::minutes(6));
        let done = dir.path().join("agent-done.jsonl");
        std::fs::write(&done, "{\"type\":\"user\"}\n{\"type\":\"assistant\",\"message\":{\"stop_reason\":\"end_turn\"}}\n").unwrap();
        set_mtime(&done, now - TimeDelta::minutes(6));
        let mut counter = SubagentCounter::new();

        assert_eq!(counter.count(&s(dir.path()), now), (2, 1));
        assert_eq!(counter.count(&s(dir.path()), now + LONG_RUN_CAP + TimeDelta::minutes(1)), (2, 0));
    }

    #[test]
    fn a_streaming_reply_with_no_stop_reason_is_mid_turn() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("agent-streaming.jsonl");
        std::fs::write(&p, "{\"type\":\"assistant\",\"message\":{\"content\":[{\"type\":\"thinking\"}]}}\n").unwrap();
        assert!(is_mid_turn(&p));
        std::fs::write(&p, "{\"type\":\"assistant\",\"message\":{\"stop_reason\":\"end_turn\"}}\n{\"type\":\"cost-state\"}\n").unwrap();
        assert!(!is_mid_turn(&p));
    }

    #[test]
    fn an_agent_stopped_by_the_user_is_finished() {
        let dir = tempfile::tempdir().unwrap();
        let now = Utc::now();
        let stopped = dir.path().join("agent-stopped.jsonl");
        std::fs::write(&stopped, "{\"type\":\"assistant\",\"message\":{\"stop_reason\":\"tool_use\",\"content\":[{\"type\":\"tool_use\"}]}}\n{\"type\":\"user\",\"message\":{\"content\":[{\"type\":\"tool_result\"}]}}\n{\"type\":\"user\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"[Request interrupted by user for tool use]\"}]}}\n").unwrap();
        assert!(!is_mid_turn(&stopped));
        set_mtime(&stopped, now - TimeDelta::minutes(6));
        assert_eq!(SubagentCounter::new().count(&s(dir.path()), now), (1, 0));
    }

    #[test]
    fn a_user_prompt_as_a_string_is_not_mid_turn_but_a_tool_result_is() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("agent-prompted.jsonl");
        std::fs::write(&p, "{\"type\":\"user\",\"message\":{\"content\":\"do the thing\"}}\n").unwrap();
        assert!(!is_mid_turn(&p));
        std::fs::write(&p, "{\"type\":\"user\",\"message\":{\"content\":[{\"type\":\"tool_result\",\"content\":\"ok\"}]}}\n").unwrap();
        assert!(is_mid_turn(&p));
    }
}
