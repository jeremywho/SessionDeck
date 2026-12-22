//! Folds headless work back onto the Claude session that started it (`CodexAttribution.cs`).
//!
//! The codex plugin runs its second opinions as real Codex threads through a shared app-server
//! daemon: live, but with no terminal to click into. Claude's own `bg` sessions are the same. A row
//! for one offers nothing to do, so each becomes a count on its parent instead, or is dropped.

use std::collections::{HashMap, HashSet};

use crate::types::{SessionInfo, SessionProvider};

/// The rows to display: Claude sessions (carrying a count of the work they started) and
/// interactive Codex sessions. A headless thread never earns a row: attributed, it becomes a badge
/// on its parent; unattributable, it is dropped, or handed to `unowned` when the caller wants it.
pub fn fold(
    claude: Vec<SessionInfo>,
    codex: Vec<SessionInfo>,
    parents: Option<&HashMap<u32, u32>>,
    unowned: Option<&mut Vec<SessionInfo>>,
) -> Vec<SessionInfo> {
    fold_with_other_hosts(claude, codex, parents, None, unowned)
}

/// Like [`fold`], also excluding headless processes whose ancestor is a live non-Claude host PID
/// (for example an Agy or Codex pane running `codex exec` in `C:\Users\Jeremy`) from falling back
/// to folder-matching an unrelated Claude session.
pub fn fold_with_other_hosts(
    claude: Vec<SessionInfo>,
    codex: Vec<SessionInfo>,
    parents: Option<&HashMap<u32, u32>>,
    other_host_pids: Option<&HashSet<u32>>,
    mut unowned: Option<&mut Vec<SessionInfo>>,
) -> Vec<SessionInfo> {
    // Only sessions you could sit in are candidate parents: folding onto a headless one would hide
    // work behind something else hidden.
    let (mut rows, headless_claude): (Vec<SessionInfo>, Vec<SessionInfo>) = claude.into_iter().partition(|c| !is_headless(c));
    let owners = rows.len();

    for s in headless_claude.into_iter().chain(codex) {
        if !is_headless(&s) {
            rows.push(s);
            continue;
        }
        match owner_of_with_other_hosts(&s, &rows[..owners], parents, other_host_pids) {
            Some(i) => {
                rows[i].background_tasks += 1;
                rows[i].folded_threads.push(s);
            }
            None => {
                if let Some(u) = unowned.as_deref_mut() {
                    u.push(s);
                }
            }
        }
    }
    rows
}

/// Work with no terminal behind it: Codex companion threads and `codex exec` runs, plus Claude's
/// own `bg` sessions. Claude's is matched by name, not "anything not interactive": an unrecognised
/// kind is far more likely to be a real terminal, and hiding one of those is the expensive mistake.
pub fn is_headless(s: &SessionInfo) -> bool {
    if s.provider == SessionProvider::Codex { s.kind == "companion" || s.kind == "exec" } else { s.kind == "bg" }
}

/// Index into `claude` of the session that started this thread. Strongest first: the process tree,
/// a scratchpad path naming the session, then a shared working folder, where the busy session (the
/// one waiting on a second opinion) and then the latest status change win; the first on a tie.
pub fn owner_of(headless: &SessionInfo, claude: &[SessionInfo], parents: Option<&HashMap<u32, u32>>) -> Option<usize> {
    owner_of_with_other_hosts(headless, claude, parents, None)
}

fn owner_of_with_other_hosts(
    headless: &SessionInfo,
    claude: &[SessionInfo],
    parents: Option<&HashMap<u32, u32>>,
    other_host_pids: Option<&HashSet<u32>>,
) -> Option<usize> {
    if let Some(i) = owner_by_process_tree(headless, claude, parents) {
        return Some(i);
    }
    if let Some(id) = scratchpad_session_id(&headless.cwd)
        && let Some(i) = claude.iter().position(|c| c.session_id.eq_ignore_ascii_case(&id))
    {
        return Some(i);
    }
    if descends_from_other_host(headless.pid, parents, other_host_pids) {
        return None;
    }

    let mut best: Option<usize> = None;
    for (i, c) in claude.iter().enumerate() {
        if !same_path(&c.cwd, &headless.cwd) {
            continue;
        }
        let rank = |s: &SessionInfo| (s.status == "busy", s.status_updated_at);
        if best.is_none_or(|b| rank(c) > rank(&claude[b])) {
            best = Some(i);
        }
    }
    best
}

fn descends_from_other_host(
    pid: u32,
    parents: Option<&HashMap<u32, u32>>,
    other_host_pids: Option<&HashSet<u32>>,
) -> bool {
    let (Some(parents), Some(others)) = (parents, other_host_pids) else {
        return false;
    };
    if pid == 0 || others.is_empty() {
        return false;
    }
    let mut cur = pid;
    for _ in 0..12 {
        if others.contains(&cur) {
            return true;
        }
        let Some(&parent) = parents.get(&cur) else {
            return false;
        };
        if parent == 0 || parent == cur {
            return false;
        }
        cur = parent;
    }
    false
}

/// The nearest ancestor process that is itself a listed session. Bounded to 12 hops, so a deep
/// shell nest cannot attribute a job to something merely far above it.
pub fn owner_by_process_tree(headless: &SessionInfo, claude: &[SessionInfo], parents: Option<&HashMap<u32, u32>>) -> Option<usize> {
    let parents = parents?;
    if headless.pid == 0 {
        return None;
    }
    let mut pid = headless.pid;
    for _ in 0..12 {
        let parent = *parents.get(&pid)?;
        if parent == 0 || parent == pid {
            return None;
        }
        if let Some(i) = claude.iter().position(|c| c.pid == parent) {
            return Some(i);
        }
        pid = parent;
    }
    None
}

/// The Claude session id in a scratchpad path (`…\Temp\claude\<slug>\<sessionId>\scratchpad`).
/// Anchored on the `claude` segment so an unrelated GUID elsewhere is never read as a session id.
pub fn scratchpad_session_id(path: &str) -> Option<String> {
    if path.trim().is_empty() {
        return None;
    }
    let parts: Vec<&str> = path.split(['\\', '/']).filter(|p| !p.is_empty()).collect();
    for i in 0..parts.len().saturating_sub(1) {
        if !parts[i].eq_ignore_ascii_case("claude") {
            continue;
        }
        for part in parts.iter().take((i + 4).min(parts.len())).skip(i + 1) {
            if uuid::Uuid::try_parse(part).is_ok() {
                return Some(part.to_string());
            }
        }
    }
    None
}

fn same_path(a: &str, b: &str) -> bool {
    if a.is_empty() || b.is_empty() {
        return false;
    }
    a.trim_end_matches(['\\', '/']).to_lowercase() == b.trim_end_matches(['\\', '/']).to_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{TimeZone, Utc};

    fn claude(id: &str, cwd: &str) -> SessionInfo {
        SessionInfo {
            provider: SessionProvider::Claude,
            session_id: id.into(),
            cwd: cwd.into(),
            kind: "interactive".into(),
            status: "idle".into(),
            status_updated_at: Some(Utc.with_ymd_and_hms(2026, 8, 10, 9, 0, 0).unwrap()),
            ..Default::default()
        }
    }

    fn busy(id: &str, cwd: &str) -> SessionInfo {
        SessionInfo { status: "busy".into(), ..claude(id, cwd) }
    }

    fn codex(kind: &str, cwd: &str) -> SessionInfo {
        SessionInfo { provider: SessionProvider::Codex, session_id: format!("cx-{kind}{cwd}"), cwd: cwd.into(), kind: kind.into(), ..Default::default() }
    }

    fn bg(id: &str, pid: u32, cwd: &str) -> SessionInfo {
        SessionInfo { provider: SessionProvider::Claude, session_id: id.into(), kind: "bg".into(), pid, cwd: cwd.into(), ..Default::default() }
    }

    const SID: &str = "efddf6a2-fd39-4dcd-ad6b-fcaf0b100e8e";

    #[test]
    fn a_companion_thread_folds_onto_the_session_sharing_its_folder() {
        let rows = fold(vec![claude("a", r"C:\Repos\X")], vec![codex("companion", r"C:\Repos\X")], None, None);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].session_id, "a");
        assert_eq!(rows[0].background_tasks, 1);
    }

    #[test]
    fn a_headless_exec_run_folds_the_same_way() {
        let rows = fold(vec![claude("a", r"C:\Repos\X")], vec![codex("exec", r"C:\Repos\X")], None, None);
        assert_eq!(rows[0].background_tasks, 1);
    }

    #[test]
    fn an_interactive_codex_session_still_gets_its_own_row() {
        let tui = codex("tui", r"C:\Repos\X");
        let rows = fold(vec![claude("a", r"C:\Repos\X")], vec![tui.clone()], None, None);
        assert!(rows.contains(&tui));
        assert_eq!(rows[0].background_tasks, 0);
    }

    #[test]
    fn an_unattributable_thread_is_hidden_rather_than_shown() {
        let orphan = codex("companion", r"C:\Somewhere\Else");
        let rows = fold(vec![claude("a", r"C:\Repos\X")], vec![orphan.clone()], None, None);
        assert!(!rows.contains(&orphan));
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].background_tasks, 0);
    }

    #[test]
    fn no_headless_thread_ever_earns_a_row() {
        let rows = fold(
            vec![claude("a", r"C:\Repos\X")],
            vec![codex("companion", r"C:\Repos\X"), codex("exec", r"C:\Nowhere")],
            None,
            None,
        );
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].background_tasks, 1);
    }

    #[test]
    fn a_scratchpad_path_attributes_to_the_session_that_owns_it() {
        let scratch = format!(r"C:\Users\Jeremy\AppData\Local\Temp\claude\C--Users-Jeremy\{SID}\scratchpad");
        let rows = fold(vec![claude("other", r"C:\Users\Jeremy"), claude(SID, r"C:\Repos\X")], vec![codex("companion", &scratch)], None, None);
        assert_eq!(rows[1].background_tasks, 1);
        assert_eq!(rows[0].background_tasks, 0);
    }

    #[test]
    fn scratchpad_ids_are_only_read_under_a_claude_segment() {
        assert_eq!(
            scratchpad_session_id(r"C:\Users\J\AppData\Local\Temp\claude\C--Users-J\efddf6a2-fd39-4dcd-ad6b-fcaf0b100e8e\scratchpad").as_deref(),
            Some(SID)
        );
        assert_eq!(scratchpad_session_id(r"C:\Repos\X"), None);
        assert_eq!(scratchpad_session_id(""), None);
        assert_eq!(scratchpad_session_id(r"C:\builds\efddf6a2-fd39-4dcd-ad6b-fcaf0b100e8e\out"), None);
    }

    #[test]
    fn when_sessions_share_a_folder_the_busy_one_wins() {
        let rows = fold(vec![claude("idle", r"C:\Users\Jeremy"), busy("busy", r"C:\Users\Jeremy")], vec![codex("companion", r"C:\Users\Jeremy")], None, None);
        assert_eq!(rows[1].background_tasks, 1);
        assert_eq!(rows[0].background_tasks, 0);
    }

    #[test]
    fn on_a_full_tie_the_first_session_wins() {
        let rows = fold(vec![claude("one", r"C:\Users\Jeremy"), claude("two", r"C:\Users\Jeremy")], vec![codex("companion", r"C:\Users\Jeremy")], None, None);
        assert_eq!((rows[0].background_tasks, rows[1].background_tasks), (1, 0));
    }

    #[test]
    fn the_latest_status_change_breaks_a_tie_between_idle_sessions() {
        let mut later = claude("later", r"C:\Users\Jeremy");
        later.status_updated_at = Some(Utc.with_ymd_and_hms(2026, 8, 10, 10, 0, 0).unwrap());
        let rows = fold(vec![claude("earlier", r"C:\Users\Jeremy"), later], vec![codex("companion", r"C:\Users\Jeremy")], None, None);
        assert_eq!((rows[0].background_tasks, rows[1].background_tasks), (0, 1));
    }

    #[test]
    fn folder_matching_ignores_case_and_a_trailing_separator() {
        let rows = fold(vec![claude("a", r"C:\Repos\X")], vec![codex("companion", r"c:\repos\x\")], None, None);
        assert_eq!(rows[0].background_tasks, 1);
    }

    #[test]
    fn a_claude_bg_session_folds_onto_the_session_that_spawned_it() {
        let parent = SessionInfo { pid: 100, ..claude("p", r"C:\Repos\X") };
        let tree = HashMap::from([(300, 200), (200, 100)]);
        let rows = fold(vec![parent, bg("bg", 300, r"C:\Nowhere")], vec![], Some(&tree), None);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].session_id, "p");
        assert_eq!(rows[0].background_tasks, 1);
    }

    #[test]
    fn a_bg_session_with_no_findable_parent_is_hidden() {
        let other = SessionInfo { pid: 100, ..claude("p", r"C:\Repos\X") };
        let rows = fold(vec![other, bg("bg", 300, r"C:\Nowhere")], vec![], None, None);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].background_tasks, 0);
    }

    #[test]
    fn an_interactive_claude_session_is_never_hidden() {
        let parent = SessionInfo { pid: 100, ..claude("p", r"C:\Repos\X") };
        let child = SessionInfo { pid: 300, ..claude("c", r"C:\Repos\X") };
        let tree = HashMap::from([(300, 100)]);
        let rows = fold(vec![parent, child.clone()], vec![], Some(&tree), None);
        assert!(rows.contains(&child));
        assert_eq!(rows[0].background_tasks, 0);
    }

    #[test]
    fn a_headless_session_is_not_a_candidate_parent() {
        let tree = HashMap::from([(300, 100)]);
        let rows = fold(vec![bg("h", 100, r"C:\Repos\X"), bg("bg", 300, r"C:\Repos\X")], vec![], Some(&tree), None);
        assert!(rows.is_empty());
    }

    #[test]
    fn the_process_tree_walk_stops_rather_than_guessing_at_depth() {
        let far = SessionInfo { pid: 1, ..claude("far", r"C:\Repos\X") };
        let tree: HashMap<u32, u32> = (2..=500).map(|i| (i, i - 1)).collect();
        assert_eq!(owner_by_process_tree(&bg("bg", 500, r"C:\Nowhere"), &[far], Some(&tree)), None);
    }

    #[test]
    fn a_folded_thread_is_kept_on_its_owner() {
        let owner = SessionInfo { provider: SessionProvider::Claude, session_id: "c1".into(), kind: "interactive".into(), cwd: r"C:\work".into(), status: "busy".into(), ..Default::default() };
        let exec = SessionInfo { provider: SessionProvider::Codex, session_id: "x1".into(), kind: "exec".into(), cwd: r"C:\work".into(), ..Default::default() };
        let rows = fold(vec![owner], vec![exec.clone()], None, None);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].folded_threads, vec![exec]);
    }

    #[test]
    fn a_thread_with_no_owner_is_handed_back_when_asked() {
        let owner = SessionInfo { provider: SessionProvider::Claude, session_id: "c1".into(), kind: "interactive".into(), cwd: r"C:\Users\x".into(), ..Default::default() };
        let exec = SessionInfo { provider: SessionProvider::Codex, session_id: "x1".into(), kind: "exec".into(), cwd: r"D:\Repos\.worktrees\web\feat".into(), ..Default::default() };
        let mut unowned = Vec::new();
        let rows = fold(vec![owner], vec![exec.clone()], None, Some(&mut unowned));
        assert_eq!(rows.len(), 1);
        assert_eq!(unowned, vec![exec]);
        assert!(rows[0].folded_threads.is_empty());
    }

    #[test]
    fn a_session_deck_codex_chat_is_never_folded_onto_a_claude_session() {
        let chat = codex("chat", r"C:\Users\Jeremy");
        let rows = fold(vec![claude("a", r"C:\Users\Jeremy")], vec![chat.clone()], None, None);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].background_tasks, 0);
        assert!(rows.contains(&chat));
    }

    #[test]
    fn a_codex_exec_spawned_by_a_non_claude_host_is_not_blamed_on_a_claude_session_in_the_same_folder() {
        let owner = SessionInfo { pid: 100, ..claude("a", r"C:\Users\Jeremy") };
        let exec = SessionInfo { pid: 400, ..codex("exec", r"C:\Users\Jeremy") };
        let parents = HashMap::from([(400, 300), (300, 200)]);
        let others = HashSet::from([200]);
        let mut unowned = Vec::new();
        let rows = fold_with_other_hosts(vec![owner], vec![exec.clone()], Some(&parents), Some(&others), Some(&mut unowned));
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].background_tasks, 0);
        assert_eq!(unowned, vec![exec]);
    }
}
