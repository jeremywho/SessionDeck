//! Headless diagnostics (`Program.cs` `--list`, `--prs`, `--windows`): each builds what the deck would show once and
//! dumps it to a file under `%TEMP%`, for verification from a script.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::path::PathBuf;
use std::time::Duration;

use chrono::{DateTime, Local, Utc};
use futures_util::future::BoxFuture;

use sd_daemon::codex_scanner::UsageMeter;
use sd_daemon::gh_cli::{self, GhResult};
use sd_daemon::pr_attribution::{self, PrTargets, ToolCallCache};
use sd_daemon::pr_board_service::PrSessionView;
use sd_daemon::types::{AgentView, SessionInfo, SessionState};
use sd_host::HostRecord;
use sd_daemon::window_activator::{TopWindow, WindowsByPid};
use sd_daemon::{codex_attribution, codex_scanner, native, paths, pr_board, pr_source, session_pipeline, session_scanner, settings_io, worktree_index};

pub const LIST_FILE: &str = "sessiondeck-dump.txt";
pub const PRS_FILE: &str = "sessiondeck-prs.json";
pub const WINDOWS_FILE: &str = "sessiondeck-windows-test.txt";

const GH_TIMEOUT: Duration = Duration::from_secs(60);
const MERGEABILITY_RETRY: Duration = Duration::from_secs(3);

fn temp_file(name: &str) -> PathBuf {
    std::env::temp_dir().join(name)
}

fn write_dump(name: &str, text: &str) -> i32 {
    match std::fs::write(temp_file(name), text) {
        Ok(()) => 0,
        Err(e) => {
            paths::log_error(&format!("{name}: {e}"));
            1
        }
    }
}

/// `--list`: the plan meters as seeded at startup, then one line per host and the session paired with it.
pub fn run_list() -> i32 {
    session_pipeline::warm_up();
    let mut text = String::new();
    for m in codex_scanner::plan_meters() {
        text.push_str(&plan_line(&m));
    }
    let scan = session_pipeline::scan(false);
    for (h, s) in session_pipeline::pair(&scan, &mut HashSet::new()) {
        text.push_str(&session_line(&h, &s));
    }
    write_dump(LIST_FILE, &text)
}

/// `$"{ResetsAt:g}"` in en-US: short date and short time, empty when there is none.
fn general_time(at: Option<DateTime<Utc>>) -> String {
    at.map(|t| t.with_timezone(&Local).format("%-m/%-d/%Y %-I:%M %p").to_string()).unwrap_or_default()
}

pub fn plan_line(m: &UsageMeter) -> String {
    format!("PLAN\t{}\t{}%\t{}\tresets {}\t{}\n", m.label, m.percent, m.severity, general_time(m.resets_at), m.note)
}

pub fn session_line(h: &HostRecord, s: &SessionInfo) -> String {
    let status = if s.api_error { "ERROR" } else { s.status.as_str() };
    let mut line = String::new();
    let _ = writeln!(
        line,
        "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}/{}\tcodex-tasks:{}\t{}\t{}\t{}\thost:{}",
        s.provider.as_str(),
        s.pid,
        status,
        s.short_id(),
        s.model,
        s.effort,
        s.context_display(),
        s.subagents_active,
        s.subagents_total,
        s.background_tasks,
        s.last_tool,
        s.display_name(),
        s.cwd,
        h.id
    );
    line
}

/// `--prs`: the pull requests board built once, with the saved expanded series and collapsed sections.
pub fn run_prs() -> i32 {
    let Ok(runtime) = tokio::runtime::Builder::new_current_thread().enable_all().build() else { return 1 };
    let settings = settings_io::load(&paths::settings_path());
    let gh = |args: Vec<String>| -> BoxFuture<'static, GhResult> { Box::pin(gh_cli::run_async(args, Some(GH_TIMEOUT))) };
    let snap = runtime.block_on(pr_source::fetch(&gh, Utc::now(), MERGEABILITY_RETRY));
    let (worktrees, local) = if snap.status == pr_source::PrSourceStatus::Ok {
        worktree_index::scan(&snap.prs, &settings.pr_repo_roots)
    } else {
        (Vec::new(), HashMap::new())
    };
    codex_scanner::probe();
    let mut unowned = Vec::new();
    let parents = native::build_parent_map();
    let sessions = codex_attribution::fold(session_scanner::scan(), codex_scanner::scan(), Some(&parents), Some(&mut unowned));
    let all: Vec<SessionInfo> = sessions.iter().chain(unowned.iter()).cloned().collect();
    let links = pr_attribution::attribute(&PrSessionView::sources_from(&all), &PrTargets::from(&snap.prs, &worktrees), &mut ToolCallCache::new(), Utc::now());
    let by_id = first_by_id(&sessions);
    let unowned_by_id = first_by_id(&unowned);
    let describe = |id: &str| -> Option<AgentView> {
        let key = id.to_lowercase();
        if let Some(s) = by_id.get(&key) {
            let state = if s.api_error { SessionState::Error } else { SessionState::from_status(&s.status) };
            return Some(AgentView { name: s.display_name().to_string(), provider: s.provider.to_string(), state: PrSessionView::state_token(state).into(), clickable: true });
        }
        unowned_by_id.get(&key).map(|u| PrSessionView::describe_unowned(u))
    };
    let expanded: HashSet<String> = settings.pr_expanded_series.into_iter().collect();
    let collapsed: HashSet<String> = settings.pr_collapsed_sections.into_iter().collect();
    let board = pr_board::build(Some(&snap), "", &worktrees, &local, &links, &describe, &expanded, Some(&collapsed));
    match serde_json::to_string_pretty(&board) {
        Ok(json) => write_dump(PRS_FILE, &json),
        Err(e) => {
            paths::log_error(&format!("{PRS_FILE}: {e}"));
            1
        }
    }
}

/// The first session for each id, ids compared without case, as `GroupBy(..., OrdinalIgnoreCase).First()`.
fn first_by_id(sessions: &[SessionInfo]) -> HashMap<String, &SessionInfo> {
    let mut map = HashMap::new();
    for s in sessions.iter().filter(|s| !s.session_id.is_empty()) {
        map.entry(s.session_id.to_lowercase()).or_insert(s);
    }
    map
}

/// `--windows`: which terminal window each row you would see maps to.
pub fn run_windows() -> i32 {
    codex_scanner::probe();
    let by_pid = windows_by_pid(native::top_windows_by_pid());
    let parents = native::build_parent_map();
    let all = codex_attribution::fold(session_scanner::scan(), codex_scanner::scan(), Some(&parents), None);
    let mut text = String::new();
    for s in &all {
        text.push_str(&window_line(s, &sd_daemon::window_activator::debug_pick(s, &by_pid)));
    }
    write_dump(WINDOWS_FILE, &text)
}

pub fn windows_by_pid(raw: HashMap<u32, Vec<(isize, String)>>) -> WindowsByPid {
    raw.into_iter().map(|(pid, windows)| (pid, windows.into_iter().map(|(hwnd, title)| TopWindow { hwnd, title }).collect())).collect()
}

pub fn window_line(s: &SessionInfo, pick: &str) -> String {
    format!("{}\t{}\t(pid {})\t-> {pick}\n", s.provider.as_str(), s.display_name(), s.pid)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sd_daemon::types::SessionProvider;

    fn session() -> SessionInfo {
        SessionInfo {
            provider: SessionProvider::Codex,
            pid: 42,
            session_id: "0123456789abcdef".into(),
            cwd: r"C:\work".into(),
            name: "named".into(),
            status: "busy".into(),
            model: "gpt-5".into(),
            effort: "high".into(),
            last_tool: "Bash".into(),
            context_tokens: 12_345,
            subagents_active: 1,
            subagents_total: 3,
            background_tasks: 2,
            ..SessionInfo::default()
        }
    }

    #[test]
    fn a_session_line_has_the_columns_of_the_dotnet_dump() {
        let host = HostRecord { id: "h1".into(), ..HostRecord::default() };
        let line = session_line(&host, &session());
        assert_eq!("Codex\t42\tbusy\t01234567\tgpt-5\thigh\t12.3k\t1/3\tcodex-tasks:2\tBash\tnamed\tC:\\work\thost:h1\n", line);
    }

    #[test]
    fn an_api_error_reads_error_in_place_of_the_status() {
        let mut s = session();
        s.api_error = true;
        let line = session_line(&HostRecord::default(), &s);
        assert!(line.contains("\tERROR\t"), "{line}");
    }

    #[test]
    fn a_plan_line_without_a_reset_leaves_it_empty() {
        let m = UsageMeter { label: "5h".into(), percent: 40, severity: "normal".into(), resets_at: None, note: "n".into(), read_at: None };
        assert_eq!("PLAN\t5h\t40%\tnormal\tresets \tn\n", plan_line(&m));
    }

    #[test]
    fn a_window_line_names_the_pick() {
        assert_eq!("Codex\tnamed\t(pid 42)\t-> (no match)\n", window_line(&session(), "(no match)"));
    }

    #[test]
    fn raw_windows_become_top_windows() {
        let map = windows_by_pid(HashMap::from([(7, vec![(99, "title".to_string())])]));
        assert_eq!(vec![TopWindow { hwnd: 99, title: "title".into() }], map[&7]);
    }
}
