//! The session list in the order the deck shows it, built from the pipeline's pairs
//! (`SessionCatalog.cs`). Rows are kept across builds and updated in place: `state_since` is the
//! time a state began, and a fresh row would restart it on every build, turning Claude's idle
//! notification a minute after a turn into a new "unread".

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use chrono::{DateTime, Utc};
use sd_host::HostRecord;
use sd_protocol::{ROW_ORDER_NAME, SessionGroup, Settings};

use crate::read_ledger::{from_ms, get_ci, ms};
use crate::session_group;
use crate::session_row::{RowEnv, SessionRow, compare_rows};
use crate::types::{CatalogEntry, SessionInfo};

#[derive(Default)]
pub struct SessionCatalog {
    /// Keyed by the host id, lower-cased: host ids match without regard to case.
    rows: HashMap<String, SessionRow>,
    env: Option<Arc<RowEnv>>,
}

impl SessionCatalog {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_env(env: Arc<RowEnv>) -> Self {
        Self { rows: HashMap::new(), env: Some(env) }
    }

    /// `phone_read`: when a phone last looked at each session; the deck's own ledger comes from
    /// `settings`. `settled_at_ms`: pre-restart settled times by session id (from
    /// `active-sessions.json`) so restarted hosts do not appear newly unread before taking a turn.
    pub fn build(
        &mut self,
        pairs: &[(HostRecord, SessionInfo)],
        settings: &Settings,
        _now_utc: DateTime<Utc>,
        phone_read: Option<&BTreeMap<String, i64>>,
        settled_at_ms: Option<&HashMap<String, i64>>,
    ) -> Vec<CatalogEntry> {
        let mut order: Vec<String> = Vec::with_capacity(pairs.len());
        for (host, info) in pairs {
            let key = host.id.to_lowercase();
            if let Some(row) = self.rows.get_mut(&key) {
                row.update(info.clone(), Some(host));
            } else {
                let env = self.env.clone().unwrap_or_else(RowEnv::shared_default);
                let mut row = SessionRow::with_env(host.clone(), info.clone(), env);
                if let Some(settled) = settled_at_ms
                    && !row.live_session_id().is_empty()
                    && let Some(&at) = settled.get(&row.live_session_id().to_lowercase())
                    && at > 0
                {
                    row.hold(from_ms(at));
                }
                self.rows.insert(key.clone(), row);
            }
            if !order.contains(&key) {
                order.push(key);
            }
        }
        self.rows.retain(|k, _| order.contains(k));

        // The deck owns its groups file; grouping here works on a copy so a stale member id is never
        // rewritten from this side.
        let mut groups: Vec<SessionGroup> = settings
            .session_groups
            .iter()
            .map(|g| SessionGroup { name: g.name.clone(), collapsed: g.collapsed, members: g.members.clone(), ..Default::default() })
            .collect();
        let mut rows: Vec<SessionRow> = order.iter().filter_map(|k| self.rows.remove(k)).collect();
        session_group::apply(&mut groups, rows.iter_mut());

        let by_name = settings.row_order == ROW_ORDER_NAME;
        let mut sorted: Vec<&SessionRow> = rows.iter().collect();
        sorted.sort_by(|a, b| compare_rows(a, b, by_name));
        let entries = sorted
            .iter()
            .map(|r| entry(r, read_at_ms(r.live_session_id(), settings, phone_read)))
            .collect();
        for (k, row) in order.into_iter().zip(rows) {
            self.rows.insert(k, row);
        }
        entries
    }

    /// The rows as last built, by host id.
    pub fn row(&self, host_id: &str) -> Option<&SessionRow> {
        self.rows.get(&host_id.to_lowercase())
    }
}

/// The latest moment anyone looked at the session, on the desktop or on a phone; 0 when nobody has.
pub fn read_at_ms(session_id: &str, settings: &Settings, phone_read: Option<&BTreeMap<String, i64>>) -> i64 {
    if session_id.is_empty() {
        return 0;
    }
    let deck = settings.read_at.as_ref().and_then(|m| get_ci(m, session_id)).copied().unwrap_or(0);
    let phone = phone_read.and_then(|m| get_ci(m, session_id)).copied().unwrap_or(0);
    deck.max(phone)
}

/// One session as a device sees it: no port, no token, nothing a phone could use to reach a host directly.
pub fn entry(r: &SessionRow, read_at_ms: i64) -> CatalogEntry {
    let host = r.host();
    CatalogEntry {
        host_id: host.id.clone(),
        session_id: r.live_session_id().to_string(),
        provider: if host.provider.eq_ignore_ascii_case("Shell") { "Shell".into() } else { r.provider().to_string() },
        name: r.name(),
        model_chip: r.model_chip(),
        effort: r.effort().to_string(),
        state: r.state().to_string(),
        state_since_ms: r.state_since().map(ms).unwrap_or(0),
        subagents: r.subagents_active(),
        group: r.group_name().to_string(),
        group_order: r.group_order(),
        sort_priority: r.sort_priority(),
        cwd: r.cwd().to_string(),
        host_exited: r.host_exited(),
        mobile_ready: host.protocol >= 4 && !host.has_exited() && !host.hibernated && !host.is_chat(),
        read_at_ms,
        kind: host.kind.clone(),
        chat_ready: host.is_chat() && !host.has_exited(),
    }
}

pub fn to_json(entries: &[CatalogEntry]) -> String {
    serde_json::to_string(entries).unwrap_or_else(|_| "[]".into())
}

#[cfg(test)]
mod tests {
    use chrono::{Duration, TimeZone};
    use sd_host::chat_frames::CHAT_KIND;
    use sd_protocol::ROW_ORDER_STATE;

    use super::*;
    use crate::session_row::provider_of;

    fn at(minutes: i64) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 10, 29, 12, 0, 0).unwrap() + Duration::minutes(minutes)
    }

    #[allow(clippy::too_many_arguments)]
    fn pair_full(host_id: &str, session_id: &str, provider: &str, status: &str, title: &str, model: &str, kind: &str, protocol: i32, status_at: DateTime<Utc>) -> (HostRecord, SessionInfo) {
        let host = HostRecord {
            id: host_id.into(),
            session_id: session_id.into(),
            provider: provider.into(),
            port: 5555,
            token: "SECRETTOKEN".into(),
            agent_status: status.into(),
            last_event: "Stop".into(),
            status_at: Some(status_at),
            protocol,
            title: title.into(),
            started_at: at(-60),
            ..Default::default()
        };
        let info = SessionInfo {
            session_id: session_id.into(),
            status: status.into(),
            kind: kind.into(),
            model: model.into(),
            name: title.into(),
            provider: provider_of(provider),
            status_updated_at: Some(status_at),
            updated_at: Some(status_at),
            ..Default::default()
        };
        (host, info)
    }

    fn pair(host_id: &str, session_id: &str, provider: &str, status: &str, title: &str) -> (HostRecord, SessionInfo) {
        pair_full(host_id, session_id, provider, status, title, "", "interactive", 4, at(0))
    }

    #[test]
    fn entries_carry_state_group_and_order_and_never_a_port_or_token() {
        let settings = Settings {
            row_order: ROW_ORDER_STATE.into(),
            session_groups: vec![SessionGroup { name: "tr".into(), members: vec!["s2".into()], ..Default::default() }],
            ..Default::default()
        };
        let a = pair_full("h1", "s1", "Claude", "busy", "alpha", "claude-opus-5", "interactive", 4, at(0));
        let b = pair_full("h2", "s2", "Codex", "idle", "beta", "gpt-5.6-sol", "tui", 4, at(0));
        let entries = SessionCatalog::new().build(&[a, b], &settings, at(1), None, None);
        assert_eq!(entries.iter().map(|e| e.host_id.as_str()).collect::<Vec<_>>(), vec!["h1", "h2"]);
        assert_eq!(entries[0].state, "Working");
        assert_eq!(entries[0].model_chip, "Opus 5");
        assert_eq!(entries[0].group, "");
        assert_eq!(entries[1].group, "tr");
        assert_eq!(entries[1].group_order, 1);
        assert_eq!(entries[1].provider, "Codex");
        assert!(entries[0].mobile_ready);
        let json = to_json(&entries);
        assert!(!json.contains("SECRETTOKEN"));
        assert!(!json.contains("5555"));
        assert!(json.contains("\"hostId\":\"h1\""));
        assert!(json.contains("\"state\":\"Working\""));
        assert_eq!(settings.session_groups.len(), 1);
        assert_eq!(settings.session_groups[0].members, vec!["s2"]);
    }

    #[test]
    fn exited_hosts_and_shell_panes_are_entries_without_surprises() {
        let exited_host = HostRecord {
            id: "h3".into(),
            session_id: "s3".into(),
            provider: "Claude".into(),
            exit_code: Some(0),
            exited_at: Some(at(0)),
            protocol: 4,
            ..Default::default()
        };
        let shell_host = HostRecord { id: "h4".into(), provider: "Shell".into(), title: "Terminal".into(), protocol: 4, ..Default::default() };
        let pairs = [
            (exited_host, SessionInfo { session_id: "s3".into(), kind: "interactive".into(), ..Default::default() }),
            (shell_host.clone(), SessionRow::placeholder(&shell_host)),
        ];
        let entries = SessionCatalog::new().build(&pairs, &Settings::default(), at(1), None, None);
        let exited = entries.iter().find(|e| e.host_id == "h3").unwrap();
        assert_eq!(exited.state, "Idle");
        assert!(exited.host_exited);
        assert!(!exited.mobile_ready);
        let shell = entries.iter().find(|e| e.host_id == "h4").unwrap();
        assert_eq!(shell.name, "Terminal");
        assert_eq!(shell.provider, "Shell");
        assert!(shell.mobile_ready);
    }

    #[test]
    fn only_hosts_that_report_their_size_are_mobile_ready() {
        let old = pair_full("h5", "s5", "Claude", "idle", "old", "", "interactive", 3, at(0));
        let fresh = pair_full("h6", "s6", "Claude", "idle", "fresh", "", "interactive", 4, at(0));
        let entries = SessionCatalog::new().build(&[old, fresh], &Settings::default(), at(1), None, None);
        assert!(!entries.iter().find(|e| e.host_id == "h5").unwrap().mobile_ready);
        assert!(entries.iter().find(|e| e.host_id == "h6").unwrap().mobile_ready);
    }

    #[test]
    fn a_rebuilt_catalog_keeps_the_time_a_session_completed() {
        let mut catalog = SessionCatalog::new();
        let first = pair_full("h1", "s1", "Claude", "idle", "alpha", "", "interactive", 4, at(10));
        let since = catalog.build(&[first], &Settings::default(), at(10), None, None)[0].state_since_ms;
        assert_eq!(since, ms(at(10)));

        let mut later = pair_full("h1", "s1", "Claude", "idle", "alpha", "", "interactive", 4, at(10));
        later.1.status_updated_at = Some(at(11));
        later.1.updated_at = Some(at(11));
        let again = catalog.build(std::slice::from_ref(&later), &Settings::default(), at(11), None, None).remove(0);
        assert_eq!(again.state, "Completed");
        assert_eq!(again.state_since_ms, since);

        assert!(catalog.build(&[], &Settings::default(), at(12), None, None).is_empty());
        let back = catalog.build(&[later], &Settings::default(), at(13), None, None).remove(0);
        assert_eq!(back.state_since_ms, ms(at(11)));
    }

    #[test]
    fn name_order_sorts_alphabetically_within_groups_with_exited_hosts_last() {
        let settings = Settings { row_order: ROW_ORDER_NAME.into(), ..Default::default() };
        let z = pair("h1", "s1", "Claude", "busy", "zeta");
        let a = pair("h2", "s2", "Claude", "idle", "alpha");
        let mut gone = pair("h3", "s3", "Claude", "idle", "aardvark");
        gone.0.exit_code = Some(0);
        gone.0.exited_at = Some(at(0));
        let entries = SessionCatalog::new().build(&[z, a, gone], &settings, at(1), None, None);
        assert_eq!(entries.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(), vec!["alpha", "zeta", "aardvark"]);
    }

    #[test]
    fn an_agy_chat_turn_that_finishes_between_catalog_polls_advances_state_since_ms() {
        let mut catalog = SessionCatalog::new();
        let settings = Settings { read_at: Some(BTreeMap::from([("s-agy".to_string(), ms(at(11)))])), ..Default::default() };

        let mut turn1 = pair_full("h-agy", "s-agy", "Agy", "idle", "agy chat", "", "interactive", 4, at(10));
        turn1.0.kind = CHAT_KIND.into();
        let first = catalog.build(&[turn1], &settings, at(10), None, None).remove(0);
        assert_eq!(first.state, "Completed");
        assert_eq!(first.state_since_ms, ms(at(10)));
        assert!(first.state_since_ms <= first.read_at_ms);

        let mut turn2 = pair_full("h-agy", "s-agy", "Agy", "idle", "agy chat", "", "interactive", 4, at(12));
        turn2.0.kind = CHAT_KIND.into();
        let second = catalog.build(&[turn2], &settings, at(12), None, None).remove(0);
        assert_eq!(second.state, "Completed");
        assert_eq!(second.state_since_ms, ms(at(12)));
        assert!(second.state_since_ms > second.read_at_ms);
    }

    #[test]
    fn a_restarted_host_holds_its_pre_restart_settled_time_until_it_takes_a_turn() {
        let mut catalog = SessionCatalog::new();
        let settings = Settings { read_at: Some(BTreeMap::from([("s-agy".to_string(), ms(at(15)))])), ..Default::default() };
        let settled = HashMap::from([("s-agy".to_string(), ms(at(10)))]);

        let mut restarted = pair_full("h-new", "s-agy", "Agy", "idle", "restarted agy", "", "interactive", 4, at(20));
        restarted.0.kind = CHAT_KIND.into();
        restarted.0.started_at = at(20);
        restarted.0.last_event = String::new();
        let held = catalog.build(&[restarted], &settings, at(20), None, Some(&settled)).remove(0);
        assert_eq!(held.state, "Completed");
        assert_eq!(held.state_since_ms, ms(at(10)));
        assert!(held.state_since_ms <= held.read_at_ms);

        let mut after_turn = pair_full("h-new", "s-agy", "Agy", "idle", "restarted agy", "", "interactive", 4, at(25));
        after_turn.0.kind = CHAT_KIND.into();
        after_turn.0.started_at = at(20);
        after_turn.0.last_event = "Stop".into();
        let unread = catalog.build(&[after_turn], &settings, at(25), None, Some(&settled)).remove(0);
        assert_eq!(unread.state_since_ms, ms(at(25)));
        assert!(unread.state_since_ms > unread.read_at_ms);
    }

    #[test]
    fn the_latest_look_wins_from_the_deck_or_a_phone() {
        let settings = Settings { read_at: Some(BTreeMap::from([("S1".to_string(), 10)])), ..Default::default() };
        let phone = BTreeMap::from([("s1".to_string(), 20), ("s2".to_string(), 5)]);
        assert_eq!(read_at_ms("s1", &settings, Some(&phone)), 20);
        assert_eq!(read_at_ms("s1", &settings, None), 10);
        assert_eq!(read_at_ms("s2", &settings, Some(&phone)), 5);
        assert_eq!(read_at_ms("", &settings, Some(&phone)), 0);
    }
}
