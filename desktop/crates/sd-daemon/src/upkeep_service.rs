//! Headless owner of CLI version checks, the Codex update, the process environment's freshness,
//! and the unattended restart of idle sessions an update left behind (`Daemon/UpkeepService.cs`):
//! a CLI, a host protocol, a chat host revision, or proxy routing. One restart at a time, never
//! the tab in front of a focused desktop, at most once per session per target.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use chrono::{DateTime, Utc};
use futures_util::FutureExt;
use tokio::task::JoinHandle;

use crate::auto_restart_ledger::{self, AutoRestartLedger};
use crate::codex_updater;
use crate::gh_cli;
use crate::installed_versions;
use crate::paths;
use crate::types::{BoxFuture, SessionProvider, SessionState, UpkeepCandidate, UpkeepDecision};

pub const IDLE_BEFORE_RESTART: Duration = Duration::from_secs(2 * 60);
pub const VERSIONS_MAX_AGE: Duration = Duration::from_secs(10 * 60);
pub const TICK_INTERVAL: Duration = Duration::from_secs(60);
/// A host whose restart did not complete waits this long before it is tried again.
pub const RETRY_FAILED_AFTER: Duration = Duration::from_secs(60 * 60);

pub const REASON_CLI: &str = "cli";
pub const REASON_HOST: &str = "host";
pub const REASON_CHAT: &str = "chat";
pub const REASON_ENV: &str = "env";

fn span(d: Duration) -> chrono::Duration {
    chrono::Duration::from_std(d).unwrap_or(chrono::Duration::MAX)
}

pub type RestartFn = Arc<dyn Fn(UpkeepDecision) -> BoxFuture<'static, bool> + Send + Sync>;
pub type HibernateFn = Arc<dyn Fn(String) -> BoxFuture<'static, bool> + Send + Sync>;
pub type Flag = Arc<dyn Fn() -> bool + Send + Sync>;
pub type Hours = Arc<dyn Fn() -> i32 + Send + Sync>;
pub type ProviderText = Arc<dyn Fn(SessionProvider) -> String + Send + Sync>;
pub type Clock = Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>;
pub type Action = Arc<dyn Fn() + Send + Sync>;
pub type Candidates = Arc<dyn Fn() -> Vec<UpkeepCandidate> + Send + Sync>;

/// At most this many idle chat hosts are auto-hibernated sequentially on a single upkeep tick, so
/// catching up after a long absence stays gentle without taking hours.
const MAX_HIBERNATE_PER_TICK: usize = 5;

/// Everything the service reaches outside itself. `new` fills each with the real thing except
/// `refresh_environment`, which the owner supplies once the environment refresher is wired in.
pub struct UpkeepDeps {
    pub on_restart: RestartFn,
    pub on_hibernate: Option<HibernateFn>,
    pub on_touch_shown: Option<Arc<dyn Fn(&[String]) + Send + Sync>>,
    pub auto_restart_enabled: Flag,
    pub hibernate_idle_hours: Hours,
    pub get_candidates: Option<Candidates>,
    pub ledger: Option<AutoRestartLedger>,
    pub installed_version_of: ProviderText,
    pub env_target_of: ProviderText,
    pub versions_checked_at: Clock,
    pub refresh_versions: Action,
    pub codex_needs_update: Flag,
    pub ensure_codex_current: Arc<dyn Fn() -> BoxFuture<'static, bool> + Send + Sync>,
    pub refresh_environment: Action,
    pub utc_now: Clock,
}

impl UpkeepDeps {
    pub fn new(on_restart: RestartFn, auto_restart_enabled: Flag) -> Self {
        Self {
            on_restart,
            on_hibernate: None,
            on_touch_shown: None,
            auto_restart_enabled,
            hibernate_idle_hours: Arc::new(|| 0),
            get_candidates: None,
            ledger: None,
            installed_version_of: Arc::new(installed_versions::for_provider),
            env_target_of: Arc::new(env_target_for_current),
            versions_checked_at: Arc::new(installed_versions::checked_at),
            refresh_versions: Arc::new(installed_versions::refresh),
            codex_needs_update: Arc::new(codex_updater::needs_update_now),
            ensure_codex_current: Arc::new(|| Box::pin(codex_updater::ensure_current_async())),
            refresh_environment: Arc::new(|| {}),
            utc_now: Arc::new(Utc::now),
        }
    }
}

struct State {
    ledger: AutoRestartLedger,
    timer: Option<JoinHandle<()>>,
    restart_done: Option<Arc<AtomicBool>>,
    active_host_id: Option<String>,
    shown_host_ids: Vec<String>,
    desktop_focused: bool,
    disposed: bool,
    subscription: Option<u64>,
    failed_at: HashMap<String, DateTime<Utc>>,
}

struct Inner {
    on_restart: RestartFn,
    on_hibernate: Option<HibernateFn>,
    on_touch_shown: Option<Arc<dyn Fn(&[String]) + Send + Sync>>,
    auto_restart_enabled: Flag,
    hibernate_idle_hours: Hours,
    get_candidates: Option<Candidates>,
    installed_version_of: ProviderText,
    env_target_of: ProviderText,
    versions_checked_at: Clock,
    refresh_versions: Action,
    codex_needs_update: Flag,
    ensure_codex_current: Arc<dyn Fn() -> BoxFuture<'static, bool> + Send + Sync>,
    refresh_environment: Action,
    utc_now: Clock,
    state: Mutex<State>,
    versions_changed: Mutex<Vec<Action>>,
}

pub struct UpkeepService {
    inner: Arc<Inner>,
}

impl UpkeepService {
    pub fn new(deps: UpkeepDeps) -> Self {
        let ledger = deps.ledger.unwrap_or_else(|| AutoRestartLedger::new(auto_restart_ledger::default_path()));
        Self {
            inner: Arc::new(Inner {
                on_restart: deps.on_restart,
                on_hibernate: deps.on_hibernate,
                on_touch_shown: deps.on_touch_shown,
                auto_restart_enabled: deps.auto_restart_enabled,
                hibernate_idle_hours: deps.hibernate_idle_hours,
                get_candidates: deps.get_candidates,
                installed_version_of: deps.installed_version_of,
                env_target_of: deps.env_target_of,
                versions_checked_at: deps.versions_checked_at,
                refresh_versions: deps.refresh_versions,
                codex_needs_update: deps.codex_needs_update,
                ensure_codex_current: deps.ensure_codex_current,
                refresh_environment: deps.refresh_environment,
                utc_now: deps.utc_now,
                state: Mutex::new(State {
                    ledger,
                    timer: None,
                    restart_done: None,
                    active_host_id: None,
                    shown_host_ids: Vec::new(),
                    desktop_focused: false,
                    disposed: false,
                    subscription: None,
                    failed_at: HashMap::new(),
                }),
                versions_changed: Mutex::new(Vec::new()),
            }),
        }
    }

    /// Called off any thread when the installed CLI versions changed, so the owner can rescan.
    pub fn on_versions_changed(&self, handler: impl Fn() + Send + Sync + 'static) {
        self.inner.versions_changed.lock().unwrap_or_else(|e| e.into_inner()).push(Arc::new(handler));
    }

    /// The host whose tab is in front, and whether the desktop has the focus: that host is never
    /// restarted under the person looking at it.
    pub fn set_desktop_focus(&self, active_host_id: Option<&str>, focused: bool) {
        let mut s = self.inner.lock();
        s.active_host_id = active_host_id.map(str::to_string);
        s.desktop_focused = focused;
    }

    /// Every front tab currently visible across pinned columns / open flyout, protected from auto-hibernation.
    pub fn set_shown_hosts(&self, shown: &[String]) {
        let mut s = self.inner.lock();
        s.shown_host_ids = shown.to_vec();
    }

    /// Needs a tokio runtime: the tick is a task on it.
    pub fn start(&self) {
        {
            let mut s = self.inner.lock();
            if s.disposed || s.timer.is_some() {
                return;
            }
            let weak = Arc::downgrade(&self.inner);
            s.timer = Some(tokio::spawn(tick_loop(weak)));
            let weak = Arc::downgrade(&self.inner);
            s.subscription = Some(installed_versions::subscribe(move || {
                if let Some(inner) = weak.upgrade() {
                    inner.raise_versions_changed();
                }
            }));
        }
        (self.inner.refresh_versions)();
    }

    /// Restarts the first eligible host if no restart is already running. Every reason that host was
    /// behind on is recorded once the restart succeeds, so a CLI that still reports its old version
    /// cannot loop; one that does not complete records nothing and holds that host back for
    /// `RETRY_FAILED_AFTER`, so it cannot block the hosts behind it.
    pub fn run_check(&self, candidates: &[UpkeepCandidate]) -> BoxFuture<'static, ()> {
        Inner::run_check(&self.inner, candidates)
    }

    pub fn dispose(&self) {
        let (timer, subscription) = {
            let mut s = self.inner.lock();
            if s.disposed {
                return;
            }
            s.disposed = true;
            (s.timer.take(), s.subscription.take())
        };
        if let Some(t) = timer {
            t.abort();
        }
        if let Some(id) = subscription {
            installed_versions::unsubscribe(id);
        }
    }
}

impl Drop for UpkeepService {
    fn drop(&mut self) {
        self.dispose();
    }
}

async fn tick_loop(weak: Weak<Inner>) {
    let mut interval = tokio::time::interval_at(tokio::time::Instant::now() + TICK_INTERVAL, TICK_INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        interval.tick().await;
        let Some(inner) = weak.upgrade() else { return };
        if tokio::task::spawn_blocking(move || inner.tick()).await.is_err() {
            paths::log_perf("upkeep tick failed: panicked");
        }
    }
}

fn panic_text(payload: &(dyn std::any::Any + Send)) -> String {
    payload
        .downcast_ref::<&str>()
        .map(|s| s.to_string())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "panic".to_string())
}

impl Inner {
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn is_disposed(&self) -> bool {
        self.lock().disposed
    }

    fn raise_versions_changed(&self) {
        let handlers: Vec<Action> = self.versions_changed.lock().unwrap_or_else(|e| e.into_inner()).clone();
        for h in handlers {
            if let Err(p) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| h())) {
                paths::log_perf(&format!("upkeep VersionsChanged handler threw: {}", panic_text(p.as_ref())));
            }
        }
    }

    fn tick(self: Arc<Self>) {
        if self.is_disposed() {
            return;
        }
        let this = Arc::clone(&self);
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            (this.refresh_environment)();
            if let Some(touch) = &this.on_touch_shown {
                let shown: Vec<String> = {
                    let s = this.lock();
                    if s.desktop_focused {
                        let mut list = s.shown_host_ids.clone();
                        if let Some(a) = &s.active_host_id
                            && !list.iter().any(|h| h.eq_ignore_ascii_case(a))
                        {
                            list.push(a.clone());
                        }
                        list
                    } else {
                        Vec::new()
                    }
                };
                if !shown.is_empty() {
                    touch(&shown);
                }
            }
            if (this.utc_now)() - (this.versions_checked_at)() > span(VERSIONS_MAX_AGE) {
                (this.refresh_versions)();
                if (this.auto_restart_enabled)() && (this.codex_needs_update)() {
                    tokio::spawn((this.ensure_codex_current)());
                }
            }
            if let Some(get) = &this.get_candidates {
                let candidates = get();
                drop(Inner::run_check(&this, &candidates));
            }
        }));
        if let Err(p) = outcome {
            paths::log_perf(&format!("upkeep tick failed: {}", panic_text(p.as_ref())));
        }
    }

    fn run_check(self: &Arc<Self>, candidates: &[UpkeepCandidate]) -> BoxFuture<'static, ()> {
        let ready: BoxFuture<'static, ()> = Box::pin(async {});
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            paths::log_error("upkeep run_check called outside a tokio runtime");
            return ready;
        };
        let mut s = self.lock();
        if s.disposed || s.restart_done.as_ref().is_some_and(|d| !d.load(Ordering::Acquire)) {
            return ready;
        }
        let now = (self.utc_now)();
        // Hibernate stale idle chat hosts before auto-restarting them so an untouched host is
        // unloaded directly instead of wasting a fresh CLI spawn.
        if self.on_hibernate.is_some() {
            let hours = (self.hibernate_idle_hours)();
            let mut protected: Vec<String> = s.shown_host_ids.clone();
            if let Some(a) = &s.active_host_id
                && !protected.iter().any(|h| h.eq_ignore_ascii_case(a))
            {
                protected.push(a.clone());
            }
            let to_hibernate: Vec<String> = select_auto_hibernates_excluding(candidates, &protected, hours, now)
                .into_iter()
                .filter(|id| s.failed_at.get(id).is_none_or(|at| now - *at >= span(RETRY_FAILED_AFTER)))
                .take(MAX_HIBERNATE_PER_TICK)
                .collect();
            if !to_hibernate.is_empty() {
                paths::log_perf(&format!("auto-hibernate hosts={} ({}h idle)", to_hibernate.join(","), hours));
                let done = Arc::new(AtomicBool::new(false));
                s.restart_done = Some(Arc::clone(&done));
                drop(s);
                let join = handle.spawn(Arc::clone(self).hibernate_batch(to_hibernate, done));
                return Box::pin(async move {
                    let _ = join.await;
                });
            }
        }
        let decisions = select_auto_restarts(
            candidates,
            &Selection {
                ledger: &s.ledger,
                active_host_id: s.active_host_id.as_deref(),
                desktop_focused: s.desktop_focused,
                enabled: (self.auto_restart_enabled)(),
                installed_of: &*self.installed_version_of,
                env_target_of: &*self.env_target_of,
                now,
                idle_grace: span(IDLE_BEFORE_RESTART),
            },
        );
        let first = decisions
            .iter()
            .find(|d| s.failed_at.get(&d.host_id).is_none_or(|at| now - *at >= span(RETRY_FAILED_AFTER)))
            .map(|d| d.host_id.clone());
        let Some(first) = first else { return ready };
        let chosen: Vec<UpkeepDecision> = decisions.into_iter().filter(|d| d.host_id == first).collect();
        let reasons: Vec<String> = chosen.iter().map(|d| format!("{}={}", d.reason, d.ledger_target)).collect();
        paths::log_perf(&format!("auto-restart host={} session={} {}", chosen[0].host_id, chosen[0].session_id, reasons.join(" ")));
        let done = Arc::new(AtomicBool::new(false));
        s.restart_done = Some(Arc::clone(&done));
        drop(s);
        let join = handle.spawn(Arc::clone(self).restart(chosen, done));
        Box::pin(async move {
            let _ = join.await;
        })
    }

    async fn hibernate_batch(self: Arc<Self>, host_ids: Vec<String>, done: Arc<AtomicBool>) {
        let _done = DoneOnDrop(done);
        let Some(on_hibernate) = self.on_hibernate.clone() else { return };
        tokio::task::yield_now().await;
        for host_id in host_ids {
            if self.is_disposed() {
                return;
            }
            let ok = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| on_hibernate(host_id.clone()))) {
                Ok(fut) => match std::panic::AssertUnwindSafe(fut).catch_unwind().await {
                    Ok(ok) => ok,
                    Err(p) => {
                        paths::log_perf(&format!("upkeep auto-hibernate host={host_id} failed: {}", panic_text(p.as_ref())));
                        false
                    }
                },
                Err(p) => {
                    paths::log_perf(&format!("upkeep auto-hibernate host={host_id} failed: {}", panic_text(p.as_ref())));
                    false
                }
            };
            let mut s = self.lock();
            if ok {
                s.failed_at.remove(&host_id);
            } else {
                s.failed_at.insert(host_id.clone(), (self.utc_now)());
                paths::log_perf(&format!(
                    "auto-hibernate host={host_id} did not complete; retry after {}m",
                    RETRY_FAILED_AFTER.as_secs() / 60
                ));
            }
        }
    }

    async fn restart(self: Arc<Self>, chosen: Vec<UpkeepDecision>, done: Arc<AtomicBool>) {
        let _done = DoneOnDrop(done);
        tokio::task::yield_now().await;
        let decision = chosen[0].clone();
        let on_restart = Arc::clone(&self.on_restart);
        let ok = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| on_restart(decision.clone()))) {
            Ok(fut) => match std::panic::AssertUnwindSafe(fut).catch_unwind().await {
                Ok(ok) => ok,
                Err(p) => {
                    paths::log_perf(&format!("upkeep auto-restart host={} failed: {}", decision.host_id, panic_text(p.as_ref())));
                    false
                }
            },
            Err(p) => {
                paths::log_perf(&format!("upkeep auto-restart host={} failed: {}", decision.host_id, panic_text(p.as_ref())));
                false
            }
        };
        let mut s = self.lock();
        if ok {
            s.failed_at.remove(&decision.host_id);
            for d in &chosen {
                s.ledger.record(&d.session_id, &d.ledger_target, &d.ledger_kind);
            }
        } else {
            let now = (self.utc_now)();
            s.failed_at.insert(decision.host_id.clone(), now);
            paths::log_perf(&format!(
                "auto-restart host={} did not complete; retry after {}m",
                decision.host_id,
                RETRY_FAILED_AFTER.as_secs() / 60
            ));
        }
    }
}

/// Marks the restart finished however its task ends (returns, panics, or is cancelled), as a
/// faulted C# task still counts as completed: otherwise the gate would stay shut for good.
struct DoneOnDrop(Arc<AtomicBool>);

impl Drop for DoneOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

/// What `select_auto_restarts` judges against.
pub struct Selection<'a> {
    pub ledger: &'a AutoRestartLedger,
    pub active_host_id: Option<&'a str>,
    pub desktop_focused: bool,
    pub enabled: bool,
    pub installed_of: &'a (dyn Fn(SessionProvider) -> String + Send + Sync),
    pub env_target_of: &'a (dyn Fn(SessionProvider) -> String + Send + Sync),
    pub now: DateTime<Utc>,
    pub idle_grace: chrono::Duration,
}

/// The hosts to restart, in candidate order, one decision per thing each is behind on. Matches the
/// desktop's `RestartUpdatedIdleSessions`: only a `Completed` session idle past the grace, never an
/// exited or unrestartable host, never the active tab of a focused desktop, never a target already
/// in the ledger.
pub fn select_auto_restarts(candidates: &[UpkeepCandidate], s: &Selection<'_>) -> Vec<UpkeepDecision> {
    let mut result = Vec::new();
    if !s.enabled {
        return result;
    }
    for c in candidates {
        if c.has_exited || c.hibernated || !c.can_restart || c.session_id.is_empty() {
            continue;
        }
        if c.state != SessionState::Completed {
            continue;
        }
        if s.now - c.state_since < s.idle_grace {
            continue;
        }
        if s.desktop_focused && s.active_host_id == Some(c.host_id.as_str()) {
            continue;
        }
        let decision = |reason: &str, kind: &str, target: &str| UpkeepDecision {
            host_id: c.host_id.clone(),
            session_id: c.session_id.clone(),
            reason: reason.to_string(),
            ledger_kind: kind.to_string(),
            ledger_target: target.to_string(),
        };

        let installed = (s.installed_of)(c.provider);
        if installed_versions::compare(&c.running_version, &installed) && !s.ledger.done(&c.session_id, &installed, auto_restart_ledger::CLI) {
            result.push(decision(REASON_CLI, auto_restart_ledger::CLI, &installed));
        }

        if is_host_behind(c.host_protocol, c.chat_revision, c.is_chat) {
            let (kind, target) = host_target(c.host_protocol, c.is_chat);
            if !s.ledger.done(&c.session_id, &target, kind) {
                let reason = if kind == auto_restart_ledger::CHAT_HOST { REASON_CHAT } else { REASON_HOST };
                result.push(decision(reason, kind, &target));
            }
        }

        if c.env_behind {
            let kind = auto_restart_ledger::env_kind(c.provider);
            let target = (s.env_target_of)(c.provider);
            if !s.ledger.done(&c.session_id, &target, &kind) {
                result.push(decision(REASON_ENV, &kind, &target));
            }
        }
    }
    result
}

/// Idle chat hosts eligible for automatic hibernation: finished their turn, no active subagents or
/// scheduled work, provably resumable, not the active tab, and untouched (neither activity nor a
/// view) for at least `hibernate_idle_hours`.
pub fn select_auto_hibernates(
    candidates: &[UpkeepCandidate],
    active_host_id: Option<&str>,
    hibernate_idle_hours: i32,
    now: DateTime<Utc>,
) -> Vec<String> {
    let protected: Vec<String> = active_host_id.into_iter().map(str::to_string).collect();
    select_auto_hibernates_excluding(candidates, &protected, hibernate_idle_hours, now)
}

/// Like [`select_auto_hibernates`], protecting every visible tab in `protected_host_ids` (e.g.
/// split columns and open flyouts).
pub fn select_auto_hibernates_excluding(
    candidates: &[UpkeepCandidate],
    protected_host_ids: &[String],
    hibernate_idle_hours: i32,
    now: DateTime<Utc>,
) -> Vec<String> {
    if hibernate_idle_hours <= 0 {
        return Vec::new();
    }
    let threshold = chrono::Duration::hours(i64::from(hibernate_idle_hours.min(720)));
    let mut result = Vec::new();
    for c in candidates {
        if c.has_exited || c.hibernated || !c.is_chat || !c.can_hibernate || c.session_id.is_empty() {
            continue;
        }
        if c.state != SessionState::Completed || c.has_active_work {
            continue;
        }
        if protected_host_ids.iter().any(|a| a.eq_ignore_ascii_case(&c.host_id)) {
            continue;
        }
        let mut last_touched = c.read_at.map_or(c.state_since, |r| r.max(c.state_since));
        if let Some(w) = c.woken_at {
            last_touched = last_touched.max(w);
        }
        if now - last_touched < threshold {
            continue;
        }
        result.push(c.host_id.clone());
    }
    result
}

/// Same rule as `SessionsWindow.CanAutoResume`: only a session whose live conversation is provably
/// resumable is restarted unattended. The two disk checks belong to the scanners and are passed in.
pub fn can_auto_resume(
    provider: SessionProvider,
    session_id: &str,
    transcript_path: &str,
    is_chat: bool,
    agy_has_transcript: &dyn Fn(&str) -> bool,
    can_resume: &dyn Fn(&str, bool) -> bool,
) -> bool {
    if provider == SessionProvider::Agy { agy_has_transcript(session_id) } else { can_resume(transcript_path, is_chat) }
}

/// Same rule as `SessionRow.IsBehind`: a terminal by its protocol, a chat also by its chat revision.
pub fn is_host_behind(protocol: i32, chat_revision: i32, is_chat: bool) -> bool {
    protocol < sd_host::HostRecord::CURRENT_PROTOCOL || (is_chat && chat_revision < sd_host::chat_stream::REVISION)
}

/// Same strings as `SessionRow.UpkeepTarget`: the desktop and the daemon share `auto-restarts.json`.
pub fn host_target(protocol: i32, is_chat: bool) -> (&'static str, String) {
    if is_chat && protocol >= sd_host::HostRecord::CURRENT_PROTOCOL {
        (auto_restart_ledger::CHAT_HOST, format!("chat-host-{}", sd_host::chat_stream::REVISION))
    } else {
        (auto_restart_ledger::HOST_PROTOCOL, format!("host-protocol-{}", sd_host::HostRecord::CURRENT_PROTOCOL))
    }
}

/// `FreshEnvironment.RoutingVarFor`.
pub fn routing_var_for(provider: SessionProvider) -> &'static str {
    match provider {
        SessionProvider::Agy => "CLOUD_CODE_URL",
        SessionProvider::Claude => "ANTHROPIC_BASE_URL",
        SessionProvider::Codex => "OPENAI_BASE_URL",
        _ => "",
    }
}

/// Same string as `SessionRow.EnvTarget`.
pub fn env_target_for(provider: SessionProvider, read: &dyn Fn(&str) -> Option<String>) -> String {
    let name = routing_var_for(provider);
    let value = if name.is_empty() { String::new() } else { read(name).unwrap_or_default().trim().to_string() };
    if value.is_empty() { "env-none".to_string() } else { format!("env-{name}={value}") }
}

/// `env_target_for` against the current User-over-Machine registry.
pub fn env_target_for_current(provider: SessionProvider) -> String {
    env_target_for(provider, &gh_cli::registry_env_current)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    const INSTALLED: &str = "2.0.1";

    fn t0() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 10, 1, 12, 0, 0).unwrap()
    }

    struct C {
        host: &'static str,
        session: &'static str,
        state: SessionState,
        idle_for: chrono::Duration,
        version: &'static str,
        protocol: i32,
        chat_revision: i32,
        is_chat: bool,
        exited: bool,
        env_behind: bool,
        can_restart: bool,
    }

    impl Default for C {
        fn default() -> Self {
            Self {
                host: "h1",
                session: "s1",
                state: SessionState::Completed,
                idle_for: chrono::Duration::minutes(10),
                version: INSTALLED,
                protocol: sd_host::HostRecord::CURRENT_PROTOCOL,
                chat_revision: 0,
                is_chat: false,
                exited: false,
                env_behind: false,
                can_restart: true,
            }
        }
    }

    impl C {
        fn build(self) -> UpkeepCandidate {
            UpkeepCandidate {
                host_id: self.host.into(),
                session_id: self.session.into(),
                provider: SessionProvider::Claude,
                running_version: self.version.into(),
                host_protocol: self.protocol,
                chat_revision: self.chat_revision,
                is_chat: self.is_chat,
                has_exited: self.exited,
                hibernated: false,
                state: self.state,
                state_since: t0() - self.idle_for,
                read_at: None,
                woken_at: None,
                env_behind: self.env_behind,
                can_restart: self.can_restart,
                can_hibernate: self.is_chat && self.can_restart,
                has_active_work: false,
            }
        }
    }

    fn installed_of(p: SessionProvider) -> String {
        if p == SessionProvider::Claude { INSTALLED.to_string() } else { String::new() }
    }

    fn env_of(p: SessionProvider) -> String {
        format!("env-{}=http://127.0.0.1:8317", routing_var_for(p))
    }

    fn select(ledger: &AutoRestartLedger, candidates: &[UpkeepCandidate], active: Option<&str>, focused: bool, enabled: bool) -> Vec<UpkeepDecision> {
        select_auto_restarts(
            candidates,
            &Selection {
                ledger,
                active_host_id: active,
                desktop_focused: focused,
                enabled,
                installed_of: &installed_of,
                env_target_of: &env_of,
                now: t0(),
                idle_grace: span(IDLE_BEFORE_RESTART),
            },
        )
    }

    fn sel(ledger: &AutoRestartLedger, candidates: &[UpkeepCandidate]) -> Vec<UpkeepDecision> {
        select(ledger, candidates, None, false, true)
    }

    fn behind() -> UpkeepCandidate {
        C { version: "2.0.0", ..C::default() }.build()
    }

    fn ledger_in(dir: &tempfile::TempDir) -> AutoRestartLedger {
        AutoRestartLedger::new(dir.path().join("auto-restarts.json"))
    }

    #[test]
    fn upkeep_selects_nothing_when_auto_restart_is_off() {
        let dir = tempfile::tempdir().unwrap();
        assert!(select(&ledger_in(&dir), &[behind()], None, false, false).is_empty());
    }

    #[test]
    fn upkeep_picks_each_kind_of_behind_idle_host_with_the_desktops_ledger_targets() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = ledger_in(&dir);

        let cli = sel(&ledger, &[behind()]);
        assert_eq!(1, cli.len());
        assert_eq!(
            ("h1", "s1", REASON_CLI, auto_restart_ledger::CLI, INSTALLED),
            (cli[0].host_id.as_str(), cli[0].session_id.as_str(), cli[0].reason.as_str(), cli[0].ledger_kind.as_str(), cli[0].ledger_target.as_str())
        );

        let host = sel(&ledger, &[C { protocol: sd_host::HostRecord::CURRENT_PROTOCOL - 1, ..C::default() }.build()]);
        assert_eq!(1, host.len());
        assert_eq!(
            (REASON_HOST, auto_restart_ledger::HOST_PROTOCOL, format!("host-protocol-{}", sd_host::HostRecord::CURRENT_PROTOCOL)),
            (host[0].reason.as_str(), host[0].ledger_kind.as_str(), host[0].ledger_target.clone())
        );

        let chat = sel(&ledger, &[C { is_chat: true, chat_revision: sd_host::chat_stream::REVISION - 1, ..C::default() }.build()]);
        assert_eq!(1, chat.len());
        assert_eq!(
            (REASON_CHAT, auto_restart_ledger::CHAT_HOST, format!("chat-host-{}", sd_host::chat_stream::REVISION)),
            (chat[0].reason.as_str(), chat[0].ledger_kind.as_str(), chat[0].ledger_target.clone())
        );

        let env = sel(&ledger, &[C { env_behind: true, ..C::default() }.build()]);
        assert_eq!(1, env.len());
        assert_eq!(
            (REASON_ENV, auto_restart_ledger::env_kind(SessionProvider::Claude), "env-ANTHROPIC_BASE_URL=http://127.0.0.1:8317"),
            (env[0].reason.as_str(), env[0].ledger_kind.clone(), env[0].ledger_target.as_str())
        );

        assert!(sel(&ledger, &[C::default().build(), C { is_chat: true, chat_revision: sd_host::chat_stream::REVISION, ..C::default() }.build()]).is_empty());
    }

    #[test]
    fn upkeep_never_restarts_the_active_tab_of_a_focused_desktop() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = ledger_in(&dir);
        let candidates = [
            C { host: "h1", session: "s1", version: "2.0.0", ..C::default() }.build(),
            C { host: "h2", session: "s2", version: "2.0.0", ..C::default() }.build(),
        ];
        let hosts = |d: Vec<UpkeepDecision>| d.into_iter().map(|d| d.host_id).collect::<Vec<_>>();
        assert_eq!(vec!["h2"], hosts(select(&ledger, &candidates, Some("h1"), true, true)));
        assert_eq!(vec!["h1", "h2"], hosts(select(&ledger, &candidates, Some("h1"), false, true)));
    }

    #[test]
    fn upkeep_only_touches_sessions_that_finished_their_turn() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = ledger_in(&dir);
        for state in [SessionState::Working, SessionState::Awaiting, SessionState::Error, SessionState::Scheduled, SessionState::Idle] {
            assert!(sel(&ledger, &[C { state, version: "2.0.0", ..C::default() }.build()]).is_empty(), "{state:?}");
        }
    }

    #[test]
    fn upkeep_skips_hosts_inside_the_idle_grace_exited_or_not_restartable() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = ledger_in(&dir);
        assert!(sel(&ledger, &[C { version: "2.0.0", idle_for: chrono::Duration::seconds(90), ..C::default() }.build()]).is_empty());
        assert_eq!(1, sel(&ledger, &[C { version: "2.0.0", idle_for: span(IDLE_BEFORE_RESTART), ..C::default() }.build()]).len());
        assert!(sel(&ledger, &[C { version: "2.0.0", exited: true, ..C::default() }.build()]).is_empty());
        assert!(sel(&ledger, &[C { version: "2.0.0", can_restart: false, ..C::default() }.build()]).is_empty());
    }

    #[test]
    fn upkeep_respects_the_ledger_per_kind() {
        let dir = tempfile::tempdir().unwrap();
        let mut ledger = ledger_in(&dir);
        ledger.record("s1", INSTALLED, auto_restart_ledger::CLI);

        assert!(sel(&ledger, &[behind()]).is_empty());
        let host = sel(&ledger, &[C { version: "2.0.0", protocol: sd_host::HostRecord::CURRENT_PROTOCOL - 1, ..C::default() }.build()]);
        assert_eq!(1, host.len());
        assert_eq!(auto_restart_ledger::HOST_PROTOCOL, host[0].ledger_kind);
    }

    #[test]
    fn upkeep_targets_are_the_same_strings_the_desktop_records() {
        let p = sd_host::HostRecord::CURRENT_PROTOCOL;
        let r = sd_host::chat_stream::REVISION;
        let chat_target = ("chat", format!("chat-host-{r}"));
        let host_target_text = ("host", format!("host-protocol-{p}"));
        let rows = [
            (p, true, 0, chat_target.clone(), true),
            (p - 1, true, 0, host_target_text.clone(), true),
            (3, false, 0, host_target_text.clone(), true),
            (p, false, 0, host_target_text.clone(), false),
            (p, true, r, chat_target.clone(), false),
        ];
        for (protocol, is_chat, revision, target, is_behind) in rows {
            assert_eq!(target, host_target(protocol, is_chat), "{protocol} {is_chat}");
            assert_eq!(is_behind, is_host_behind(protocol, revision, is_chat), "{protocol} {is_chat} {revision}");
        }

        let set = |_: &str| Some("http://127.0.0.1:8317".to_string());
        let unset = |_: &str| None;
        assert_eq!("env-ANTHROPIC_BASE_URL=http://127.0.0.1:8317", env_target_for(SessionProvider::Claude, &set));
        assert_eq!("env-OPENAI_BASE_URL=http://127.0.0.1:8317", env_target_for(SessionProvider::Codex, &set));
        assert_eq!("env-CLOUD_CODE_URL=http://127.0.0.1:8317", env_target_for(SessionProvider::Agy, &set));
        assert_eq!("env-none", env_target_for(SessionProvider::OpenCode, &set));
        for p in [SessionProvider::Claude, SessionProvider::Codex, SessionProvider::Agy, SessionProvider::OpenCode] {
            assert_eq!("env-none", env_target_for(p, &unset));
        }
        assert_eq!("env-none", env_target_for(SessionProvider::Claude, &|_: &str| Some("   ".to_string())));
    }

    #[test]
    fn auto_resume_asks_agy_disk_for_agy_and_the_transcript_for_the_rest() {
        let agy = |id: &str| id == "agy-ok";
        let can = |path: &str, chat: bool| path == "t.jsonl" && chat;
        assert!(can_auto_resume(SessionProvider::Agy, "agy-ok", "", false, &agy, &can));
        assert!(!can_auto_resume(SessionProvider::Agy, "other", "t.jsonl", true, &agy, &can));
        assert!(can_auto_resume(SessionProvider::Claude, "x", "t.jsonl", true, &agy, &can));
        assert!(!can_auto_resume(SessionProvider::Codex, "agy-ok", "t.jsonl", false, &agy, &can));
    }

    #[test]
    fn can_auto_resume_checks_agy_disk_transcript_for_agy_and_installed_versions_ignores_agy() {
        let brain = tempfile::tempdir().unwrap();
        let uuid = "6f1c2d3e-4b5a-4c6d-8e7f-0123456789ab";
        let disk = sd_host::agy_disk::AgyDisk::new(Some(brain.path()));
        let has = |id: &str| disk.has_transcript(id);
        let never = |_: &str, _: bool| false;
        assert!(!disk.has_transcript(uuid));
        assert!(!can_auto_resume(SessionProvider::Agy, uuid, "", true, &has, &never));

        let logs = brain.path().join(uuid).join(".system_generated").join("logs");
        std::fs::create_dir_all(&logs).unwrap();
        std::fs::write(logs.join("transcript.jsonl"), "{}\n").unwrap();

        assert!(disk.has_transcript(uuid));
        assert!(can_auto_resume(SessionProvider::Agy, uuid, "", true, &has, &never));
        assert!(!can_auto_resume(SessionProvider::Agy, "not-a-uuid", "", true, &has, &never));
        assert_eq!("", installed_versions::for_provider(SessionProvider::Agy));
        assert_eq!("", installed_versions::for_provider(SessionProvider::OpenCode));
    }

    fn upkeep_with(dir: &tempfile::TempDir, on_restart: RestartFn, now: Clock) -> UpkeepService {
        let mut deps = UpkeepDeps::new(on_restart, Arc::new(|| true));
        deps.ledger = Some(ledger_in(dir));
        deps.installed_version_of = Arc::new(installed_of);
        deps.env_target_of = Arc::new(env_of);
        deps.refresh_versions = Arc::new(|| {});
        deps.codex_needs_update = Arc::new(|| false);
        deps.ensure_codex_current = Arc::new(|| Box::pin(async { true }));
        deps.refresh_environment = Arc::new(|| {});
        deps.versions_checked_at = Arc::new(t0);
        deps.utc_now = now;
        UpkeepService::new(deps)
    }

    async fn wait_until(cond: impl Fn() -> bool) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !cond() {
            assert!(tokio::time::Instant::now() < deadline, "condition not met in time");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[tokio::test]
    async fn upkeep_restarts_one_host_at_a_time_and_records_every_reason_once_it_succeeds() {
        let dir = tempfile::tempdir().unwrap();
        let restarts: Arc<Mutex<Vec<UpkeepDecision>>> = Arc::default();
        let (release, gate) = tokio::sync::watch::channel(false);
        let seen = Arc::clone(&restarts);
        let on_restart: RestartFn = Arc::new(move |d| {
            seen.lock().unwrap().push(d);
            let mut gate = gate.clone();
            Box::pin(async move {
                let _ = gate.wait_for(|released| *released).await;
                true
            })
        });
        let svc = upkeep_with(&dir, on_restart, Arc::new(t0));
        let candidates = [
            C { host: "h1", session: "s1", version: "2.0.0", env_behind: true, ..C::default() }.build(),
            C { host: "h2", session: "s2", version: "2.0.0", ..C::default() }.build(),
        ];

        let first = svc.run_check(&candidates);
        wait_until(|| restarts.lock().unwrap().len() == 1).await;
        svc.run_check(&candidates).await;

        {
            let r = restarts.lock().unwrap();
            assert_eq!(1, r.len());
            assert_eq!("h1", r[0].host_id);
        }
        assert!(!ledger_in(&dir).done("s1", INSTALLED, auto_restart_ledger::CLI));

        release.send(true).unwrap();
        first.await;
        let persisted = ledger_in(&dir);
        assert!(persisted.done("s1", INSTALLED, auto_restart_ledger::CLI));
        assert!(persisted.done("s1", &env_of(SessionProvider::Claude), &auto_restart_ledger::env_kind(SessionProvider::Claude)));
        assert!(!persisted.done("s2", INSTALLED, auto_restart_ledger::CLI));

        svc.run_check(&candidates).await;
        assert_eq!(vec!["h1", "h2"], restarts.lock().unwrap().iter().map(|d| d.host_id.clone()).collect::<Vec<_>>());
        svc.run_check(&candidates).await;
        assert_eq!(2, restarts.lock().unwrap().len());
    }

    #[tokio::test]
    async fn upkeep_a_restart_that_fails_records_nothing_and_backs_off_without_blocking_others() {
        let dir = tempfile::tempdir().unwrap();
        let now = Arc::new(Mutex::new(t0()));
        let restarts: Arc<Mutex<Vec<String>>> = Arc::default();
        let seen = Arc::clone(&restarts);
        let on_restart: RestartFn = Arc::new(move |d| {
            seen.lock().unwrap().push(d.host_id.clone());
            if d.host_id == "h1" {
                Box::pin(async { false })
            } else {
                panic!("spawn failed")
            }
        });
        let clock = Arc::clone(&now);
        let svc = upkeep_with(&dir, on_restart, Arc::new(move || *clock.lock().unwrap()));
        let candidates = [
            C { host: "h1", session: "s1", version: "2.0.0", ..C::default() }.build(),
            C { host: "h2", session: "s2", version: "2.0.0", ..C::default() }.build(),
        ];

        svc.run_check(&candidates).await;
        assert!(!ledger_in(&dir).done("s1", INSTALLED, auto_restart_ledger::CLI));

        svc.run_check(&candidates).await;
        assert!(!ledger_in(&dir).done("s2", INSTALLED, auto_restart_ledger::CLI));
        svc.run_check(&candidates).await;
        assert_eq!(vec!["h1", "h2"], *restarts.lock().unwrap());

        *now.lock().unwrap() = t0() + span(RETRY_FAILED_AFTER);
        svc.run_check(&candidates).await;
        assert_eq!(vec!["h1", "h2", "h1"], *restarts.lock().unwrap());
    }

    #[tokio::test]
    async fn upkeep_does_not_restart_the_active_focused_host_through_the_service() {
        let dir = tempfile::tempdir().unwrap();
        let restarts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = Arc::clone(&restarts);
        let on_restart: RestartFn = Arc::new(move |_| {
            count.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { true })
        });
        let svc = upkeep_with(&dir, on_restart, Arc::new(t0));
        let candidates = [C { host: "h1", session: "s1", version: "2.0.0", ..C::default() }.build()];

        svc.set_desktop_focus(Some("h1"), true);
        svc.run_check(&candidates).await;
        assert_eq!(0, restarts.load(Ordering::SeqCst));

        svc.set_desktop_focus(Some("h1"), false);
        svc.run_check(&candidates).await;
        assert_eq!(1, restarts.load(Ordering::SeqCst));
    }

    #[test]
    fn select_auto_hibernates_picks_only_idle_resumable_chats_past_threshold() {
        let mut eligible = C { host: "h-ok", session: "s-ok", is_chat: true, idle_for: chrono::Duration::hours(25), ..C::default() }.build();
        eligible.read_at = Some(t0() - chrono::Duration::hours(24));

        let mut viewed_recently = C { host: "h-viewed", session: "s-v", is_chat: true, idle_for: chrono::Duration::hours(48), ..C::default() }.build();
        viewed_recently.read_at = Some(t0() - chrono::Duration::hours(2));

        let mut woken_recently = C { host: "h-woken", session: "s-wk", is_chat: true, idle_for: chrono::Duration::hours(48), ..C::default() }.build();
        woken_recently.woken_at = Some(t0() - chrono::Duration::minutes(5));

        let too_fresh = C { host: "h-fresh", session: "s-f", is_chat: true, idle_for: chrono::Duration::hours(23), ..C::default() }.build();
        let terminal = C { host: "h-term", session: "s-t", is_chat: false, idle_for: chrono::Duration::hours(48), ..C::default() }.build();
        let busy = C { host: "h-busy", session: "s-b", is_chat: true, state: SessionState::Working, idle_for: chrono::Duration::hours(48), ..C::default() }.build();
        let active_tab = C { host: "h-active", session: "s-a", is_chat: true, idle_for: chrono::Duration::hours(48), ..C::default() }.build();
        let mut with_subagent = C { host: "h-work", session: "s-w", is_chat: true, idle_for: chrono::Duration::hours(48), ..C::default() }.build();
        with_subagent.has_active_work = true;
        let mut unresumable = C { host: "h-nores", session: "s-n", is_chat: true, idle_for: chrono::Duration::hours(48), ..C::default() }.build();
        unresumable.can_hibernate = false;
        let mut already_asleep = C { host: "h-sleep", session: "s-z", is_chat: true, idle_for: chrono::Duration::hours(48), ..C::default() }.build();
        already_asleep.hibernated = true;

        let all = [eligible, viewed_recently, woken_recently, too_fresh, terminal, busy, active_tab, with_subagent, unresumable, already_asleep];
        assert_eq!(select_auto_hibernates(&all, Some("h-active"), 24, t0()), vec!["h-ok"]);
        assert!(select_auto_hibernates(&all, None, 0, t0()).is_empty(), "0 disables auto-hibernation");

        let dir = tempfile::tempdir().unwrap();
        let ledger = ledger_in(&dir);
        let mut asleep_outdated = C { host: "h-sleep", session: "s-z", is_chat: true, version: "2.0.0", ..C::default() }.build();
        asleep_outdated.hibernated = true;
        assert!(select(&ledger, &[asleep_outdated], None, false, true).is_empty(), "hibernated hosts are never auto-restarted");
    }

    #[tokio::test]
    async fn upkeep_hibernates_idle_chats_before_restarting_and_backs_off_on_failure() {
        let dir = tempfile::tempdir().unwrap();
        let restarts = Arc::new(Mutex::new(Vec::<String>::new()));
        let hibernated = Arc::new(Mutex::new(Vec::<String>::new()));
        let (r_seen, h_seen) = (Arc::clone(&restarts), Arc::clone(&hibernated));
        let mut deps = UpkeepDeps::new(
            Arc::new(move |d| {
                r_seen.lock().unwrap().push(d.host_id);
                Box::pin(async { true })
            }),
            Arc::new(|| true),
        );
        deps.ledger = Some(ledger_in(&dir));
        deps.installed_version_of = Arc::new(installed_of);
        deps.env_target_of = Arc::new(env_of);
        deps.refresh_versions = Arc::new(|| {});
        deps.codex_needs_update = Arc::new(|| false);
        deps.ensure_codex_current = Arc::new(|| Box::pin(async { true }));
        deps.refresh_environment = Arc::new(|| {});
        deps.versions_checked_at = Arc::new(t0);
        deps.utc_now = Arc::new(t0);
        deps.hibernate_idle_hours = Arc::new(|| 24);
        deps.on_hibernate = Some(Arc::new(move |id| {
            h_seen.lock().unwrap().push(id.clone());
            Box::pin(async move { id != "h-fail" })
        }));
        let svc = UpkeepService::new(deps);
        let candidates = [
            C { host: "h-idle", session: "s1", is_chat: true, version: "2.0.0", idle_for: chrono::Duration::hours(30), ..C::default() }.build(),
            C { host: "h-fail", session: "s2", is_chat: true, idle_for: chrono::Duration::hours(30), ..C::default() }.build(),
        ];

        svc.run_check(&candidates).await;
        assert_eq!(*hibernated.lock().unwrap(), vec!["h-idle", "h-fail"]);
        assert!(restarts.lock().unwrap().is_empty(), "a host hibernated this tick is not also restarted");

        svc.run_check(&[candidates[1].clone()]).await;
        assert_eq!(*hibernated.lock().unwrap(), vec!["h-idle", "h-fail"], "a failed hibernate backs off");
    }
}
