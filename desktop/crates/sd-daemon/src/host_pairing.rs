//! Which scanned session each deck host is running (`HostPairing.cs`). A session belongs to one
//! host: by id for Claude, whose id the deck chose, else by process descent for Codex, which names
//! its own thread. Running hosts claim before exited ones, so a record left by a restart or a
//! reboot cannot take the session from the host that runs it now.
//!
//! Two processes can have one conversation open at once (a chat moved to a conversation a terminal
//! still has): then each host's session is the one running under it.

use std::collections::{HashMap, HashSet};

use sd_host::spec::HostRecord;

use crate::types::{SessionInfo, SessionProvider};

/// Pairs every host with a session, or with a placeholder built from its record. `claimed` holds
/// indices into `live`; sessions already in it are never paired.
pub fn pair(
    hosts: &[HostRecord],
    live: &[SessionInfo],
    descends: &dyn Fn(&SessionInfo, &HostRecord) -> bool,
    claimed: &mut HashSet<usize>,
) -> Vec<(HostRecord, SessionInfo)> {
    let mut ordered: Vec<&HostRecord> = hosts.iter().collect();
    ordered.sort_by(|a, b| (a.has_exited(), a.hibernated).cmp(&(b.has_exited(), b.hibernated)).then(b.started_at.cmp(&a.started_at)));

    // First what is certain: the session with the host's id that runs under the host.
    let mut own: HashMap<usize, usize> = HashMap::new();
    for (hi, h) in ordered.iter().enumerate() {
        if h.hibernated || h.session_id.is_empty() {
            continue;
        }
        let mine = live.iter().enumerate().position(|(i, s)| {
            !claimed.contains(&i) && s.pid > 0 && s.session_id.eq_ignore_ascii_case(&h.session_id) && can_descend(s, h) && descends(s, h)
        });
        if let Some(i) = mine {
            claimed.insert(i);
            own.insert(hi, i);
        }
    }

    let mut pairs = Vec::with_capacity(ordered.len());
    for (hi, h) in ordered.iter().enumerate() {
        if h.hibernated {
            pairs.push(((*h).clone(), placeholder(h)));
            continue;
        }
        if let Some(&i) = own.get(&hi) {
            pairs.push(((*h).clone(), live[i].clone()));
            continue;
        }
        let mut found = None;
        if !h.session_id.is_empty() {
            found = (0..live.len()).find(|&i| !claimed.contains(&i) && live[i].session_id.eq_ignore_ascii_case(&h.session_id));
        }
        if found.is_none() {
            found = (0..live.len()).find(|&i| {
                let s = &live[i];
                !claimed.contains(&i) && s.pid > 0 && can_descend(s, h) && descends(s, h)
            });
        }
        let info = match found {
            Some(i) => {
                claimed.insert(i);
                live[i].clone()
            }
            None => placeholder(h),
        };
        pairs.push(((*h).clone(), info));
    }
    pairs
}

/// Descent says "runs inside this pane", which is the pane's own session only for a CLI the
/// scanners see. Anything under an agy or OpenCode pane is a tool it ran, and a headless Codex
/// thread is a tool of whatever ran it. Seen live: an agy pane's `codex exec` took over its row.
pub fn can_descend(s: &SessionInfo, h: &HostRecord) -> bool {
    !h.provider.eq_ignore_ascii_case("Agy")
        && !h.provider.eq_ignore_ascii_case("OpenCode")
        && !h.provider.eq_ignore_ascii_case("Aeh")
        && !(s.provider == SessionProvider::Codex && !matches!(s.kind.as_str(), "tui" | "chat"))
}

/// The row a host shows before (or without) a scanned session of its own.
pub(crate) fn placeholder(h: &HostRecord) -> SessionInfo {
    SessionInfo {
        provider: provider_of(&h.provider),
        pid: if h.hibernated { 0 } else { h.child_pid },
        session_id: h.session_id.clone(),
        cwd: h.cwd.clone(),
        title: if h.hibernated { h.title.clone() } else { String::new() },
        model: if h.hibernated { h.model.clone() } else { String::new() },
        effort: if h.hibernated { h.effort.clone() } else { String::new() },
        transcript_path: if h.hibernated { h.transcript_path.clone() } else { String::new() },
        context_tokens: if h.hibernated { h.context_tokens } else { 0 },
        context_window: if h.hibernated { h.context_window } else { 0 },
        status: if h.hibernated {
            "hibernated".into()
        } else if h.has_exited() {
            "exited".into()
        } else {
            String::new()
        },
        kind: "interactive".into(),
        started_at: Some(h.started_at),
        updated_at: h.status_at.or(Some(h.started_at)),
        status_updated_at: if h.hibernated { h.status_at.or(Some(h.started_at)) } else { None },
        ..Default::default()
    }
}

pub(crate) fn provider_of(host_provider: &str) -> SessionProvider {
    if host_provider.eq_ignore_ascii_case("Codex") {
        SessionProvider::Codex
    } else if host_provider.eq_ignore_ascii_case("Agy") {
        SessionProvider::Agy
    } else if host_provider.eq_ignore_ascii_case("OpenCode") {
        SessionProvider::OpenCode
    } else if host_provider.eq_ignore_ascii_case("Aeh") {
        SessionProvider::Aeh
    } else {
        SessionProvider::Claude
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{TimeZone, Utc};

    fn host(id: &str, session: &str, start_hour: u32, exited: bool) -> HostRecord {
        HostRecord {
            id: id.into(),
            session_id: session.into(),
            provider: "Claude".into(),
            host_pid: 1,
            child_pid: 1,
            started_at: Utc.with_ymd_and_hms(2026, 10, 15, start_hour, 0, 0).unwrap(),
            exit_code: exited.then_some(1),
            ..Default::default()
        }
    }

    fn info(session: &str, pid: u32, status: &str) -> SessionInfo {
        SessionInfo { session_id: session.into(), pid, status: status.into(), kind: "interactive".into(), ..Default::default() }
    }

    fn of<'a>(pairs: &'a [(HostRecord, SessionInfo)], id: &str) -> &'a SessionInfo {
        &pairs.iter().find(|(h, _)| h.id == id).unwrap().1
    }

    #[test]
    fn one_session_goes_to_one_host_and_the_running_host_wins_over_the_exited_one() {
        let s = info("s1", 7, "idle");
        let mut claimed = HashSet::new();
        let pairs = pair(&[host("old", "s1", 1, true), host("new", "s1", 9, false)], std::slice::from_ref(&s), &|_, _| false, &mut claimed);
        assert_eq!(pairs.len(), 2);
        assert_eq!(of(&pairs, "new"), &s);
        assert_ne!(of(&pairs, "old"), &s);
        assert_eq!(of(&pairs, "old").session_id, "s1");
        assert_eq!(of(&pairs, "old").status, "exited");
        assert_eq!(claimed, HashSet::from([0]));
    }

    #[test]
    fn between_two_running_hosts_the_newer_claims_and_descent_only_matches_unclaimed_sessions() {
        let s = info("s1", 7, "busy");
        let pairs = pair(&[host("a", "", 1, false), host("b", "s1", 9, false)], std::slice::from_ref(&s), &|_, _| true, &mut HashSet::new());
        assert_eq!(of(&pairs, "b"), &s);
        assert_ne!(of(&pairs, "a"), &s);
    }

    #[test]
    fn two_hosts_on_one_conversation_each_get_the_session_running_under_them() {
        let terminal = HostRecord { child_pid: 70, ..host("term", "s1", 9, false) };
        let chat = HostRecord { child_pid: 81, ..host("chat", "s1", 1, false) };
        let under_chat = info("s1", 81, "busy");
        let under_terminal = info("s1", 71, "idle");
        let descends = |s: &SessionInfo, h: &HostRecord| s.pid == h.child_pid || (s.pid == 71 && h.child_pid == 70);

        let hosts = [chat.clone(), terminal.clone()];
        let pairs = pair(&hosts, &[under_chat.clone(), under_terminal.clone()], &descends, &mut HashSet::new());
        assert_eq!(of(&pairs, "term"), &under_terminal);
        assert_eq!(of(&pairs, "chat"), &under_chat);
        assert_eq!(pairs.iter().map(|(h, _)| h.id.as_str()).collect::<Vec<_>>(), ["term", "chat"]);

        let one = pair(&hosts, std::slice::from_ref(&under_chat), &descends, &mut HashSet::new());
        assert_eq!(of(&one, "chat"), &under_chat);
        assert_ne!(of(&one, "term"), &under_chat);
    }

    #[test]
    fn nothing_under_an_agy_pane_and_no_headless_codex_thread_is_its_session() {
        let agy = HostRecord { provider: "Agy".into(), ..host("agy", "", 9, false) };
        let claude = host("claude", "", 9, false);
        let codex = HostRecord { provider: "Codex".into(), ..host("codex", "", 9, false) };
        let exec = SessionInfo { provider: SessionProvider::Codex, kind: "exec".into(), ..info("x", 5, "busy") };
        let companion = SessionInfo { provider: SessionProvider::Codex, kind: "companion".into(), ..info("c", 5, "busy") };
        let tui = SessionInfo { provider: SessionProvider::Codex, kind: "tui".into(), ..info("y", 6, "busy") };
        let chat = SessionInfo { provider: SessionProvider::Codex, kind: "chat".into(), ..info("z", 7, "idle") };
        assert!(!can_descend(&tui, &agy));
        assert!(!can_descend(&chat, &agy));
        assert!(!can_descend(&exec, &claude));
        assert!(!can_descend(&companion, &codex));
        assert!(can_descend(&tui, &claude));
        assert!(can_descend(&chat, &codex));
        let pairs = pair(&[agy], &[tui], &|_, _| true, &mut HashSet::new());
        assert_eq!(pairs[0].1.provider, SessionProvider::Agy);
        assert_eq!(pairs[0].1.session_id, "");
    }
}
