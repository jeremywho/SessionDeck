//! Headless owner of the pull requests board (`Daemon/PrBoardService.cs`): GitHub every minute while
//! a client shows the deck (five while hidden), worktrees every five minutes (fifteen hidden),
//! attribution every 15 s (60 s hidden), each single-flight. Nothing is polled while no client has a
//! pull requests column.

use std::collections::HashSet;
use std::panic::AssertUnwindSafe;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use sd_protocol::{Board, Settings};
use tokio::runtime::Handle;
use tokio::task::JoinHandle;

use crate::pr_attribution::{AgentLink, PrTargets, ToolCallCache, attribute};
use crate::pr_board;
use crate::pr_source::{PrSnapshot, PrSourceStatus, PullRequest, json_time};
use crate::types::{AgentView, BoxFuture, FoldedSource, PrBoardUpdate, PrSessionSource, SessionInfo, SessionProvider, SessionState};
use crate::usage_service::{SingleFlight, Work};
use crate::worktree_index::{LocalMap, Worktree};

/// How live sessions feed the pull requests board; shared with the desktop's controller.
pub struct PrSessionView;

impl PrSessionView {
    pub fn state_token(state: SessionState) -> &'static str {
        match state {
            SessionState::Working => "working",
            SessionState::Awaiting => "awaiting",
            SessionState::Error => "error",
            SessionState::Scheduled => "scheduled",
            _ => "idle",
        }
    }

    pub fn sources_from(sessions: &[SessionInfo]) -> Vec<PrSessionSource> {
        let mut seen: HashSet<String> = HashSet::new();
        sessions
            .iter()
            .filter(|s| !s.session_id.is_empty() && !s.transcript_path.is_empty())
            .filter(|s| seen.insert(s.session_id.to_lowercase()))
            .map(|s| PrSessionSource {
                session_id: s.session_id.clone(),
                provider: s.provider,
                kind: s.kind.clone(),
                cwd: s.cwd.clone(),
                updated_at: s.updated_at,
                transcript_path: s.transcript_path.clone(),
                folded: s
                    .folded_threads
                    .iter()
                    .map(|f| FoldedSource { transcript_path: f.transcript_path.clone(), provider: f.provider, kind: f.kind.clone(), cwd: f.cwd.clone(), updated_at: f.updated_at })
                    .collect(),
            })
            .collect()
    }

    pub fn describe_unowned(s: &SessionInfo) -> AgentView {
        let name = if s.provider == SessionProvider::Codex { format!("Codex {} {}", s.kind, s.short_id()) } else { s.display_name().to_string() };
        AgentView { name, provider: s.provider.to_string(), state: "working".into(), clickable: false }
    }
}

const VISIBLE_INTERVAL: Duration = Duration::from_secs(60);
const HIDDEN_INTERVAL: Duration = Duration::from_secs(5 * 60);
pub const MIN_GAP: Duration = Duration::from_secs(15);
const VISIBLE_ATTRIBUTION_INTERVAL: Duration = Duration::from_secs(15);
const HIDDEN_ATTRIBUTION_INTERVAL: Duration = Duration::from_secs(60);
const VISIBLE_WORKTREE_INTERVAL: Duration = Duration::from_secs(5 * 60);
const HIDDEN_WORKTREE_INTERVAL: Duration = Duration::from_secs(15 * 60);
const GH_TIMEOUT: Duration = Duration::from_secs(60);
const MERGEABILITY_RETRY: Duration = Duration::from_secs(3);

/// `(github, attribution, worktree)` polling periods.
pub fn intervals_for(visible: bool) -> (Duration, Duration, Duration) {
    if visible {
        (VISIBLE_INTERVAL, VISIBLE_ATTRIBUTION_INTERVAL, VISIBLE_WORKTREE_INTERVAL)
    } else {
        (HIDDEN_INTERVAL, HIDDEN_ATTRIBUTION_INTERVAL, HIDDEN_WORKTREE_INTERVAL)
    }
}

pub fn past_min_gap(last_start_utc: Option<DateTime<Utc>>, now_utc: DateTime<Utc>) -> bool {
    last_start_utc.is_none_or(|last| now_utc - last >= chrono::Duration::from_std(MIN_GAP).unwrap_or_default())
}

/// What decides a full re-render: everything but when it was fetched and the last error.
pub fn signature(board: &Board) -> String {
    pr_board::signature(board)
}

fn fetch_token(board: &Board) -> String {
    format!("{}|{}", board.fetched_at.as_deref().unwrap_or(""), board.error)
}

pub type SettingsMutation<'a> = &'a mut dyn FnMut(&mut Settings);
pub type ScanWorktrees = Arc<dyn Fn(&[PullRequest], &[String]) -> (Vec<Worktree>, LocalMap) + Send + Sync>;
pub type PrBoardHandler = Arc<dyn Fn(&PrBoardUpdate) + Send + Sync>;

pub type DescribeSession = Arc<dyn Fn(&str) -> Option<AgentView> + Send + Sync>;

/// What the service reads and polls through. The settings owner and the session list are the
/// caller's; GitHub, worktrees and the clock default to the real ones.
#[derive(Clone)]
pub struct PrBoardDeps {
    pub get_settings: Arc<dyn Fn() -> Settings + Send + Sync>,
    pub mutate_settings: Arc<dyn Fn(SettingsMutation<'_>) + Send + Sync>,
    pub get_sources: Arc<dyn Fn() -> Vec<PrSessionSource> + Send + Sync>,
    pub describe_session: DescribeSession,
    pub fetch_github: Arc<dyn Fn() -> BoxFuture<'static, PrSnapshot> + Send + Sync>,
    pub scan_worktrees: ScanWorktrees,
    pub utc_now: Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>,
    pub visible: bool,
    pub has_pr_pane: bool,
}

impl PrBoardDeps {
    pub fn new(
        get_settings: Arc<dyn Fn() -> Settings + Send + Sync>,
        mutate_settings: Arc<dyn Fn(SettingsMutation<'_>) + Send + Sync>,
        get_sources: Arc<dyn Fn() -> Vec<PrSessionSource> + Send + Sync>,
        describe_session: DescribeSession,
    ) -> Self {
        Self {
            get_settings,
            mutate_settings,
            get_sources,
            describe_session,
            fetch_github: Arc::new(|| Box::pin(fetch_github_default())),
            scan_worktrees: Arc::new(crate::worktree_index::scan),
            utc_now: Arc::new(Utc::now),
            visible: false,
            has_pr_pane: false,
        }
    }
}

async fn fetch_github_default() -> PrSnapshot {
    let gh = |args: Vec<String>| -> BoxFuture<'static, crate::gh_cli::GhResult> { Box::pin(crate::gh_cli::run_async(args, Some(GH_TIMEOUT))) };
    crate::pr_source::fetch(&gh, Utc::now(), MERGEABILITY_RETRY).await
}

struct State {
    disposed: bool,
    visible: bool,
    has_pr_pane: bool,
    last_github_start: Option<DateTime<Utc>>,
    shown: Option<PrSnapshot>,
    error: String,
    heads: String,
    worktrees: Vec<Worktree>,
    local: LocalMap,
    links: Vec<AgentLink>,
    current: Board,
    posted: String,
    posted_fetch: String,
    timers: Vec<JoinHandle<()>>,
    handle: Option<Handle>,
}

struct Inner {
    deps: PrBoardDeps,
    github: Arc<SingleFlight>,
    worktree_pass: Arc<SingleFlight>,
    attribution_pass: Arc<SingleFlight>,
    calls: Arc<Mutex<ToolCallCache>>,
    state: Mutex<State>,
    publish_gate: Mutex<()>,
    handlers: Mutex<Vec<PrBoardHandler>>,
}

pub struct PrBoardService {
    inner: Arc<Inner>,
}

fn flight(weak: &Weak<Inner>, pass: fn(Arc<Inner>) -> BoxFuture<'static, ()>) -> Arc<SingleFlight> {
    let w = weak.clone();
    let work: Work = Arc::new(move || {
        let w = w.clone();
        Box::pin(async move {
            if let Some(inner) = w.upgrade() {
                pass(inner).await;
            }
        })
    });
    SingleFlight::new(work)
}

impl PrBoardService {
    pub fn new(deps: PrBoardDeps) -> Self {
        let inner = Arc::new_cyclic(|weak: &Weak<Inner>| {
            let (visible, has_pr_pane) = (deps.visible, deps.has_pr_pane);
            let inner = Inner {
                deps,
                github: flight(weak, |i| Box::pin(i.fetch_github_once())),
                worktree_pass: flight(weak, |i| Box::pin(i.refresh_worktrees())),
                attribution_pass: flight(weak, |i| Box::pin(i.refresh_attribution())),
                calls: Arc::new(Mutex::new(ToolCallCache::new())),
                state: Mutex::new(State {
                    disposed: false,
                    visible,
                    has_pr_pane,
                    last_github_start: None,
                    shown: None,
                    error: String::new(),
                    heads: String::new(),
                    worktrees: Vec::new(),
                    local: LocalMap::new(),
                    links: Vec::new(),
                    current: Board::default(),
                    posted: String::new(),
                    posted_fetch: String::new(),
                    timers: Vec::new(),
                    handle: None,
                }),
                publish_gate: Mutex::new(()),
                handlers: Mutex::new(Vec::new()),
            };
            let board = inner.build(None, "", &[], &LocalMap::new(), &[]);
            {
                let mut s = inner.lock();
                s.posted = signature(&board);
                s.posted_fetch = fetch_token(&board);
                s.current = board;
            }
            inner
        });
        Self { inner }
    }

    pub fn current(&self) -> Board {
        self.inner.lock().current.clone()
    }

    pub fn current_intervals(&self) -> (Duration, Duration, Duration) {
        intervals_for(self.inner.lock().visible)
    }

    /// Raised when the board's value moved, in order, outside every lock of the service.
    pub fn on_changed(&self, handler: impl Fn(&PrBoardUpdate) + Send + Sync + 'static) {
        self.inner.handlers.lock().unwrap_or_else(|e| e.into_inner()).push(Arc::new(handler));
    }

    /// Starts the three timers on the current tokio runtime and asks GitHub once.
    pub fn start(&self) {
        let handle = Handle::current();
        for f in [&self.inner.github, &self.inner.worktree_pass, &self.inner.attribution_pass] {
            f.bind(handle.clone());
        }
        {
            let mut s = self.inner.lock();
            if s.disposed || !s.timers.is_empty() {
                return;
            }
            s.handle = Some(handle.clone());
            s.timers = spawn_timers(&self.inner, &handle, s.visible);
        }
        drop(self.inner.request_github(false));
    }

    /// A client reports whether the deck is on screen and whether it holds a pull requests column.
    pub fn set_visibility(&self, visible: bool, has_pr_pane: bool) {
        let (became_visible, needs_first_fetch) = {
            let mut s = self.inner.lock();
            if s.disposed {
                return;
            }
            let changed = visible != s.visible;
            s.visible = visible;
            s.has_pr_pane = has_pr_pane;
            if changed
                && !s.timers.is_empty()
                && let Some(handle) = s.handle.clone()
            {
                for t in s.timers.drain(..) {
                    t.abort();
                }
                s.timers = spawn_timers(&self.inner, &handle, visible);
            }
            (changed && visible, has_pr_pane && s.shown.is_none())
        };
        if became_visible || needs_first_fetch {
            drop(self.inner.request_github(false));
        }
    }

    /// The page's "Refresh now": GitHub (past the minimum gap when `force`) and worktrees.
    pub fn request_refresh(&self, force: bool) -> BoxFuture<'static, ()> {
        let github = self.inner.request_github(force);
        let worktrees = self.inner.worktree_pass.run();
        Box::pin(async move {
            futures_util::future::join(github, worktrees).await;
        })
    }

    pub fn notify_sessions_changed(&self) {
        drop(self.inner.attribution_pass.run());
    }

    pub fn toggle_section(&self, name: &str) -> Board {
        if name.is_empty() {
            return self.current();
        }
        let _publish = self.inner.publish_gate.lock().unwrap_or_else(|e| e.into_inner());
        (self.inner.deps.mutate_settings)(&mut |s: &mut Settings| toggle(&mut s.pr_collapsed_sections, name));
        self.inner.publish_locked()
    }

    pub fn toggle_series(&self, key: &str) -> Board {
        if key.is_empty() {
            return self.current();
        }
        let _publish = self.inner.publish_gate.lock().unwrap_or_else(|e| e.into_inner());
        (self.inner.deps.mutate_settings)(&mut |s: &mut Settings| toggle(&mut s.pr_expanded_series, key));
        self.inner.publish_locked()
    }

    pub fn dispose(&self) {
        let timers = {
            let mut s = self.inner.lock();
            if s.disposed {
                return;
            }
            s.disposed = true;
            std::mem::take(&mut s.timers)
        };
        for t in timers {
            t.abort();
        }
    }
}

impl Drop for PrBoardService {
    fn drop(&mut self) {
        self.dispose();
    }
}

fn toggle(list: &mut Vec<String>, item: &str) {
    match list.iter().position(|x| x == item) {
        Some(i) => {
            list.remove(i);
        }
        None => list.push(item.to_string()),
    }
}

fn spawn_timers(inner: &Arc<Inner>, handle: &Handle, visible: bool) -> Vec<JoinHandle<()>> {
    let (github, attribution, worktree) = intervals_for(visible);
    let weak = Arc::downgrade(inner);
    vec![
        handle.spawn(every(github, weak.clone(), |i| {
            drop(i.request_github(false));
        })),
        handle.spawn(every(attribution, weak.clone(), |i| {
            drop(i.attribution_pass.run());
        })),
        handle.spawn(every(worktree, weak, |i| {
            drop(i.worktree_pass.run());
        })),
    ]
}

async fn every(period: Duration, weak: Weak<Inner>, action: impl Fn(&Arc<Inner>) + Send + 'static) {
    loop {
        tokio::time::sleep(period).await;
        let Some(inner) = weak.upgrade() else { return };
        action(&inner);
    }
}

impl Inner {
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn request_github(&self, force: bool) -> BoxFuture<'static, ()> {
        {
            let s = self.lock();
            if s.disposed || !s.has_pr_pane || (!force && !past_min_gap(s.last_github_start, (self.deps.utc_now)())) {
                return Box::pin(async {});
            }
        }
        self.github.run()
    }

    async fn fetch_github_once(self: Arc<Self>) {
        {
            let mut s = self.lock();
            if s.disposed {
                return;
            }
            s.last_github_start = Some((self.deps.utc_now)());
        }
        let started = Instant::now();
        let snap = (self.deps.fetch_github)().await;
        let ms = started.elapsed().as_millis();
        if ms >= 5000 {
            crate::paths::log_perf(&format!("pr-github {ms}ms prs={} status={:?}", snap.prs.len(), snap.status));
        }
        let ok = snap.status == PrSourceStatus::Ok;
        if ok {
            self.prune_expanded_series(&snap.prs);
        }
        let moved = {
            let mut s = self.lock();
            s.error = if ok { String::new() } else { snap.error.clone() };
            let keep_old = !ok && s.shown.as_ref().is_some_and(|p| p.status == PrSourceStatus::Ok);
            if !keep_old {
                s.shown = Some(snap);
            }
            let mut heads: Vec<String> =
                s.shown.as_ref().map(|p| p.prs.iter().map(|p| format!("{}#{}={}", p.key().repo, p.number, p.head_oid)).collect()).unwrap_or_default();
            heads.sort();
            let heads = heads.join("|");
            let moved = heads != s.heads;
            s.heads = heads;
            moved
        };
        if moved {
            drop(self.worktree_pass.run());
        }
        self.publish();
    }

    /// Series that no longer exist are forgotten; settings are written only when one actually goes.
    fn prune_expanded_series(&self, prs: &[PullRequest]) {
        let live = pr_board::series_keys(prs);
        let _publish = self.publish_gate.lock().unwrap_or_else(|e| e.into_inner());
        if !(self.deps.get_settings)().pr_expanded_series.iter().any(|k| !live.contains(k)) {
            return;
        }
        (self.deps.mutate_settings)(&mut |s: &mut Settings| s.pr_expanded_series.retain(|k| live.contains(k)));
    }

    async fn refresh_worktrees(self: Arc<Self>) {
        let shown = {
            let s = self.lock();
            match &s.shown {
                Some(p) if !s.disposed && s.has_pr_pane && p.status == PrSourceStatus::Ok => p.clone(),
                _ => return,
            }
        };
        let roots = (self.deps.get_settings)().pr_repo_roots;
        let scan = self.deps.scan_worktrees.clone();
        let started = Instant::now();
        let Ok((worktrees, local)) = tokio::task::spawn_blocking(move || scan(&shown.prs, &roots)).await else { return };
        let ms = started.elapsed().as_millis();
        if ms >= 2000 {
            crate::paths::log_perf(&format!("pr-worktrees {ms}ms worktrees={} local={}", worktrees.len(), local.len()));
        }
        {
            let mut s = self.lock();
            s.worktrees = worktrees;
            s.local = local;
        }
        self.publish();
        drop(self.attribution_pass.run());
    }

    async fn refresh_attribution(self: Arc<Self>) {
        let (shown, worktrees) = {
            let s = self.lock();
            match &s.shown {
                Some(p) if !s.disposed && s.has_pr_pane && p.status == PrSourceStatus::Ok => (p.clone(), s.worktrees.clone()),
                _ => return,
            }
        };
        let sessions = (self.deps.get_sources)();
        let targets = PrTargets::from(&shown.prs, &worktrees);
        let now = (self.deps.utc_now)();
        let calls = self.calls.clone();
        let count = sessions.len();
        let started = Instant::now();
        let Ok(links) = tokio::task::spawn_blocking(move || {
            let mut cache = calls.lock().unwrap_or_else(|e| e.into_inner());
            attribute(&sessions, &targets, &mut cache, now)
        })
        .await
        else {
            return;
        };
        let ms = started.elapsed().as_millis();
        if ms >= 1000 {
            crate::paths::log_perf(&format!("pr-attribution {ms}ms sessions={count} links={}", links.len()));
        }
        self.lock().links = links;
        self.publish();
    }

    fn publish(&self) -> Board {
        let _publish = self.publish_gate.lock().unwrap_or_else(|e| e.into_inner());
        self.publish_locked()
    }

    /// Rebuilds the board and raises the change only when its value moved, so an unchanged refresh
    /// neither re-renders nor closes an open tooltip. The caller holds `publish_gate`.
    fn publish_locked(&self) -> Board {
        let (shown, error, worktrees, local, links) = {
            let s = self.lock();
            (s.shown.clone(), s.error.clone(), s.worktrees.clone(), s.local.clone(), s.links.clone())
        };
        let board = self.build(shown.as_ref(), &error, &worktrees, &local, &links);
        let sig = signature(&board);
        let fetch = fetch_token(&board);
        let (update, disposed) = {
            let mut s = self.lock();
            s.current = board.clone();
            let update = if sig != s.posted {
                s.posted = sig.clone();
                s.posted_fetch = fetch;
                Some(PrBoardUpdate { board: board.clone(), full_change: true, signature: sig })
            } else if fetch != s.posted_fetch {
                s.posted_fetch = fetch;
                Some(PrBoardUpdate { board: board.clone(), full_change: false, signature: sig })
            } else {
                None
            };
            (update, s.disposed)
        };
        if let Some(update) = update
            && !disposed
        {
            let handlers: Vec<PrBoardHandler> = self.handlers.lock().unwrap_or_else(|e| e.into_inner()).clone();
            for h in handlers {
                if std::panic::catch_unwind(AssertUnwindSafe(|| h(&update))).is_err() {
                    crate::paths::log_perf("pr-board Changed handler panicked");
                }
            }
        }
        board
    }

    fn build(&self, shown: Option<&PrSnapshot>, error: &str, worktrees: &[Worktree], local: &LocalMap, links: &[AgentLink]) -> Board {
        let settings = (self.deps.get_settings)();
        let expanded: HashSet<String> = settings.pr_expanded_series.into_iter().collect();
        let collapsed: HashSet<String> = settings.pr_collapsed_sections.into_iter().collect();
        let describe = |id: &str| (self.deps.describe_session)(id);
        pr_board::build(shown, error, worktrees, local, links, &describe, &expanded, Some(&collapsed))
    }
}

/// The board's `fetchedAt` as it is written for a time, for callers comparing an update.
pub fn fetched_at_text(t: DateTime<Utc>) -> String {
    json_time(t)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use std::sync::atomic::{AtomicI32, Ordering};

    fn t0() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 18, 12, 0, 0).unwrap()
    }

    #[derive(Clone)]
    struct PrRig {
        now: Arc<Mutex<DateTime<Utc>>>,
        fetched_at: Arc<Mutex<DateTime<Utc>>>,
        prs: Arc<Mutex<Vec<PullRequest>>>,
        fetches: Arc<AtomicI32>,
        mutations: Arc<AtomicI32>,
        settings: Arc<Mutex<Settings>>,
        events: Arc<Mutex<Vec<PrBoardUpdate>>>,
    }

    impl PrRig {
        fn new() -> Self {
            Self {
                now: Arc::new(Mutex::new(t0())),
                fetched_at: Arc::new(Mutex::new(t0())),
                prs: Arc::new(Mutex::new(Vec::new())),
                fetches: Arc::new(AtomicI32::new(0)),
                mutations: Arc::new(AtomicI32::new(0)),
                settings: Arc::new(Mutex::new(Settings { pr_repo_roots: vec![], pr_expanded_series: vec![], pr_collapsed_sections: vec![], ..Settings::default() })),
                events: Arc::new(Mutex::new(Vec::new())),
            }
        }

        fn build(&self, visible: bool, has_pr_pane: bool) -> PrBoardService {
            let (r1, r2, r3, r4) = (self.clone(), self.clone(), self.clone(), self.clone());
            let deps = PrBoardDeps {
                get_settings: Arc::new(move || r1.settings.lock().unwrap().clone()),
                mutate_settings: Arc::new(move |change: SettingsMutation<'_>| {
                    let mut s = r2.settings.lock().unwrap();
                    change(&mut s);
                    r2.mutations.fetch_add(1, Ordering::SeqCst);
                }),
                get_sources: Arc::new(Vec::new),
                describe_session: Arc::new(|_| None),
                fetch_github: Arc::new(move || {
                    r3.fetches.fetch_add(1, Ordering::SeqCst);
                    let snap = PrSnapshot {
                        status: PrSourceStatus::Ok,
                        prs: r3.prs.lock().unwrap().clone(),
                        warnings: vec![],
                        error: String::new(),
                        fetched_at: *r3.fetched_at.lock().unwrap(),
                    };
                    Box::pin(async move { snap })
                }),
                scan_worktrees: Arc::new(|_, _| (Vec::new(), LocalMap::new())),
                utc_now: Arc::new(move || *r4.now.lock().unwrap()),
                visible,
                has_pr_pane,
            };
            let svc = PrBoardService::new(deps);
            let events = self.events.clone();
            svc.on_changed(move |u| events.lock().unwrap().push(u.clone()));
            svc
        }

        fn fetches(&self) -> i32 {
            self.fetches.load(Ordering::SeqCst)
        }
    }

    fn pr(number: i32, title: &str, head: &str) -> PullRequest {
        PullRequest {
            id: format!("PR_{number}"),
            repo: "Owner/Repo".into(),
            number,
            title: title.into(),
            url: format!("https://github.com/Owner/Repo/pull/{number}"),
            created_at: t0() - chrono::Duration::days(1),
            base_ref: "main".into(),
            head_ref: head.into(),
            head_oid: format!("oid{number}"),
            ..PullRequest::default()
        }
    }

    fn series_pair() -> Vec<PullRequest> {
        vec![pr(1, "Ship it", "ship-1"), pr(2, "Ship it", "ship-2")]
    }

    async fn within<F: std::future::Future>(f: F) -> F::Output {
        tokio::time::timeout(Duration::from_secs(10), f).await.expect("finished within 10 s")
    }

    async fn wait_until(condition: impl Fn() -> bool) {
        within(async {
            while !condition() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
    }

    #[test]
    fn pr_cadence_and_signature_match_the_desktop_controller() {
        assert_eq!((Duration::from_secs(60), Duration::from_secs(15), Duration::from_secs(300)), intervals_for(true));
        assert_eq!((Duration::from_secs(300), Duration::from_secs(60), Duration::from_secs(900)), intervals_for(false));
        assert!(!past_min_gap(Some(t0()), t0() + chrono::Duration::seconds(14)));
        assert!(past_min_gap(Some(t0()), t0() + chrono::Duration::seconds(15)));
        assert!(past_min_gap(None, t0()));
        let board = Board { status: "ok".into(), fetched_at: Some(json_time(t0())), ..Board::default() };
        let later = Board { fetched_at: Some(json_time(t0() + chrono::Duration::minutes(3))), error: "boom".into(), ..board.clone() };
        assert_eq!(signature(&board), signature(&later));
        assert!(!signature(&board).contains("fetchedAt\":\"2026"));
    }

    #[test]
    fn pr_session_view_feeds_the_board() {
        assert_eq!("working", PrSessionView::state_token(SessionState::Working));
        assert_eq!("idle", PrSessionView::state_token(SessionState::Completed));
        let a = SessionInfo { session_id: "ABC".into(), transcript_path: "t1".into(), ..SessionInfo::default() };
        let dup = SessionInfo { session_id: "abc".into(), transcript_path: "t2".into(), ..SessionInfo::default() };
        let none = SessionInfo { session_id: "x".into(), ..SessionInfo::default() };
        let sources = PrSessionView::sources_from(&[a, dup, none]);
        assert_eq!(vec!["t1"], sources.iter().map(|s| s.transcript_path.as_str()).collect::<Vec<_>>());
        let codex = SessionInfo { provider: SessionProvider::Codex, kind: "exec".into(), session_id: "0123456789".into(), ..SessionInfo::default() };
        assert_eq!(
            AgentView { name: "Codex exec 01234567".into(), provider: "Codex".into(), state: "working".into(), clickable: false },
            PrSessionView::describe_unowned(&codex)
        );
    }

    #[tokio::test]
    async fn pr_polling_slows_down_when_the_desktop_is_hidden() {
        let rig = PrRig::new();
        let svc = rig.build(true, true);
        svc.start();
        assert_eq!(intervals_for(true), svc.current_intervals());
        svc.set_visibility(false, true);
        assert_eq!((Duration::from_secs(300), Duration::from_secs(60), Duration::from_secs(900)), svc.current_intervals());
    }

    #[tokio::test]
    async fn pr_nothing_is_polled_without_a_pull_requests_column_and_the_first_one_fetches_at_once() {
        let rig = PrRig::new();
        let svc = rig.build(true, false);
        svc.start();
        within(svc.request_refresh(true)).await;
        assert_eq!(0, rig.fetches());
        assert_eq!("loading", svc.current().status);

        svc.set_visibility(true, true);
        wait_until(|| svc.current().status == "ok").await;
        assert_eq!(1, rig.fetches());
    }

    #[tokio::test]
    async fn pr_github_keeps_a_minimum_gap_unless_forced() {
        let rig = PrRig::new();
        let svc = rig.build(true, true);
        within(svc.request_refresh(false)).await;
        within(svc.request_refresh(false)).await;
        assert_eq!(1, rig.fetches());
        within(svc.request_refresh(true)).await;
        assert_eq!(2, rig.fetches());
        *rig.now.lock().unwrap() = t0() + chrono::Duration::seconds(15);
        within(svc.request_refresh(false)).await;
        assert_eq!(3, rig.fetches());
    }

    #[tokio::test]
    async fn pr_toggles_persist_through_the_settings_owner_and_are_full_changes() {
        let rig = PrRig::new();
        *rig.prs.lock().unwrap() = series_pair();
        let svc = rig.build(true, true);
        within(svc.request_refresh(true)).await;
        let current = svc.current();
        assert_eq!(1, current.sections.len());
        assert_eq!(1, current.sections[0].rows.len());
        let series = &current.sections[0].rows[0];
        assert_eq!(("series:owner/repo|Ship it", false), (series.key.as_str(), series.expanded));
        rig.events.lock().unwrap().clear();
        let mutations_before = rig.mutations.load(Ordering::SeqCst);

        let collapsed = svc.toggle_section("Live");
        assert_eq!(vec!["Live".to_string()], rig.settings.lock().unwrap().pr_collapsed_sections);
        assert!(collapsed.sections[0].collapsed);
        {
            let events = rig.events.lock().unwrap();
            assert_eq!(1, events.len());
            assert!(events[0].full_change);
            assert_eq!(signature(&collapsed), events[0].signature);
        }

        let expanded = svc.toggle_series("owner/repo|Ship it");
        assert_eq!(vec!["owner/repo|Ship it".to_string()], rig.settings.lock().unwrap().pr_expanded_series);
        assert!(expanded.sections[0].rows[0].expanded);
        {
            let events = rig.events.lock().unwrap();
            assert_eq!(2, events.len());
            assert!(events[1].full_change);
        }
        assert_eq!(mutations_before + 2, rig.mutations.load(Ordering::SeqCst));

        svc.toggle_section("Live");
        assert!(rig.settings.lock().unwrap().pr_collapsed_sections.is_empty());
        assert!(!svc.current().sections[0].collapsed);
    }

    #[tokio::test]
    async fn pr_the_same_data_fetched_later_is_not_a_full_change() {
        let rig = PrRig::new();
        *rig.prs.lock().unwrap() = series_pair();
        let svc = rig.build(true, true);
        within(svc.request_refresh(true)).await;
        {
            let events = rig.events.lock().unwrap();
            assert_eq!(1, events.len());
            assert!(events[0].full_change);
        }
        let later = t0() + chrono::Duration::minutes(1);
        *rig.fetched_at.lock().unwrap() = later;
        within(svc.request_refresh(true)).await;

        let events = rig.events.lock().unwrap();
        assert_eq!(2, events.len());
        let update = &events[1];
        assert!(!update.full_change);
        assert_eq!(Some(fetched_at_text(later)), update.board.fetched_at);
        assert_eq!(events[0].signature, update.signature);
    }

    #[tokio::test]
    async fn pr_expanded_series_that_are_gone_are_pruned_once() {
        let rig = PrRig::new();
        *rig.prs.lock().unwrap() = series_pair();
        rig.settings.lock().unwrap().pr_expanded_series = vec!["owner/repo|Ship it".into(), "owner/repo|Gone".into()];
        let svc = rig.build(true, true);
        within(svc.request_refresh(true)).await;
        assert_eq!(vec!["owner/repo|Ship it".to_string()], rig.settings.lock().unwrap().pr_expanded_series);
        assert_eq!(1, rig.mutations.load(Ordering::SeqCst));
        within(svc.request_refresh(true)).await;
        assert_eq!(1, rig.mutations.load(Ordering::SeqCst));
    }
}
