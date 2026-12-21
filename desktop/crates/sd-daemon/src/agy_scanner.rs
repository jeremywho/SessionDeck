//! What the Antigravity CLI says about its own conversations, from the files it writes under
//! `~/.gemini/antigravity-cli` (`AgyScanner.cs`). Each `agy` process logs its pid and the
//! conversation it opened to `log/cli-<stamp>.log`; a `/rename` lands in `history.jsonl` as a slash
//! command on that conversation.

use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use chrono::{DateTime, TimeDelta, Utc};
use regex::Regex;
use serde_json::Value;

use crate::native::ProcessTable;

static PID_LINE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"Starting language server process with pid (\d+)").expect("pid regex"));
static CONVERSATION_LINE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?:Created conversation|found conversation) ([0-9a-f-]{36})").expect("conversation regex"));
static RENAME_COMMAND: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^/rename\s+(.+)$").expect("rename regex"));

const REFRESH: Duration = Duration::from_secs(5);

pub fn root() -> PathBuf {
    crate::paths::user_home().join(".gemini").join("antigravity-cli")
}

#[derive(Default)]
struct State {
    scanned_at: Option<Instant>,
    conversation_by_pid: HashMap<u32, String>,
    name_by_conversation: HashMap<String, String>,
}

static STATE: LazyLock<Mutex<State>> = LazyLock::new(|| Mutex::new(State::default()));

fn with_state<T>(f: impl FnOnce(&State) -> T) -> T {
    let mut st = STATE.lock().unwrap_or_else(|e| e.into_inner());
    if st.scanned_at.is_none_or(|at| at.elapsed() >= REFRESH) {
        st.scanned_at = Some(Instant::now());
        let root = root();
        if root.is_dir() {
            st.conversation_by_pid = conversations_by_pid(&root.join("log"), Utc::now());
            st.name_by_conversation = names_from_history(&root.join("history.jsonl"));
        }
    }
    f(&st)
}

/// The conversation name for the agy process at `pid`, or empty when unknown.
pub fn name_for(pid: u32) -> String {
    with_state(|st| {
        st.conversation_by_pid.get(&pid).and_then(|id| st.name_by_conversation.get(&id.to_lowercase())).cloned().unwrap_or_default()
    })
}

/// The latest `/rename` of a conversation known by id (from its hooks), or empty.
pub fn name_for_conversation(conversation_id: &str) -> String {
    with_state(|st| st.name_by_conversation.get(&conversation_id.to_lowercase()).cloned().unwrap_or_default())
}

pub fn conversation_for(pid: u32) -> String {
    with_state(|st| st.conversation_by_pid.get(&pid).cloned().unwrap_or_default())
}

/// Pid to conversation, from the per-process logs written in the last two days; the last
/// conversation a log names wins.
pub fn conversations_by_pid(log_dir: &Path, now: DateTime<Utc>) -> HashMap<u32, String> {
    let mut map = HashMap::new();
    let Ok(entries) = std::fs::read_dir(log_dir) else { return map };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_lowercase();
        if !(name.starts_with("cli-") && name.ends_with(".log")) {
            continue;
        }
        let Some(written) = entry.metadata().ok().and_then(|m| m.modified().ok()) else { continue };
        if now - DateTime::<Utc>::from(written) > TimeDelta::days(2) {
            continue;
        }
        let mut pid = 0u32;
        let mut conversation = String::new();
        read_lines(&entry.path(), |line| {
            if pid == 0
                && let Some(p) = PID_LINE.captures(line)
            {
                pid = p[1].parse().unwrap_or(0);
            }
            if let Some(c) = CONVERSATION_LINE.captures(line) {
                conversation = c[1].to_string();
            }
        });
        if pid > 0 && !conversation.is_empty() {
            map.insert(pid, conversation);
        }
    }
    map
}

/// Conversation (lowercased) to its latest `/rename`, from the command history.
pub fn names_from_history(history_path: &Path) -> HashMap<String, String> {
    let mut names = HashMap::new();
    read_lines(history_path, |line| {
        if !line.contains("/rename") {
            return;
        }
        let Ok(r) = serde_json::from_str::<Value>(line) else { return };
        let display = r.get("display").and_then(Value::as_str).unwrap_or("");
        let id = r.get("conversationId").and_then(Value::as_str).unwrap_or("");
        if id.is_empty() {
            return;
        }
        if let Some(m) = RENAME_COMMAND.captures(display.trim()) {
            names.insert(id.to_lowercase(), m[1].trim().to_string());
        }
    });
    names
}

fn read_lines(path: &Path, mut each: impl FnMut(&str)) {
    let Ok(f) = std::fs::File::open(path) else { return };
    let mut reader = BufReader::new(f);
    let mut buf = Vec::new();
    while matches!(reader.read_until(b'\n', &mut buf), Ok(n) if n > 0) {
        let line = String::from_utf8_lossy(&buf);
        each(line.trim_end_matches(['\n', '\r']));
        buf.clear();
    }
}

/// The agy process under the host's shell, if any: the one fewest hops below `child_pid` (the child
/// itself counts), the lowest pid on a tie, so the answer does not depend on map order.
pub fn agy_pid_under(child_pid: u32, table: &ProcessTable) -> u32 {
    let mut best: Option<(usize, u32)> = None;
    for (&pid, (parent, name)) in table {
        if !name.eq_ignore_ascii_case("agy.exe") {
            continue;
        }
        let hops = if pid == child_pid {
            Some(0)
        } else {
            let mut p = *parent;
            let mut found = None;
            for hop in 0..6 {
                if p == 0 {
                    break;
                }
                if p == child_pid {
                    found = Some(hop + 1);
                    break;
                }
                p = table.get(&p).map(|(up, _)| *up).unwrap_or(0);
            }
            found
        };
        if let Some(h) = hops
            && best.is_none_or(|b| (h, pid) < b)
        {
            best = Some((h, pid));
        }
    }
    best.map(|(_, pid)| pid).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_process_log_maps_its_pid_to_the_conversation_it_opened() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("log");
        std::fs::create_dir_all(&log).unwrap();
        std::fs::write(
            log.join("cli-20261028_160142.log"),
            "I1028 16:01:42.413186      98 server.go:1847] Starting language server process with pid 98032\n\
             I1028 16:01:42.415677      98 server.go:1903] Language server version: 1.4.9\n\
             I1028 16:01:47.204690     883 server.go:1225] Created conversation b34a47d3-a8cf-4e41-98cc-7eca5276e0f5 (backend=BACKEND_TYPE_UNSPECIFIED)\n\
             I1028 16:01:47.204690     883 server.go:3268] GetConversationDetail: found conversation b34a47d3-a8cf-4e41-98cc-7eca5276e0f5 (active=true)\n",
        )
        .unwrap();
        std::fs::write(
            log.join("cli-20261028_113957.log"),
            "I1028 11:39:57.000000      98 server.go:1847] Starting language server process with pid 11664\n\
             I1028 11:41:00.000000     883 server.go:3268] GetConversationDetail: found conversation cd6eb9bd-12ad-4d1c-a32e-90958d14b685 (active=true)\n",
        )
        .unwrap();
        let old = log.join("cli-20261001_000000.log");
        std::fs::write(
            &old,
            "I1001 00:00:00.000000      98 server.go:1847] Starting language server process with pid 5\nCreated conversation 00000000-0000-0000-0000-000000000000\n",
        )
        .unwrap();
        crate::subagent_counter::set_mtime(&old, Utc::now() - TimeDelta::days(10));

        let map = conversations_by_pid(&log, Utc::now());
        assert_eq!(map[&98032], "b34a47d3-a8cf-4e41-98cc-7eca5276e0f5");
        assert_eq!(map[&11664], "cd6eb9bd-12ad-4d1c-a32e-90958d14b685");
        assert!(!map.contains_key(&5));
    }

    #[test]
    fn the_latest_rename_in_the_history_names_the_conversation() {
        let dir = tempfile::tempdir().unwrap();
        let history = dir.path().join("history.jsonl");
        std::fs::write(
            &history,
            "{\"display\":\"I guess it was a model usage limit\",\"timestamp\":\"1793221684438\",\"workspace\":\"C:\\\\Users\\\\Jeremy\",\"conversationId\":\"cd6eb9bd-12ad-4d1c-a32e-90958d14b685\"}\n\
             {\"display\":\"/rename Oura v1\",\"timestamp\":\"1793221736641\",\"workspace\":\"C:\\\\Users\\\\Jeremy\",\"conversationId\":\"b34a47d3-a8cf-4e41-98cc-7eca5276e0f5\",\"type\":\"slash_command\"}\n\
             not json\n\
             {\"display\":\"/rename Oura\",\"timestamp\":\"1793221736999\",\"workspace\":\"C:\\\\Users\\\\Jeremy\",\"conversationId\":\"b34a47d3-a8cf-4e41-98cc-7eca5276e0f5\",\"type\":\"slash_command\"}\n",
        )
        .unwrap();
        let names = names_from_history(&history);
        assert_eq!(names["b34a47d3-a8cf-4e41-98cc-7eca5276e0f5"], "Oura");
        assert!(!names.contains_key("cd6eb9bd-12ad-4d1c-a32e-90958d14b685"));
        assert!(names_from_history(&dir.path().join("missing.jsonl")).is_empty());
    }

    #[test]
    fn the_agy_process_under_a_hosts_shell_is_found_and_another_panes_is_not() {
        let table: ProcessTable = [
            (100, (1, "SessionDeck.exe")),
            (200, (100, "pwsh.exe")),
            (300, (200, "agy.exe")),
            (310, (300, "agy.exe")),
            (400, (100, "pwsh.exe")),
            (500, (400, "claude.exe")),
        ]
        .into_iter()
        .map(|(pid, (parent, name))| (pid, (parent, name.to_string())))
        .collect();
        assert_eq!(agy_pid_under(200, &table), 300);
        assert_eq!(agy_pid_under(400, &table), 0);
        assert_eq!(agy_pid_under(999, &table), 0);
        assert_eq!(agy_pid_under(300, &table), 300);
    }
}
