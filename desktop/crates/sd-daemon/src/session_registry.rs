//! The set of live interactive sessions, persisted to `active-sessions.json` so they can be offered
//! for restore after a crash or reboot (`SessionRegistry.cs`). Snapshot-on-change: the file mirrors
//! the last live set this process saw, so a crash leaves exactly what was running, while a graceful
//! close is removed on the next scan. Writes stop once the registry is frozen at OS session end: a
//! shutdown otherwise looks like every session closing gracefully at once.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use chrono::{DateTime, Duration, Utc};

use crate::atomic_file;
use crate::read_ledger::{from_ms, ms};
use crate::types::{SavedSession, SessionInfo, SessionProvider};

pub const FILE_NAME: &str = "active-sessions.json";

/// How long a session stays in the file after it drops out of the live set. Windows kills the CLI
/// processes before it tells the daemon the session is ending, and a session that vanishes in that
/// window is one the reboot must bring back; a session the user ended is removed at once (`forget`).
pub const KEEP_AFTER_LOSS: Duration = Duration::minutes(10);

/// How often an unchanged live set is still rewritten so `LastSeen` keeps advancing. Without it a
/// set that stayed identical past the 7-day restore cutoff aged itself out of the restore offer.
pub const LAST_SEEN_CHECKPOINT: Duration = Duration::hours(12);

pub type SettledAtFn<'a> = &'a dyn Fn(&SessionInfo) -> Option<DateTime<Utc>>;
pub type StringOfFn<'a> = &'a dyn Fn(&SessionInfo) -> String;

#[derive(Default)]
struct State {
    last_sig: String,
    last_write: Option<DateTime<Utc>>,
    /// Session id (lower-cased) to unix ms of its last settled status change.
    settled: Option<HashMap<String, i64>>,
    /// In the order first seen, which is the tie-break when two share a `LastSeen`.
    known: Option<Vec<SavedSession>>,
    forgotten: HashSet<String>,
}

pub struct SessionRegistry {
    path: PathBuf,
    frozen: AtomicBool,
    state: Mutex<State>,
}

impl SessionRegistry {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into(), frozen: AtomicBool::new(false), state: Mutex::new(State::default()) }
    }

    /// The registry in the daemon's data folder.
    pub fn at_data_dir() -> Self {
        Self::new(crate::paths::data_dir().join(FILE_NAME))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Forget the last-written signature and time and everything read, as a fresh process would start.
    pub fn reset(&self) {
        *self.lock() = State::default();
    }

    /// Drop what was read from the file, so the next call reads it again: another writer may have changed it since.
    pub fn reload(&self) {
        let mut st = self.lock();
        st.last_sig.clear();
        st.settled = None;
        st.known = None;
    }

    /// Set when the OS announces the end of the interactive session (shutdown, restart, logoff). The
    /// CLI processes die before the daemon does, so later scans see an emptying live set; persisting
    /// that would wipe exactly the state the post-reboot restore offer needs.
    pub fn freeze(&self) {
        self.frozen.store(true, Ordering::SeqCst);
    }

    pub fn set_frozen(&self, frozen: bool) {
        self.frozen.store(frozen, Ordering::SeqCst);
    }

    pub fn is_frozen(&self) -> bool {
        self.frozen.load(Ordering::SeqCst)
    }

    pub fn load_all(&self) -> Vec<SavedSession> {
        load(&self.path)
    }

    /// When the session last settled (its last status change while not working), as last recorded.
    /// Remembered past the session leaving the live set, because a restart takes it out and brings
    /// it back under a new host. `None` when unknown.
    pub fn settled_at(&self, session_id: &str) -> Option<DateTime<Utc>> {
        if session_id.is_empty() {
            return None;
        }
        let mut st = self.lock();
        let at = *self.settled(&mut st).get(&session_id.to_lowercase())?;
        if at > 0 { from_ms(at) } else { None }
    }

    /// Every recorded settled time, by lower-cased session id.
    pub fn settled_all(&self) -> HashMap<String, i64> {
        let mut st = self.lock();
        self.settled(&mut st).clone()
    }

    fn settled<'s>(&self, st: &'s mut State) -> &'s mut HashMap<String, i64> {
        st.settled.get_or_insert_with(|| read_settled(&self.path))
    }

    fn known<'s>(&self, st: &'s mut State) -> &'s mut Vec<SavedSession> {
        st.known.get_or_insert_with(|| {
            let mut known: Vec<SavedSession> = Vec::new();
            for s in load(&self.path) {
                if s.id.is_empty() {
                    continue;
                }
                match known.iter_mut().find(|k| k.id.eq_ignore_ascii_case(&s.id)) {
                    Some(k) => *k = s,
                    None => known.push(s),
                }
            }
            known
        })
    }

    /// The user ended or removed this session: it leaves the file now and is not kept back.
    pub fn forget(&self, session_id: &str) {
        if session_id.is_empty() {
            return;
        }
        let mut st = self.lock();
        st.forgotten.insert(session_id.to_lowercase());
        let known = self.known(&mut st);
        let before = known.len();
        known.retain(|k| !k.id.eq_ignore_ascii_case(session_id));
        if known.len() != before {
            st.last_sig.clear();
            self.write(&mut st);
        }
    }

    /// `snapshot` at the present moment.
    pub fn record(&self, live: &[SessionInfo], settled_at: Option<SettledAtFn<'_>>, profile_of: Option<StringOfFn<'_>>, kind_of: Option<StringOfFn<'_>>) {
        self.snapshot(live, Utc::now(), settled_at, profile_of, kind_of);
    }

    /// Rewrite the file when anything about the live interactive set changes (not just the id set: a
    /// rename or cwd change must persist too), plus a periodic checkpoint for `LastSeen`.
    pub fn snapshot(
        &self,
        live: &[SessionInfo],
        now_utc: DateTime<Utc>,
        settled_at: Option<SettledAtFn<'_>>,
        profile_of: Option<StringOfFn<'_>>,
        kind_of: Option<StringOfFn<'_>>,
    ) {
        if self.is_frozen() {
            return;
        }
        let mut st = self.lock();
        {
            let settled = self.settled(&mut st);
            if let Some(f) = settled_at {
                for s in live {
                    if let Some(at) = f(s) {
                        settled.insert(s.session_id.to_lowercase(), ms(at));
                    }
                }
            }
        }
        let settled = st.settled.clone().unwrap_or_default();

        let now = ms(now_utc);
        let live_ids: HashSet<String> = live.iter().map(|s| s.session_id.to_lowercase()).collect();
        for s in live {
            st.forgotten.remove(&s.session_id.to_lowercase());
        }
        let known = self.known(&mut st);
        for s in live {
            let saved = SavedSession {
                id: s.session_id.clone(),
                cwd: s.cwd.clone(),
                name: s.display_name().to_string(),
                model: s.model.clone(),
                last_seen: now,
                provider: s.provider,
                last_changed: settled.get(&s.session_id.to_lowercase()).copied().unwrap_or(0),
                profile: profile_of.map(|f| f(s)).unwrap_or_default(),
                kind: kind_of.map(|f| f(s)).unwrap_or_default(),
                ..Default::default()
            };
            match known.iter_mut().find(|k| k.id.eq_ignore_ascii_case(&s.session_id)) {
                Some(k) => *k = saved,
                None => known.push(saved),
            }
        }
        let keep_ms = KEEP_AFTER_LOSS.num_milliseconds();
        let forgotten = std::mem::take(&mut st.forgotten);
        let known = self.known(&mut st);
        known.retain(|k| {
            let id = k.id.to_lowercase();
            live_ids.contains(&id) || !(forgotten.contains(&id) || now - k.last_seen >= keep_ms)
        });

        let mut parts: Vec<String> = known
            .iter()
            .map(|s| {
                format!(
                    "{}|{}|{}|{}|{}|{}|{}|{}|{}",
                    s.id,
                    s.name,
                    s.cwd,
                    s.model,
                    provider_number(s.provider),
                    s.last_changed,
                    s.profile,
                    s.kind,
                    if live_ids.contains(&s.id.to_lowercase()) { "True" } else { "False" }
                )
            })
            .collect();
        st.forgotten = forgotten;
        parts.sort();
        let sig = parts.join("\n");

        let checkpoint = !live.is_empty() && st.last_write.is_none_or(|last| now_utc - last >= LAST_SEEN_CHECKPOINT);
        if sig == st.last_sig && !checkpoint {
            return;
        }
        st.last_sig = sig;
        st.last_write = Some(now_utc);
        self.write(&mut st);
    }

    fn write(&self, st: &mut State) {
        let mut saved = self.known(st).clone();
        saved.sort_by_key(|s| std::cmp::Reverse(s.last_seen));
        match serde_json::to_string_pretty(&saved) {
            Ok(text) => {
                if !atomic_file::write(&self.path, &text) {
                    crate::paths::log_error(&format!("session registry: could not write {}", self.path.display()));
                }
            }
            Err(e) => crate::paths::log_error(&format!("session registry: {e}")),
        }
    }
}

/// The enum's number in `SessionInfo.cs`, which the change signature was built from.
fn provider_number(p: SessionProvider) -> i32 {
    match p {
        SessionProvider::Claude => 0,
        SessionProvider::Codex => 1,
        SessionProvider::Agy => 2,
        SessionProvider::OpenCode => 3,
        SessionProvider::Aeh => 4,
    }
}

pub fn load(path: &Path) -> Vec<SavedSession> {
    atomic_file::read(path, |text| serde_json::from_str::<Vec<SavedSession>>(text).ok()).unwrap_or_default()
}

/// Session id (lower-cased) to unix ms of its last settled status change, as `path` records them.
pub fn read_settled(path: &Path) -> HashMap<String, i64> {
    let mut map = HashMap::new();
    for s in load(path) {
        if s.last_changed > 0 && !s.id.is_empty() {
            map.insert(s.id.to_lowercase(), s.last_changed);
        }
    }
    map
}

/// Conversations a host has moved away from between two looks (host id to session id): the host is
/// in both, names another conversation now, and no host names the old one any more. A host that
/// only just learned its id, or went away, left nothing behind.
pub fn left_behind(before: &[(String, String)], now: &[(String, String)]) -> Vec<String> {
    let held: HashSet<String> = now.iter().map(|(_, s)| s.to_lowercase()).collect();
    let mut left: Vec<String> = Vec::new();
    for (host, was) in before {
        if was.is_empty() {
            continue;
        }
        let Some((_, is_now)) = now.iter().find(|(h, _)| h == host) else {
            continue;
        };
        if !is_now.is_empty()
            && !was.eq_ignore_ascii_case(is_now)
            && !held.contains(&was.to_lowercase())
            && !left.iter().any(|l| l.eq_ignore_ascii_case(was))
        {
            left.push(was.clone());
        }
    }
    left
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;

    use super::*;
    use crate::session_row::SessionRow;
    use sd_host::HostRecord;

    fn registry() -> (tempfile::TempDir, SessionRegistry) {
        let dir = tempfile::tempdir().unwrap();
        let reg = SessionRegistry::new(dir.path().join(FILE_NAME));
        (dir, reg)
    }

    fn session(id: &str) -> SessionInfo {
        SessionInfo { session_id: id.into(), cwd: r"C:\x".into(), name: id.into(), ..Default::default() }
    }

    fn text(reg: &SessionRegistry) -> String {
        std::fs::read_to_string(reg.path()).unwrap()
    }

    fn at(h: u32, m: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 9, 25, h, m, 0).unwrap()
    }

    #[test]
    fn frozen_snapshot_preserves_the_last_live_set() {
        let (_d, reg) = registry();
        reg.record(&[session("aaa"), session("bbb")], None, None, None);
        assert!(reg.path().exists());
        let seeded = text(&reg);
        assert!(seeded.contains("aaa") && seeded.contains("bbb"));

        reg.freeze();
        assert!(reg.is_frozen());
        reg.record(&[], None, None, None);
        assert_eq!(text(&reg), seeded);
        reg.record(&[session("ccc")], None, None, None);
        assert_eq!(text(&reg), seeded);
        reg.set_frozen(false);

        reg.record(&[], None, None, None);
        let after = text(&reg);
        assert!(after.contains("aaa"));
        assert!(!after.contains("ccc"));
        reg.snapshot(&[], Utc::now() + KEEP_AFTER_LOSS + Duration::seconds(1), None, None, None);
        assert!(!text(&reg).contains("aaa"));
    }

    #[test]
    fn a_session_killed_just_before_a_reboot_is_still_offered_for_restore_unless_the_user_ended_it() {
        let (_d, reg) = registry();
        let t0 = Utc::now();
        reg.snapshot(&[session("kept"), session("ended"), session("stays")], t0, None, None, None);

        reg.forget("ended");
        reg.snapshot(&[session("stays")], t0 + Duration::minutes(1), None, None, None);
        let t = text(&reg);
        assert!(t.contains("kept"));
        assert!(t.contains("stays"));
        assert!(!t.contains("ended"));

        reg.snapshot(&[session("stays")], t0 + Duration::minutes(12), None, None, None);
        let t = text(&reg);
        assert!(!t.contains("kept"));
        assert!(t.contains("stays"));

        reg.snapshot(&[session("stays"), session("ended")], t0 + Duration::minutes(13), None, None, None);
        assert!(text(&reg).contains("ended"));
    }

    #[test]
    fn the_kept_entries_are_read_from_the_file_the_previous_run_left() {
        let (_d, reg) = registry();
        let t0 = Utc::now();
        reg.snapshot(&[session("old-run")], t0, None, None, None);
        reg.reset();
        reg.snapshot(&[session("new-run")], t0 + Duration::seconds(30), None, None, None);
        let t = text(&reg);
        assert!(t.contains("old-run") && t.contains("new-run"));
    }

    #[test]
    fn a_rename_with_an_unchanged_id_set_is_persisted() {
        let (_d, reg) = registry();
        reg.record(&[session("rename-me")], None, None, None);
        let renamed = SessionInfo { name: "better name".into(), ..session("rename-me") };
        reg.record(&[renamed], None, None, None);
        assert!(text(&reg).contains("better name"));
    }

    #[test]
    fn settled_times_are_saved_and_read_back_by_the_next_launch() {
        let (_d, reg) = registry();
        let settled = |s: &SessionInfo| Some(if s.session_id == "settled-a" { at(16, 40) } else { at(16, 30) });
        reg.record(&[session("settled-a"), session("settled-b")], Some(&settled), None, None);
        reg.reset();
        assert_eq!(reg.settled_at("settled-a"), Some(at(16, 40)));
        assert_eq!(reg.settled_at("SETTLED-B"), Some(at(16, 30)));
        assert_eq!(reg.settled_at(""), None);
        assert_eq!(reg.settled_at("nobody"), None);
    }

    #[test]
    fn reload_reads_what_another_writer_saved_and_the_next_snapshot_keeps_it() {
        let (_d, reg) = registry();
        let a = session("reload-a");
        reg.record(std::slice::from_ref(&a), Some(&|_| Some(at(16, 40))), None, None);
        let now = ms(Utc::now());
        let settled = ms(at(17, 10));
        let other = vec![
            SavedSession { id: "reload-a".into(), cwd: r"C:\x".into(), name: "reload-a".into(), last_seen: now, last_changed: settled, ..Default::default() },
            SavedSession { id: "reload-window".into(), cwd: r"C:\x".into(), name: "reload-window".into(), last_seen: now, last_changed: settled, ..Default::default() },
        ];
        std::fs::write(reg.path(), serde_json::to_string(&other).unwrap()).unwrap();
        assert_eq!(reg.settled_at("reload-a"), Some(at(16, 40)));

        reg.reload();
        assert_eq!(reg.settled_at("reload-a"), Some(at(17, 10)));
        reg.record(&[a], Some(&|_| None), None, None);
        assert!(reg.load_all().iter().any(|s| s.id == "reload-window"));
    }

    #[test]
    fn a_working_session_keeps_the_time_it_last_settled() {
        let (_d, reg) = registry();
        let a = session("busy-a");
        reg.record(std::slice::from_ref(&a), Some(&|_| Some(at(16, 40))), None, None);
        reg.record(&[a], Some(&|_| None), None, None);
        assert_eq!(reg.settled_at("busy-a"), Some(at(16, 40)));
    }

    #[test]
    fn a_session_restarting_out_of_the_live_set_keeps_its_settled_time() {
        let (_d, reg) = registry();
        reg.record(&[session("restarting-a"), session("restarting-b")], Some(&|_| Some(at(16, 40))), None, None);
        reg.record(&[session("restarting-b")], Some(&|_| Some(at(16, 40))), None, None);
        assert_eq!(reg.settled_at("restarting-a"), Some(at(16, 40)));
    }

    #[test]
    fn after_a_reboot_resumed_rows_keep_their_order_within_their_group() {
        let (_d, reg) = registry();
        let ids = ["reboot-1", "reboot-2", "reboot-3"];
        let settled = [at(16, 40), at(16, 30), at(16, 20)];
        let infos: Vec<SessionInfo> = ids.iter().map(|id| session(id)).collect();
        let settled_of = |s: &SessionInfo| ids.iter().position(|id| *id == s.session_id).map(|i| settled[i]);
        reg.record(&infos, Some(&settled_of), None, None);
        reg.reset();

        let boot = at(18, 0);
        let rows: Vec<SessionRow> = ids
            .iter()
            .enumerate()
            .map(|(i, id)| {
                let host = HostRecord { id: format!("h-{id}"), session_id: (*id).into(), started_at: boot, last_event: "SessionStart".into(), ..Default::default() };
                let info = SessionInfo {
                    session_id: (*id).into(),
                    status: "idle".into(),
                    status_updated_at: Some(boot + Duration::seconds(5 + i as i64)),
                    name: (*id).into(),
                    ..Default::default()
                };
                let mut row = SessionRow::new(host, info);
                row.hold(reg.settled_at(row.live_session_id()));
                row
            })
            .collect();
        let mut by_status: Vec<&SessionRow> = rows.iter().collect();
        by_status.sort_by_key(|r| std::cmp::Reverse(r.info().status_updated_at));
        assert_eq!(by_status.iter().map(|r| r.live_session_id()).collect::<Vec<_>>(), vec!["reboot-3", "reboot-2", "reboot-1"]);
        let mut by_changed: Vec<&SessionRow> = rows.iter().collect();
        by_changed.sort_by_key(|r| std::cmp::Reverse(r.last_changed()));
        assert_eq!(by_changed.iter().map(|r| r.live_session_id()).collect::<Vec<_>>(), ids.to_vec());
    }

    #[test]
    fn a_damaged_registry_falls_back_to_its_last_good_copy_and_is_kept_aside() {
        let (dir, reg) = registry();
        reg.record(&[session("good-1"), session("good-2")], None, None, None);
        reg.record(&[session("good-1"), session("good-2"), session("good-3")], None, None, None);
        let damaged = "[{\"Id\":\"good-1\",\"Cw";
        std::fs::write(reg.path(), damaged).unwrap();

        let ids = |v: Vec<SavedSession>| v.into_iter().map(|s| s.id).collect::<Vec<_>>();
        assert_eq!(ids(reg.load_all()), vec!["good-1", "good-2"]);
        let aside = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().starts_with("active-sessions.json.corrupt-"))
            .any(|e| std::fs::read_to_string(e.path()).unwrap() == damaged);
        assert!(aside);
        assert_eq!(ids(reg.load_all()), vec!["good-1", "good-2"]);
    }

    #[test]
    fn saved_sessions_keep_keys_this_build_does_not_know() {
        let json = "[{\"Id\":\"x\",\"LastChanged\":5,\"FutureField\":{\"k\":1}}]";
        let list: Vec<SavedSession> = serde_json::from_str(json).unwrap();
        assert_eq!(list[0].last_changed, 5);
        assert_eq!(list[0].kind, "");
        assert!(serde_json::to_string(&list).unwrap().contains("\"FutureField\":{\"k\":1}"));
    }

    #[test]
    fn a_chat_session_is_saved_as_one_so_it_comes_back_as_one() {
        let (_d, reg) = registry();
        let kind_of = |s: &SessionInfo| if s.session_id == "chat-1" { "chat".to_string() } else { String::new() };
        reg.record(&[session("term-1"), session("chat-1")], None, None, Some(&kind_of));
        let saved: HashMap<String, String> = reg.load_all().into_iter().map(|s| (s.id, s.kind)).collect();
        assert_eq!(saved["chat-1"], "chat");
        assert_eq!(saved["term-1"], "");

        reg.record(&[session("term-1"), session("chat-1")], None, None, Some(&|_| String::new()));
        assert_eq!(reg.load_all().into_iter().find(|s| s.id == "chat-1").unwrap().kind, "");
    }

    #[test]
    fn profiles_and_providers_are_written_by_name() {
        let (_d, reg) = registry();
        let codex = SessionInfo { provider: SessionProvider::Codex, ..session("c1") };
        reg.record(&[codex], None, Some(&|_| "work".to_string()), None);
        let t = text(&reg);
        assert!(t.contains("\"Provider\": \"Codex\""), "{t}");
        assert!(t.contains("\"Profile\": \"work\""), "{t}");
    }

    #[test]
    fn an_identical_set_within_the_checkpoint_window_is_not_rewritten() {
        let (_d, reg) = registry();
        let t0 = Utc::now();
        reg.snapshot(&[session("same")], t0, None, None, None);
        let marker = text(&reg) + " ";
        std::fs::write(reg.path(), &marker).unwrap();
        reg.snapshot(&[session("same")], t0 + Duration::seconds(5), None, None, None);
        assert_eq!(text(&reg), marker);

        reg.snapshot(&[session("same")], t0 + LAST_SEEN_CHECKPOINT, None, None, None);
        assert_ne!(text(&reg), marker);
    }

    #[test]
    fn a_conversation_is_left_behind_when_its_host_names_another_and_no_host_names_it() {
        let pairs = |v: &[(&str, &str)]| v.iter().map(|(h, s)| ((*h).to_string(), (*s).to_string())).collect::<Vec<_>>();
        let before = pairs(&[("h1", "A"), ("h2", "B"), ("h3", ""), ("h4", "D"), ("h5", "E")]);
        let now = pairs(&[("h1", "X"), ("h2", "B"), ("h3", "C"), ("h4", ""), ("h6", "F")]);
        assert_eq!(left_behind(&before, &now), vec!["A"]);
        assert!(left_behind(&pairs(&[("h1", "A"), ("h2", "B")]), &pairs(&[("h1", "B"), ("h2", "A")])).is_empty());
        assert!(left_behind(&pairs(&[("h1", "A")]), &pairs(&[("h1", "a")])).is_empty());
        assert!(left_behind(&[], &now).is_empty());
    }
}
