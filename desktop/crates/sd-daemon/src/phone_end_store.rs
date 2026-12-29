//! The sessions a phone ended, by host id (`Gateway/PhoneEndStore.cs`).
//!
//! The gateway ends the host itself and writes the request here, and the deck finishes the job on
//! its next refresh (forgets the session so a reboot does not bring it back, closes its tab,
//! removes its row). The gateway is the only writer; the deck only reads, so two processes never
//! write one file.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};

use sd_host::HostRecord;

use crate::atomic_file;
use crate::read_ledger::{get_ci, key_ci, ms};

pub const FILE_NAME: &str = "phone-ended.json";

fn keep() -> Duration {
    Duration::days(1)
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct Ended {
    pub session_id: String,
    pub at_ms: i64,
}

impl Ended {
    pub fn new(session_id: impl Into<String>, at_ms: i64) -> Self {
        Self { session_id: session_id.into(), at_ms }
    }
}

pub struct PhoneEndStore {
    path: PathBuf,
    ended: Mutex<BTreeMap<String, Ended>>,
}

impl PhoneEndStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let ended = read(&path);
        Self { path, ended: Mutex::new(ended) }
    }

    pub fn mark(&self, host_id: &str, session_id: &str, now_utc: DateTime<Utc>) {
        let at = ms(now_utc);
        let mut map = self.ended.lock().unwrap_or_else(|e| e.into_inner());
        let key = key_ci(&map, host_id).unwrap_or_else(|| host_id.to_string());
        map.insert(key, Ended::new(session_id, at));
        let cutoff = ms(now_utc - keep());
        map.retain(|_, e| e.at_ms >= cutoff);
        let json = serde_json::to_string(&*map).unwrap_or_else(|_| "{}".into());
        atomic_file::write(&self.path, &json);
    }
}

/// A plain shared read for the deck: empty when there is no file or the gateway is mid-write.
pub fn read(path: &Path) -> BTreeMap<String, Ended> {
    atomic_file::read_shared_string(path)
        .ok()
        .and_then(|text| serde_json::from_str::<BTreeMap<String, Ended>>(&text).ok())
        .unwrap_or_default()
}

/// What the deck still has to do for one ended host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Step {
    pub host: HostRecord,
    pub session_id: String,
    pub kill: bool,
    pub remove: bool,
}

/// The deck's share of each end a phone asked for, against the hosts it has now.
///
/// A host still running is ended again (the gateway's request may not have reached it); one that
/// has stopped is removed. Its session is forgotten on every pass until then, since the deck
/// remembers a session again for as long as it sees it running. Ends already carried out (`done`,
/// host ids compared without case), and hosts the deck never had, are skipped.
pub fn plan<'a>(ended: &BTreeMap<String, Ended>, hosts: impl IntoIterator<Item = &'a HostRecord>, done: &HashSet<String>) -> Vec<Step> {
    let mut steps = Vec::new();
    for host in hosts {
        if done.contains(&host.id.to_lowercase()) {
            continue;
        }
        let Some(end) = get_ci(ended, &host.id) else {
            continue;
        };
        let session = if host.session_id.is_empty() { end.session_id.clone() } else { host.session_id.clone() };
        let stopped = host.has_exited() || host.hibernated;
        steps.push(Step { host: host.clone(), session_id: session, kill: !stopped, remove: stopped });
    }
    steps
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;

    use super::*;

    fn t0() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 11, 13, 18, 0, 0).unwrap()
    }

    #[test]
    fn an_end_is_kept_by_host_until_a_day_has_passed_and_the_deck_reads_it_back() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(FILE_NAME);
        let store = PhoneEndStore::new(&file);
        store.mark("host00000001", "sess-1", t0());
        store.mark("host00000002", "sess-2", t0() + Duration::hours(2));
        let back = read(&file);
        assert_eq!(get_ci(&back, "HOST00000001").unwrap().session_id, "sess-1");
        assert_eq!(back["host00000002"].session_id, "sess-2");

        PhoneEndStore::new(&file).mark("host00000003", "sess-3", t0() + Duration::hours(25));
        assert_eq!(read(&file).keys().cloned().collect::<Vec<_>>(), vec!["host00000002", "host00000003"]);
        assert!(read(&dir.path().join("missing.json")).is_empty());
        std::fs::write(&file, "{ not json").unwrap();
        assert!(read(&file).is_empty());
    }

    #[test]
    fn the_file_is_pascal_case_as_the_gateway_writes_it() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(FILE_NAME);
        PhoneEndStore::new(&file).mark("h1", "s1", t0());
        let text = std::fs::read_to_string(&file).unwrap();
        assert_eq!(text, format!(r#"{{"h1":{{"SessionId":"s1","AtMs":{}}}}}"#, ms(t0())));
    }

    #[test]
    fn the_deck_ends_what_still_runs_removes_what_has_stopped_and_forgets_each_session() {
        let ended = BTreeMap::from([
            ("running00001".to_string(), Ended::new("sess-run", 1)),
            ("stopped00001".to_string(), Ended::new("sess-stop", 1)),
            ("neversession".to_string(), Ended::new("sess-from-phone", 1)),
            ("notondeck001".to_string(), Ended::new("sess-gone", 1)),
            ("donealready1".to_string(), Ended::new("sess-done", 1)),
        ]);
        let host = |id: &str, session: &str, exited: bool| HostRecord {
            id: id.into(),
            session_id: session.into(),
            exit_code: exited.then_some(0),
            ..Default::default()
        };
        let hosts = [
            host("running00001", "sess-run", false),
            host("stopped00001", "sess-stop", true),
            host("neversession", "", false),
            host("donealready1", "sess-done", true),
            host("untouched001", "sess-other", false),
        ];
        let done = HashSet::from(["donealready1".to_string()]);
        let steps: Vec<_> = plan(&ended, &hosts, &done)
            .into_iter()
            .map(|s| (s.host.id, s.session_id, s.kill, s.remove))
            .collect();
        assert_eq!(
            steps,
            vec![
                ("running00001".to_string(), "sess-run".to_string(), true, false),
                ("stopped00001".to_string(), "sess-stop".to_string(), false, true),
                ("neversession".to_string(), "sess-from-phone".to_string(), true, false),
            ]
        );
    }
}
