//! When a phone last looked at each session (`Gateway/PhoneReadStore.cs`).
//!
//! By session id, unix ms on this machine's clock. The gateway is the only writer; the deck reads
//! the file and folds it into its own read ledger, so a session opened on the phone stops being
//! unread on the desktop. The deck's ledger stays the deck's to write: two processes never write
//! one file.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use chrono::{DateTime, Duration, Utc};

use crate::atomic_file;
use crate::read_ledger::{key_ci, ms};

pub const FILE_NAME: &str = "phone-read.json";

fn keep() -> Duration {
    Duration::days(30)
}

pub struct PhoneReadStore {
    path: PathBuf,
    read_at: Mutex<BTreeMap<String, i64>>,
}

impl PhoneReadStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let read_at = read(&path);
        Self { path, read_at: Mutex::new(read_at) }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// A phone has the session in view now. Returns whether the record moved forward.
    pub fn mark(&self, session_id: &str, now_utc: DateTime<Utc>) -> bool {
        if session_id.trim().is_empty() {
            return false;
        }
        let at = ms(now_utc);
        let mut map = self.read_at.lock().unwrap_or_else(|e| e.into_inner());
        let key = key_ci(&map, session_id).unwrap_or_else(|| session_id.to_string());
        if map.get(&key).is_some_and(|&seen| seen >= at) {
            return false;
        }
        map.insert(key, at);
        let cutoff = ms(now_utc - keep());
        map.retain(|_, v| *v >= cutoff);
        let json = serde_json::to_string(&*map).unwrap_or_else(|_| "{}".into());
        atomic_file::write(&self.path, &json);
        true
    }

    /// Every mark as it stands; look ids up with `read_ledger::get_ci`.
    pub fn snapshot(&self) -> BTreeMap<String, i64> {
        self.read_at.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

/// A plain shared read for the deck: empty when there is no file or the gateway is mid-write.
pub fn read(path: &Path) -> BTreeMap<String, i64> {
    atomic_file::read_shared_string(path)
        .ok()
        .and_then(|text| serde_json::from_str::<BTreeMap<String, i64>>(&text).ok())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;

    use super::*;
    use crate::read_ledger::get_ci;

    fn at(minutes: i64) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 11, 10, 12, 0, 0).unwrap() + Duration::minutes(minutes)
    }

    #[test]
    fn a_phones_mark_only_moves_forward_and_survives_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        let store = PhoneReadStore::new(&path);
        assert!(store.mark("s1", at(5)));
        assert!(!store.mark("s1", at(3)));
        assert!(!store.mark("", at(9)));
        assert!(!store.mark("  ", at(9)));
        assert!(store.mark("s2", at(6)));
        assert_eq!(store.snapshot()["s1"], ms(at(5)));

        let reopened = PhoneReadStore::new(&path);
        assert_eq!(get_ci(&reopened.snapshot(), "S1"), Some(&ms(at(5))));
        assert_eq!(read(&path)["s2"], ms(at(6)));
        assert!(!reopened.mark("S1", at(4)));
        assert_eq!(reopened.snapshot().len(), 2);
    }

    #[test]
    fn marks_older_than_a_month_are_dropped_and_a_missing_or_broken_file_reads_as_empty() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        let store = PhoneReadStore::new(&path);
        store.mark("old", at(0));
        store.mark("new", at(0) + Duration::days(31));
        assert_eq!(store.snapshot().keys().cloned().collect::<Vec<_>>(), vec!["new"]);

        assert!(read(&dir.path().join("nowhere.json")).is_empty());
        std::fs::write(&path, "{ not json").unwrap();
        assert!(read(&path).is_empty());
        assert!(PhoneReadStore::new(&path).snapshot().is_empty());
    }
}
