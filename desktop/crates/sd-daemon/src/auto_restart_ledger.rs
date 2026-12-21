//! What each session was last auto-restarted for, kept on disk so a CLI that still reports its old
//! version after the restart is restarted once per version, not once per launch
//! (`AutoRestartLedger.cs`). Each kind of target is tracked apart, so one kind's restart never
//! counts as another's; within a kind only the current target's entries are kept.

use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

use crate::atomic_file;
use crate::paths;
use crate::types::SessionProvider;

pub const CLI: &str = "cli";
pub const HOST_PROTOCOL: &str = "host";
pub const CHAT_HOST: &str = "chat";

/// Per-provider env-drift kind, so recording one provider's proxy target never clears another's.
pub fn env_kind(provider: SessionProvider) -> String {
    format!("env-{provider:?}")
}

pub fn default_path() -> PathBuf {
    paths::data_dir().join("auto-restarts.json")
}

pub struct AutoRestartLedger {
    path: PathBuf,
    restarted_for: Vec<(String, String)>,
}

fn key(session_id: &str, kind: &str) -> String {
    format!("{session_id}|{kind}")
}

impl AutoRestartLedger {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let saved = atomic_file::read(&path, |text| serde_json::from_str::<Map<String, Value>>(text).ok()).unwrap_or_default();
        let mut ledger = Self { path, restarted_for: Vec::new() };
        for (k, v) in saved {
            let Value::String(target) = v else { continue };
            let k = if k.contains('|') { k } else { key(&k, CLI) };
            ledger.put(k, target);
        }
        ledger
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn position(&self, k: &str) -> Option<usize> {
        self.restarted_for.iter().position(|(existing, _)| existing.eq_ignore_ascii_case(k))
    }

    fn put(&mut self, k: String, target: String) {
        match self.position(&k) {
            Some(i) => self.restarted_for[i].1 = target,
            None => self.restarted_for.push((k, target)),
        }
    }

    pub fn done(&self, session_id: &str, target: &str, kind: &str) -> bool {
        self.position(&key(session_id, kind)).is_some_and(|i| self.restarted_for[i].1 == target)
    }

    pub fn record(&mut self, session_id: &str, target: &str, kind: &str) {
        let suffix = format!("|{kind}");
        self.restarted_for.retain(|(k, v)| !(k.ends_with(&suffix) && v != target));
        self.put(key(session_id, kind), target.to_string());
        let map: Map<String, Value> = self.restarted_for.iter().map(|(k, v)| (k.clone(), Value::String(v.clone()))).collect();
        let text = Value::Object(map).to_string();
        if !atomic_file::write(&self.path, &text) {
            paths::log_error(&format!("auto-restart ledger: could not write {}", self.path.display()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_restart_is_remembered_across_loads() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("auto-restarts.json");
        let mut ledger = AutoRestartLedger::new(&path);
        assert!(!ledger.done("s1", "2.0.2", CLI));
        ledger.record("s1", "2.0.2", CLI);
        assert!(ledger.done("s1", "2.0.2", CLI));
        let reloaded = AutoRestartLedger::new(&path);
        assert!(reloaded.done("s1", "2.0.2", CLI));
        assert!(!reloaded.done("s1", "2.0.3", CLI));
    }

    #[test]
    fn kinds_are_tracked_apart() {
        let dir = tempfile::tempdir().unwrap();
        let mut ledger = AutoRestartLedger::new(dir.path().join("l.json"));
        ledger.record("s1", "host-protocol-4", HOST_PROTOCOL);
        ledger.record("s1", "2.0.2", CLI);
        assert!(ledger.done("s1", "host-protocol-4", HOST_PROTOCOL));
        assert!(ledger.done("s1", "2.0.2", CLI));
        assert!(!ledger.done("s1", "2.0.2", HOST_PROTOCOL));
    }

    #[test]
    fn a_new_target_drops_other_sessions_entries_of_that_kind_only() {
        let dir = tempfile::tempdir().unwrap();
        let mut ledger = AutoRestartLedger::new(dir.path().join("l.json"));
        ledger.record("s1", "2.0.1", CLI);
        ledger.record("s1", "chat-host-10", CHAT_HOST);
        ledger.record("s2", "2.0.2", CLI);
        assert!(!ledger.done("s1", "2.0.1", CLI));
        assert!(ledger.done("s1", "chat-host-10", CHAT_HOST));
        assert!(ledger.done("s2", "2.0.2", CLI));
    }

    #[test]
    fn a_file_from_before_kinds_reads_as_cli_entries_and_keys_ignore_case() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("auto-restarts.json");
        std::fs::write(&path, "{\"ABC\":\"2.0.2\",\"def|host\":\"host-protocol-4\"}").unwrap();
        let ledger = AutoRestartLedger::new(&path);
        assert!(ledger.done("abc", "2.0.2", CLI));
        assert!(ledger.done("DEF", "host-protocol-4", HOST_PROTOCOL));
    }

    #[test]
    fn the_auto_restart_guard_survives_a_relaunch() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("auto-restarts.json");
        AutoRestartLedger::new(&path).record("s1", "2.1.283", CLI);
        let mut kinds = AutoRestartLedger::new(&path);
        kinds.record("s2", "host-protocol-4", HOST_PROTOCOL);
        assert!(kinds.done("s1", "2.1.283", CLI));
        assert!(kinds.done("s2", "host-protocol-4", HOST_PROTOCOL));
        assert!(!kinds.done("s2", "host-protocol-4", CLI));
        kinds.record("s3", "2.1.284", CLI);
        assert!(!kinds.done("s1", "2.1.283", CLI));
        assert!(kinds.done("s2", "host-protocol-4", HOST_PROTOCOL));
        AutoRestartLedger::new(&path).record("s1", "2.1.283", CLI);

        let relaunched = AutoRestartLedger::new(&path);
        assert!(relaunched.done("s1", "2.1.283", CLI));
        assert!(!relaunched.done("s1", "2.1.284", CLI));
        assert!(!relaunched.done("s2", "2.1.283", CLI));
    }

    #[test]
    fn the_auto_restart_guard_keeps_only_the_current_version() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("auto-restarts.json");
        let mut ledger = AutoRestartLedger::new(&path);
        ledger.record("s1", "2.1.283", CLI);
        ledger.record("s2", "2.1.284", CLI);

        let relaunched = AutoRestartLedger::new(&path);
        assert!(!relaunched.done("s1", "2.1.283", CLI));
        assert!(relaunched.done("s2", "2.1.284", CLI));
        assert!(!std::fs::read_to_string(&path).unwrap().contains("s1"));
    }

    #[test]
    fn env_kinds_stay_isolated_per_provider() {
        let dir = tempfile::tempdir().unwrap();
        let mut ledger = AutoRestartLedger::new(dir.path().join("auto-restarts.json"));
        let agy = env_kind(SessionProvider::Agy);
        let claude = env_kind(SessionProvider::Claude);

        ledger.record("s-agy", "env-CLOUD_CODE_URL=http://127.0.0.1:8330", &agy);
        ledger.record("s-claude", "env-ANTHROPIC_BASE_URL=http://127.0.0.1:8317", &claude);
        assert!(ledger.done("s-agy", "env-CLOUD_CODE_URL=http://127.0.0.1:8330", &agy));
        assert!(ledger.done("s-claude", "env-ANTHROPIC_BASE_URL=http://127.0.0.1:8317", &claude));

        ledger.record("s-agy-2", "env-none", &agy);
        assert!(!ledger.done("s-agy", "env-CLOUD_CODE_URL=http://127.0.0.1:8330", &agy));
        assert!(ledger.done("s-agy-2", "env-none", &agy));
        assert!(ledger.done("s-claude", "env-ANTHROPIC_BASE_URL=http://127.0.0.1:8317", &claude));
    }

    #[test]
    fn env_kinds_are_per_provider() {
        assert_eq!("env-Claude", env_kind(SessionProvider::Claude));
        assert_eq!("env-Agy", env_kind(SessionProvider::Agy));
        assert_ne!(env_kind(SessionProvider::Codex), env_kind(SessionProvider::OpenCode));
    }
}
