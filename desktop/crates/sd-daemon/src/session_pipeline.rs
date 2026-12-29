//! The one way the session list is built (`SessionPipeline.cs`): scan every CLI's own records, fold
//! headless threads onto their owners, discover the deck's hosts, pair each host with the session it
//! runs, and let the host's hooks and agy's log fill in what the scanners cannot see.

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use regex::Regex;
use sd_host::spec::HostRecord;

use crate::native::{self, ProcessTable};
use crate::types::{ScanResult, SessionInfo};
use crate::{agy_scanner, codex_attribution, codex_scanner, host_manager, host_pairing, session_scanner};

/// Codex publishes no live registry: [`codex_scanner::scan`] returns nothing until a probe has
/// mapped which process holds each rollout. A headless caller runs this once before its first scan
/// (writes are bursty, hence four probes) and a probe once per cycle after.
pub fn warm_up() {
    for i in 0..4 {
        codex_scanner::probe();
        if i < 3 {
            std::thread::sleep(Duration::from_secs(3));
        }
    }
}

pub fn scan(prune: bool) -> ScanResult {
    let total = Instant::now();
    let mut phase = Instant::now();
    let mut lap = || {
        let ms = phase.elapsed().as_millis();
        phase = Instant::now();
        ms
    };
    let claude = session_scanner::scan();
    let claude_ms = lap();
    let mut codex = codex_scanner::scan();
    let codex_ms = lap();
    let parents = native::build_parent_map();
    let processes_ms = lap();
    let hosts = host_manager::discover(prune);
    let registry_ms = lap();
    promote_hosted_codex_chats(&mut codex, &hosts);
    let other_host_pids = non_claude_host_pids(&hosts);
    let (claude_discovered, codex_discovered) = (claude.len(), codex.len());
    let mut unowned = Vec::new();
    let found = codex_attribution::fold_with_other_hosts(claude, codex, Some(&parents), Some(&other_host_pids), Some(&mut unowned));
    let attribution_ms = lap();
    let elapsed_ms = total.elapsed().as_millis() as u64;
    if elapsed_ms >= 1000 {
        crate::paths::log_perf(&format!(
            "session-scan {elapsed_ms}ms claude={claude_ms} codex={codex_ms} processes={processes_ms} attribution={attribution_ms} hosts={registry_ms} sessions={}",
            found.len()
        ));
    }
    ScanResult { sessions: found, hosts, parents, unowned, claude_discovered, codex_discovered, elapsed_ms }
}

/// A Codex chat host may resume a thread whose rollout header still carries another app's originator
/// (for example VS Code or Claude Code). When the live `codex app-server` holding that rollout is
/// literally one of our Codex chat hosts, treat it as `chat`, not a headless companion task.
pub fn promote_hosted_codex_chats(codex: &mut [SessionInfo], hosts: &[HostRecord]) {
    let chat_pids: HashSet<u32> = hosts
        .iter()
        .filter(|h| !h.has_exited() && h.is_chat() && h.provider.eq_ignore_ascii_case("Codex") && h.child_pid != 0)
        .map(|h| h.child_pid)
        .collect();
    if chat_pids.is_empty() {
        return;
    }
    for s in codex.iter_mut() {
        if s.kind == "companion" && chat_pids.contains(&s.pid) {
            s.kind = "chat".into();
        }
    }
}

fn non_claude_host_pids(hosts: &[HostRecord]) -> HashSet<u32> {
    let mut pids = HashSet::new();
    for h in hosts.iter().filter(|h| !h.has_exited() && !h.hibernated && !h.provider.eq_ignore_ascii_case("Claude")) {
        if h.host_pid != 0 {
            pids.insert(h.host_pid);
        }
        if h.child_pid != 0 {
            pids.insert(h.child_pid);
        }
    }
    pids
}

/// One row per host, whether or not a tab is open. A scanned session belongs to a host when its id
/// matches (Claude) or its process descends from the host's child (Codex). `claimed` collects the
/// indices into `scan.sessions` that were paired; the rest never become rows.
pub fn pair(scan: &ScanResult, claimed: &mut HashSet<usize>) -> Vec<(HostRecord, SessionInfo)> {
    let descends = |s: &SessionInfo, h: &HostRecord| descends_from(s.pid, h.child_pid, &scan.parents);
    let mut by_host = host_pairing::pair(&scan.hosts, &scan.sessions, &descends, claimed);
    for (h, info) in &mut by_host {
        apply_hook_state(h, info);
    }
    apply_agy_names(&mut by_host, &session_scanner::process_table(), None);
    by_host
}

pub fn apply_hook_state(h: &HostRecord, info: &mut SessionInfo) {
    if h.hibernated {
        info.status = "hibernated".into();
        if let Some(at) = h.status_at {
            info.status_updated_at = Some(at);
            info.updated_at = Some(at);
        }
        if info.session_id.is_empty() && !h.session_id.is_empty() {
            info.session_id = h.session_id.clone();
        }
        if info.transcript_path.is_empty() && !h.transcript_path.is_empty() {
            info.transcript_path = h.transcript_path.clone();
        }
        if info.model.is_empty() && !h.model.is_empty() {
            info.model = h.model.clone();
        }
        if info.effort.is_empty() {
            info.effort = if !h.effort.is_empty() { h.effort.clone() } else { effort_of_model(&info.model) };
        }
        if info.context_tokens == 0 && h.context_tokens > 0 {
            info.context_tokens = h.context_tokens;
            if h.context_window > 0 {
                info.context_window = h.context_window;
            }
        }
        return;
    }
    let Some(at) = h.status_at else { return };
    if h.agent_status == "ended" || h.has_exited() {
        return;
    }
    let newer = info.status_updated_at.is_none_or(|u| at > u);
    // Hosts before protocol 2 called Claude's idle notification "waiting"; read it as idle.
    let mut agent_status =
        if h.protocol < 2 && h.agent_status == "waiting" && h.last_event == "Notification" { "idle" } else { h.agent_status.as_str() };
    // Hosts before protocol 3 pinned a turn that ran a background shell as "scheduled"; the app sees
    // live background work through its output files.
    if h.protocol < 3 && agent_status == "scheduled" {
        agent_status = "idle";
    }
    // A SessionStart mid-turn (Codex compaction) must not downgrade a turn the CLI says is open.
    if h.last_event == "SessionStart" && agent_status == "idle" && info.status == "busy" {
        return;
    }
    // The CLI's registry says "shell" while a background shell it started runs, long after the turn
    // ended; the hook's word on the turn wins and the shell shows as a badge.
    if !agent_status.is_empty() && (newer || info.status.is_empty() || info.status == "shell") {
        info.status = agent_status.to_string();
        info.status_updated_at = Some(at);
    }
    // The host stamps status_at only when the status changes, so mid-turn the two are equal: the
    // hook still owns the status then, and its tool name is the live one.
    let hook_owns = info.status_updated_at.is_none_or(|u| at >= u);
    if !h.last_tool.is_empty() && (hook_owns || info.last_tool.is_empty()) {
        info.last_tool = h.last_tool.clone();
    }
    if info.session_id.is_empty() && !h.session_id.is_empty() {
        info.session_id = h.session_id.clone();
    }
    if info.transcript_path.is_empty() && !h.transcript_path.is_empty() {
        info.transcript_path = h.transcript_path.clone();
    }
    if info.model.is_empty() && !h.model.is_empty() {
        info.model = h.model.clone();
    }
    if info.effort.is_empty() {
        info.effort = effort_of_model(&info.model);
    }
    // An agent with no transcript the app reads says its context use to its host; a figure read
    // from a transcript stands.
    if info.context_tokens == 0 && h.context_tokens > 0 {
        info.context_tokens = h.context_tokens;
        if h.context_window > 0 {
            info.context_window = h.context_window;
        }
    }
}

static GEMINI_EFFORT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^gemini-[\d.]+-[a-z]+-(low|medium|high|xhigh|max)$").expect("effort regex"));

/// The effort an Antigravity model id names in its suffix (`gemini-4-neon-high`), or empty.
fn effort_of_model(id: &str) -> String {
    GEMINI_EFFORT.captures(id).map(|m| m[1].to_lowercase()).unwrap_or_default()
}

/// An agy terminal pane is named by its conversation's own `/rename`. A chat is named by its host,
/// not by a `/rename` once typed into a terminal.
pub fn apply_agy_names(by_host: &mut [(HostRecord, SessionInfo)], table: &ProcessTable, name_of: Option<&dyn Fn(&str) -> String>) {
    if !by_host.iter().any(|(h, _)| h.provider == "Agy") {
        return;
    }
    for (h, info) in by_host.iter_mut() {
        if h.provider != "Agy" || h.has_exited() || h.is_chat() {
            continue;
        }
        let mut name = if h.session_id.is_empty() {
            String::new()
        } else {
            match name_of {
                Some(f) => f(&h.session_id),
                None => agy_scanner::name_for_conversation(&h.session_id),
            }
        };
        if h.session_id.is_empty() {
            let agy_pid = agy_scanner::agy_pid_under(h.child_pid, table);
            if agy_pid == 0 {
                continue;
            }
            // A pane started before hooks were wired still gets its conversation from agy's log, so
            // it can be restarted onto hooks and comes back after a reboot.
            if info.session_id.is_empty() {
                info.session_id = agy_scanner::conversation_for(agy_pid);
            }
            name = agy_scanner::name_for(agy_pid);
        }
        if !name.is_empty() {
            info.name = name;
        }
    }
}

pub fn descends_from(pid: u32, ancestor: u32, parents: &HashMap<u32, u32>) -> bool {
    let mut pid = pid;
    for _ in 0..12 {
        if pid == 0 {
            return false;
        }
        if pid == ancestor {
            return true;
        }
        match parents.get(&pid) {
            Some(&p) => pid = p,
            None => return false,
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::SessionProvider;
    use chrono::{TimeDelta, Utc};
    use sd_host::chat_frames::CHAT_KIND;

    fn scan_of(sessions: Vec<SessionInfo>, hosts: Vec<HostRecord>, parents: HashMap<u32, u32>) -> ScanResult {
        let n = sessions.len();
        ScanResult { sessions, hosts, parents, unowned: Vec::new(), claude_discovered: n, codex_discovered: 0, elapsed_ms: 0 }
    }

    #[test]
    fn a_hosts_count_of_its_agents_context_fills_a_row_that_has_none_and_never_replaces_one_read_from_a_transcript() {
        let running = |used: i64, size: i64| HostRecord {
            agent_status: "idle".into(),
            status_at: Some(Utc::now()),
            context_tokens: used,
            context_window: size,
            ..Default::default()
        };
        let host = running(9703, 1048576);
        let mut bare = SessionInfo::default();
        apply_hook_state(&host, &mut bare);
        assert_eq!((bare.context_tokens, bare.context_window), (9703, 1048576));

        let mut read = SessionInfo { context_tokens: 150_000, context_window: 200_000, ..Default::default() };
        apply_hook_state(&host, &mut read);
        assert_eq!((read.context_tokens, read.context_window), (150_000, 200_000));

        let mut sized = SessionInfo { context_window: 200_000, ..Default::default() };
        apply_hook_state(&running(700, 0), &mut sized);
        assert_eq!((sized.context_tokens, sized.context_window), (700, 200_000));

        let mut none = SessionInfo::default();
        apply_hook_state(&running(0, 0), &mut none);
        assert_eq!((none.context_tokens, none.context_window), (0, 0));
    }

    #[test]
    fn pairing_applies_the_hosts_hook_state_to_the_scanned_session() {
        let host = HostRecord {
            id: "h".into(),
            session_id: "s1".into(),
            provider: "Claude".into(),
            child_pid: 5,
            agent_status: "busy".into(),
            last_event: "PreToolUse".into(),
            last_tool: "Bash".into(),
            status_at: Some(Utc::now()),
            protocol: 4,
            ..Default::default()
        };
        let info = SessionInfo {
            session_id: "s1".into(),
            pid: 7,
            status: "idle".into(),
            kind: "interactive".into(),
            status_updated_at: Some(Utc::now() - TimeDelta::minutes(5)),
            ..Default::default()
        };
        let mut claimed = HashSet::new();
        let pairs = pair(&scan_of(vec![info], vec![host], HashMap::new()), &mut claimed);
        assert_eq!(pairs.len(), 1);
        assert_eq!(pairs[0].1.session_id, "s1");
        assert_eq!(pairs[0].1.pid, 7);
        assert_eq!(pairs[0].1.status, "busy");
        assert_eq!(pairs[0].1.last_tool, "Bash");
        assert_eq!(claimed, HashSet::from([0]));
    }

    #[test]
    fn a_host_with_no_scanned_session_gets_a_placeholder_of_its_own_provider() {
        let host = HostRecord { id: "h".into(), provider: "Agy".into(), child_pid: 5, ..Default::default() };
        let pairs = pair(&scan_of(vec![], vec![host], HashMap::new()), &mut HashSet::new());
        assert_eq!(pairs.len(), 1);
        assert_eq!(pairs[0].1.provider, SessionProvider::Agy);
        assert_eq!(pairs[0].0.id, "h");
    }

    #[test]
    fn a_codex_tui_is_paired_to_its_host_by_process_descent_and_unowned_sessions_stay_unclaimed() {
        let host = HostRecord { id: "h".into(), provider: "Codex".into(), child_pid: 10, ..Default::default() };
        let tui = SessionInfo { session_id: "t1".into(), pid: 30, provider: SessionProvider::Codex, kind: "tui".into(), ..Default::default() };
        let elsewhere = SessionInfo { session_id: "t2".into(), pid: 99, provider: SessionProvider::Codex, kind: "tui".into(), ..Default::default() };
        let parents = HashMap::from([(30, 20), (20, 10), (99, 1)]);
        let mut claimed = HashSet::new();
        let pairs = pair(&scan_of(vec![tui, elsewhere], vec![host], parents), &mut claimed);
        assert_eq!(pairs.len(), 1);
        assert_eq!(pairs[0].1.session_id, "t1");
        assert!(claimed.contains(&0));
        assert!(!claimed.contains(&1));
    }

    #[test]
    fn a_terminal_agy_pane_takes_the_name_typed_into_it_and_a_chat_keeps_its_hosts() {
        let terminal = HostRecord { id: "t".into(), provider: "Agy".into(), session_id: "conv-terminal".into(), title: "AGY".into(), ..Default::default() };
        let chat = HostRecord {
            id: "c".into(),
            provider: "Agy".into(),
            session_id: "conv-chat".into(),
            kind: CHAT_KIND.into(),
            title: "named in the chat".into(),
            ..Default::default()
        };
        let mut pairs = vec![(terminal, SessionInfo::default()), (chat, SessionInfo::default())];
        let name_of = |id: &str| format!("renamed in a terminal: {id}");
        apply_agy_names(&mut pairs, &ProcessTable::new(), Some(&name_of));
        assert_eq!((pairs[0].1.name.as_str(), pairs[1].1.name.as_str()), ("renamed in a terminal: conv-terminal", ""));
    }

    #[test]
    fn descent_is_bounded_and_stops_at_a_missing_parent() {
        let parents: HashMap<u32, u32> = (2..=40).map(|i| (i, i - 1)).collect();
        assert!(descends_from(5, 3, &parents));
        assert!(descends_from(7, 7, &parents));
        assert!(!descends_from(40, 1, &parents));
        assert!(!descends_from(5, 9, &parents));
        assert!(!descends_from(0, 0, &parents));
    }

    #[test]
    fn an_antigravity_model_id_names_its_effort() {
        assert_eq!(effort_of_model("gemini-4-neon-high"), "high");
        assert_eq!(effort_of_model("Gemini-3.5-Flash-XHIGH"), "xhigh");
        assert_eq!(effort_of_model("claude-opus-5"), "");
    }

    #[test]
    fn a_resumed_companion_thread_running_in_a_codex_chat_host_becomes_a_chat() {
        let host = HostRecord {
            id: "h1".into(),
            provider: "Codex".into(),
            kind: CHAT_KIND.into(),
            child_pid: 555,
            ..Default::default()
        };
        let mut codex = vec![
            SessionInfo { provider: SessionProvider::Codex, pid: 555, kind: "companion".into(), ..Default::default() },
            SessionInfo { provider: SessionProvider::Codex, pid: 555, kind: "exec".into(), ..Default::default() },
            SessionInfo { provider: SessionProvider::Codex, pid: 999, kind: "companion".into(), ..Default::default() },
        ];
        promote_hosted_codex_chats(&mut codex, &[host]);
        assert_eq!(codex[0].kind, "chat");
        assert_eq!(codex[1].kind, "exec");
        assert_eq!(codex[2].kind, "companion");
    }
}
