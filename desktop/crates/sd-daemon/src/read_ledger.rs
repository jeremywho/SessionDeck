//! When each session was last in view, by session id (`ReadLedger.cs`).
//!
//! A session that finished a turn after that is unread: it has results waiting that have not been
//! looked at. Lives in settings (`Settings::read_at`) so the badges mean the same thing after a
//! relaunch as before it. Session ids match without regard to case.

use std::collections::{BTreeMap, HashSet};

use chrono::{DateTime, Duration, Utc};

/// Unix milliseconds of `at`.
pub fn ms(at: DateTime<Utc>) -> i64 {
    at.timestamp_millis()
}

/// The UTC moment `ms` names; `None` for values chrono cannot represent.
pub fn from_ms(ms: i64) -> Option<DateTime<Utc>> {
    DateTime::<Utc>::from_timestamp_millis(ms)
}

/// The key in `map` that equals `key` without regard to case.
pub fn key_ci<V>(map: &BTreeMap<String, V>, key: &str) -> Option<String> {
    if map.contains_key(key) {
        return Some(key.to_string());
    }
    map.keys().find(|k| k.eq_ignore_ascii_case(key)).cloned()
}

/// The value in `map` under `key`, matched without regard to case.
pub fn get_ci<'a, V>(map: &'a BTreeMap<String, V>, key: &str) -> Option<&'a V> {
    match map.get(key) {
        Some(v) => Some(v),
        None => map.iter().find(|(k, _)| k.eq_ignore_ascii_case(key)).map(|(_, v)| v),
    }
}

pub struct ReadLedger<'a> {
    read_at: &'a mut BTreeMap<String, i64>,
}

impl<'a> ReadLedger<'a> {
    pub fn new(read_at: &'a mut BTreeMap<String, i64>) -> Self {
        Self { read_at }
    }

    /// Finished (at `last_changed`) later than it was last seen, or never seen.
    pub fn is_unread(&self, session_id: &str, last_changed: DateTime<Utc>) -> bool {
        !session_id.is_empty()
            && match get_ci(self.read_at, session_id) {
                Some(&seen) => ms(last_changed) > seen,
                None => true,
            }
    }

    /// The session is in view now. Returns whether anything changed.
    pub fn mark_read(&mut self, session_id: &str, now: DateTime<Utc>) -> bool {
        if session_id.is_empty() {
            return false;
        }
        self.raise(session_id, ms(now))
    }

    /// Fold in read marks kept elsewhere (a phone's): each session keeps its later mark. Returns whether anything moved.
    pub fn merge(&mut self, other: &BTreeMap<String, i64>) -> bool {
        let mut changed = false;
        for (session_id, &at) in other {
            if session_id.is_empty() {
                continue;
            }
            if self.raise(session_id, at) {
                changed = true;
            }
        }
        changed
    }

    /// Forget sessions gone for longer than `keep`; the live ones stay whatever their age.
    pub fn prune<'s>(&mut self, live_session_ids: impl IntoIterator<Item = &'s str>, now: DateTime<Utc>, keep: Duration) -> usize {
        let live: HashSet<String> = live_session_ids.into_iter().map(str::to_lowercase).collect();
        let cutoff = ms(now - keep);
        let stale: Vec<String> = self
            .read_at
            .iter()
            .filter(|(k, v)| !live.contains(&k.to_lowercase()) && **v < cutoff)
            .map(|(k, _)| k.clone())
            .collect();
        for k in &stale {
            self.read_at.remove(k);
        }
        stale.len()
    }

    fn raise(&mut self, session_id: &str, at: i64) -> bool {
        let key = key_ci(self.read_at, session_id).unwrap_or_else(|| session_id.to_string());
        match self.read_at.get(&key) {
            Some(&seen) if seen >= at => false,
            _ => {
                self.read_at.insert(key, at);
                true
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};

    use chrono::TimeZone;
    use sd_protocol::{DeckColumn, DeckLayout, RelaySettings, SessionGroup, Settings};
    use serde_json::Value;

    use super::*;
    use crate::{atomic_file, settings_io};

    fn t0() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 10, 4, 9, 0, 0).unwrap()
    }

    fn at(minutes: i64) -> DateTime<Utc> {
        t0() + Duration::minutes(minutes)
    }

    #[test]
    fn a_session_that_finished_after_it_was_last_seen_is_unread_and_viewing_it_clears_that() {
        let mut map = BTreeMap::new();
        let mut ledger = ReadLedger::new(&mut map);
        assert!(ledger.is_unread("s1", at(10)));
        assert!(ledger.mark_read("s1", at(5)));
        assert!(ledger.is_unread("s1", at(10)));
        assert!(ledger.mark_read("s1", at(10)));
        assert!(!ledger.is_unread("s1", at(10)));
        assert!(!ledger.mark_read("s1", at(10)));
        assert!(!ledger.is_unread("s1", at(3)));
        assert!(!ledger.is_unread("", at(3)));
        assert!(!ledger.mark_read("", at(30)));
    }

    #[test]
    fn session_ids_match_without_regard_to_case() {
        let mut map = BTreeMap::from([("ABC-1".to_string(), ms(at(10)))]);
        let mut ledger = ReadLedger::new(&mut map);
        assert!(!ledger.is_unread("abc-1", at(9)));
        assert!(ledger.mark_read("abc-1", at(12)));
        assert_eq!(map.len(), 1);
        assert_eq!(map["ABC-1"], ms(at(12)));
    }

    #[test]
    fn pruning_forgets_only_sessions_gone_for_a_month() {
        let mut map = BTreeMap::from([
            ("old-gone".to_string(), ms(at(0))),
            ("old-live".to_string(), ms(at(0))),
            ("new-gone".to_string(), ms(at(0) + Duration::days(29))),
        ]);
        let mut ledger = ReadLedger::new(&mut map);
        assert_eq!(ledger.prune(["OLD-LIVE"], at(0) + Duration::days(31), Duration::days(30)), 1);
        assert_eq!(map.keys().cloned().collect::<Vec<_>>(), vec!["new-gone", "old-live"]);
    }

    #[test]
    fn the_deck_folds_a_phones_marks_into_its_ledger_keeping_the_later_one() {
        let mut mine = BTreeMap::from([("s1".to_string(), ms(at(10))), ("s2".to_string(), ms(at(1)))]);
        let other = BTreeMap::from([
            ("s1".to_string(), ms(at(4))),
            ("s2".to_string(), ms(at(7))),
            ("s3".to_string(), ms(at(2))),
            (String::new(), 5),
        ]);
        let mut ledger = ReadLedger::new(&mut mine);
        assert!(ledger.merge(&other));
        assert!(!ledger.is_unread("s2", at(6)));
        assert!(ledger.is_unread("s2", at(8)));
        assert!(!ledger.merge(&BTreeMap::from([("s2".to_string(), ms(at(7)))])));
        assert_eq!(mine["s1"], ms(at(10)));
        assert_eq!(mine["s2"], ms(at(7)));
        assert_eq!(mine["s3"], ms(at(2)));
        assert!(!mine.contains_key(""));
    }

    #[test]
    fn the_ledger_survives_a_save_and_load_and_is_absent_until_seeded() {
        assert!(Settings::default().read_at.is_none());
        let s = Settings { read_at: Some(BTreeMap::from([("s1".to_string(), 123)])), ..Default::default() };
        let back: Settings = serde_json::from_str(&settings_io::to_disk_json(&s)).unwrap();
        assert_eq!(back.read_at.unwrap()["s1"], 123);
    }

    // ---------------- settings_io round trips (SettingsRoundTripTests) ----------------

    fn round_trip(s: &Settings) -> Settings {
        serde_json::from_str(&settings_io::to_disk_json(s)).unwrap()
    }

    #[test]
    fn session_groups_survive_a_save_and_load() {
        let mut s = Settings { row_order: sd_protocol::ROW_ORDER_NAME.into(), ..Default::default() };
        s.session_groups.push(SessionGroup {
            name: "bz".into(),
            collapsed: true,
            members: vec!["sid-1".into(), "sid-2".into()],
            ..Default::default()
        });
        let back = round_trip(&s);
        assert_eq!(back.session_groups.len(), 1);
        let g = &back.session_groups[0];
        assert_eq!((g.name.as_str(), g.collapsed), ("bz", true));
        assert_eq!(g.members, vec!["sid-1", "sid-2"]);
        assert_eq!(back.row_order, sd_protocol::ROW_ORDER_NAME);
    }

    #[test]
    fn nested_keys_this_build_does_not_know_are_written_back_unchanged() {
        let json = r##"{"Deck":{"Focused":1,"Split":"rows","Columns":[{"Hosts":["a"],"Pinned":[true]}]},"SessionGroups":[{"Name":"bz","Color":"#f00","Members":["s"]}]}"##;
        let s: Settings = serde_json::from_str(json).unwrap();
        let root: Value = serde_json::from_str(&settings_io::to_disk_json(&s)).unwrap();
        assert_eq!(root["Deck"]["Split"], "rows");
        assert_eq!(root["Deck"]["Columns"][0]["Pinned"], serde_json::json!([true]));
        assert_eq!(root["SessionGroups"][0]["Color"], "#f00");
    }

    #[test]
    fn deck_layout_window_state_and_groups_survive_a_save_and_load() {
        let s = Settings {
            window_maximized: true,
            window_left: Some(10.0),
            window_top: Some(20.0),
            window_width: 3413.0,
            window_height: 1392.0,
            zoom: 1.2,
            deck: DeckLayout {
                focused: 2,
                columns: vec![DeckColumn {
                    hosts: vec!["a".into(), "b".into()],
                    sessions: vec!["s-a".into(), "s-b".into()],
                    active: "b".into(),
                    fraction: 0.25,
                    ..Default::default()
                }],
                closed_hosts: vec!["c".into()],
                closed_sessions: vec!["s-c".into()],
                ..Default::default()
            },
            ..Default::default()
        };
        let back = round_trip(&s);
        assert!(back.window_maximized);
        assert_eq!(
            (back.window_left, back.window_top, back.window_width, back.window_height, back.zoom),
            (Some(10.0), Some(20.0), 3413.0, 1392.0, 1.2)
        );
        assert_eq!(back.deck.columns.len(), 1);
        let col = &back.deck.columns[0];
        assert_eq!(col.hosts, vec!["a", "b"]);
        assert_eq!(col.sessions, vec!["s-a", "s-b"]);
        assert_eq!((col.active.as_str(), col.fraction), ("b", 0.25));
        assert_eq!(back.deck.focused, 2);
        assert_eq!(back.deck.closed_hosts, vec!["c"]);
        assert_eq!(back.deck.closed_sessions, vec!["s-c"]);
    }

    #[test]
    fn a_settings_file_written_before_the_desktop_layout_fields_loads_their_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        fs::write(&path, r#"{"Theme":"Light","Zoom":1.25,"WindowWidth":1200,"FlagsVersion":2}"#).unwrap();
        let parsed: Settings = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        for s in [settings_io::load(&path), settings_io::peek(&path), parsed] {
            assert_eq!((s.theme.as_str(), s.zoom, s.window_width), ("Light", 1.25, 1200.0));
            assert_eq!(s.sidebar_width, 0.0);
            assert_eq!(s.chat_zoom, 1.0);
            assert_eq!(s.chat_column_width, None);
            assert!(s.unknown.is_empty());
        }
    }

    #[test]
    fn desktop_layout_fields_survive_a_save_and_load() {
        let s = Settings { sidebar_width: 312.5, chat_zoom: 1.3, chat_column_width: Some(1040.0), ..Default::default() };
        let back = round_trip(&s);
        assert_eq!((back.sidebar_width, back.chat_zoom, back.chat_column_width), (312.5, 1.3, Some(1040.0)));
        let cleared = round_trip(&Settings { chat_column_width: None, ..Default::default() });
        assert_eq!(cleared.chat_column_width, None);
    }

    #[test]
    fn keys_this_build_does_not_know_are_written_back_unchanged() {
        let s: Settings = serde_json::from_str(r#"{"TerminalOpacity": 90, "FutureThing": {"a": [1, 2]}, "FutureFlag": true}"#).unwrap();
        assert_eq!(s.terminal_opacity, 90);
        let root: Value = serde_json::from_str(&settings_io::to_disk_json(&s)).unwrap();
        assert_eq!(root["FutureThing"]["a"], serde_json::json!([1, 2]));
        assert_eq!(root["FutureFlag"], true);
    }

    #[test]
    fn pull_request_pane_settings_survive_a_save_and_load() {
        assert!(round_trip(&Settings { pr_pane_introduced: true, ..Default::default() }).pr_pane_introduced);
        assert!(!Settings::default().pr_pane_introduced);

        let mut s = Settings::default();
        s.pr_repo_roots.push(r"E:\src".into());
        s.pr_expanded_series.push("acme/web|Sweep".into());
        s.pr_collapsed_sections.push("Draft".into());
        let back = round_trip(&s);
        assert_eq!(back.pr_repo_roots, vec![r"C:\Repos", r"C:\Data\Repos", r"E:\src"]);
        assert_eq!(back.pr_expanded_series, vec!["acme/web|Sweep"]);
        assert_eq!(back.pr_collapsed_sections, vec!["Draft"]);
    }

    #[test]
    fn relay_settings_round_trip_and_gateway_keeps_unknown_keys() {
        let mut s = Settings::default();
        s.gateway.relay.enabled = true;
        s.gateway.relay.key = "a".repeat(32) + &"b".repeat(32);
        s.gateway.relay.public_url = "https://x.example".into();
        let back = round_trip(&s);
        assert!(back.gateway.relay.enabled);
        assert_eq!(back.gateway.relay.key, "a".repeat(32) + &"b".repeat(32));
        assert_eq!(back.gateway.relay.public_url, "https://x.example");

        let s: Settings = serde_json::from_str(r#"{"Gateway":{"Enabled":true,"Port":7420,"Future":{"a":1}}}"#).unwrap();
        let root: Value = serde_json::from_str(&settings_io::to_disk_json(&s)).unwrap();
        assert_eq!(root["Gateway"]["Future"]["a"], 1);
    }

    #[test]
    fn relay_defaults_match_the_deployment() {
        let r = RelaySettings::default();
        assert!(!r.enabled);
        assert_eq!(
            (r.ssh_host.as_str(), r.ssh_port, r.ssh_user.as_str(), r.remote_port, r.public_url.as_str(), r.key.as_str()),
            ("0a.gg", 2222, "sdtunnel", 8103, "https://sessiondeck.0a.gg", "")
        );
    }

    // ---------------- atomic_file through settings (AtomicWriteTests) ----------------

    fn arranged(group: &str) -> Settings {
        let mut s = Settings { flags_version: 2, ..Default::default() };
        s.session_groups.push(SessionGroup {
            name: group.into(),
            collapsed: true,
            members: vec!["s1".into(), "s2".into()],
            ..Default::default()
        });
        s.deck = DeckLayout {
            focused: 1,
            columns: vec![
                DeckColumn {
                    hosts: vec!["a".into(), "b".into()],
                    sessions: vec!["s1".into(), "s2".into()],
                    active: "b".into(),
                    fraction: 0.6,
                    ..Default::default()
                },
                DeckColumn {
                    hosts: vec!["c".into()],
                    sessions: vec!["s3".into()],
                    active: "c".into(),
                    fraction: 0.4,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        s
    }

    fn assert_arranged(s: &Settings, group: &str) {
        assert_eq!(s.session_groups.len(), 1);
        let g = &s.session_groups[0];
        assert_eq!((g.name.as_str(), g.collapsed), (group, true));
        assert_eq!(g.members, vec!["s1", "s2"]);
        assert_eq!(s.deck.columns.len(), 2);
        assert_eq!(s.deck.columns[0].hosts, vec!["a", "b"]);
        assert_eq!((s.deck.columns[0].active.as_str(), s.deck.columns[0].fraction, s.deck.focused), ("b", 0.6, 1));
    }

    fn corrupt_files(dir: &Path) -> Vec<PathBuf> {
        fs::read_dir(dir)
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| p.file_name().unwrap().to_string_lossy().starts_with("settings.json.corrupt-"))
            .collect()
    }

    #[test]
    fn a_crash_between_the_temp_write_and_the_swap_leaves_the_old_file_whole() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        assert!(settings_io::save(&path, &arranged("before")));
        let before = fs::read_to_string(&path).unwrap();

        let json = settings_io::to_disk_json(&arranged("after"));
        let cut = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            atomic_file::write_with_hook(&path, &json, Some(&|_: &Path| panic!("power cut")))
        }));
        assert!(cut.is_err());

        assert_eq!(fs::read_to_string(&path).unwrap(), before);
        assert_arranged(&settings_io::load(&path), "before");
    }

    #[test]
    fn a_truncated_settings_file_loads_the_last_good_copy_and_is_kept_aside() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        settings_io::save(&path, &arranged("first"));
        settings_io::save(&path, &arranged("second"));
        let whole = fs::read(&path).unwrap();
        let truncated = whole[..whole.len() / 2].to_vec();
        fs::write(&path, &truncated).unwrap();

        let loaded = settings_io::load(&path);
        assert_arranged(&loaded, "first");

        let aside = corrupt_files(dir.path());
        assert_eq!(aside.len(), 1);
        settings_io::save(&path, &loaded);
        assert_eq!(fs::read(&aside[0]).unwrap(), truncated);
        assert_arranged(&settings_io::load(&path), "first");
    }

    #[test]
    fn an_empty_settings_file_is_not_saved_over_with_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        settings_io::save(&path, &arranged("kept"));
        settings_io::save(&path, &arranged("kept"));
        fs::write(&path, "").unwrap();

        assert_arranged(&settings_io::load(&path), "kept");
        assert_eq!(corrupt_files(dir.path()).len(), 1);
    }

    #[cfg(windows)]
    #[test]
    fn a_damaged_file_that_cannot_be_moved_aside_is_never_written_over() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        fs::write(&path, r#"{"SessionGroups":[{"Name":"bz""#).unwrap();
        {
            let _held = fs::OpenOptions::new().read(true).share_mode(0x0000_0001).open(&path).unwrap();
            settings_io::load(&path);
        }
        settings_io::save(&path, &Settings { flags_version: 2, ..Default::default() });
        assert_eq!(fs::read_to_string(&path).unwrap(), r#"{"SessionGroups":[{"Name":"bz""#);
    }

    #[test]
    fn a_leftover_temp_file_from_a_crash_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        settings_io::save(&path, &arranged("real"));
        let mut tmp = path.as_os_str().to_os_string();
        tmp.push(".tmp");
        fs::write(PathBuf::from(tmp), r#"{"Session"#).unwrap();
        assert_arranged(&settings_io::load(&path), "real");
        settings_io::save(&path, &arranged("next"));
        assert_arranged(&settings_io::load(&path), "next");
    }
}
