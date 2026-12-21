//! Headless owner of the footer's account and plan-usage meters (`Daemon/UsageService.cs`): CPA mode
//! (the sanitized loopback dashboard every 20 s) or direct mode (the usage API every 15 min, the
//! config's cache when that fails, an immediate re-poll on an account switch), with the Codex plan
//! meters appended in both. Also home of [`SingleFlight`] (`SingleFlight.cs`).

use std::panic::AssertUnwindSafe;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use chrono::{DateTime, Utc};
use futures_util::FutureExt;
use sd_protocol::{UsageMeterDto, UsageSnapshot};
use tokio::runtime::Handle;
use tokio::task::JoinHandle;

use crate::account_scanner::{self, AccountInfo, UsageMeter, account_changed, age_text};
use crate::cpa_usage_api::{self, CpaUsageSnapshot};
use crate::credentials_watcher::CredentialsWatcher;
use crate::pr_source::json_time;
use crate::types::BoxFuture;
use crate::usage_api;

pub type Work = Arc<dyn Fn() -> BoxFuture<'static, ()> + Send + Sync>;

/// At most one run in flight and at most one queued behind it: requests arriving during a run
/// collapse into one re-run, which still starts after the last of them.
pub struct SingleFlight {
    work: Work,
    state: Mutex<(bool, bool)>,
    handle: Mutex<Option<Handle>>,
}

impl SingleFlight {
    pub fn new(work: Work) -> Arc<Self> {
        Arc::new(Self { work, state: Mutex::new((false, false)), handle: Mutex::new(Handle::try_current().ok()) })
    }

    /// The runtime a run requested from outside one is started on.
    pub fn bind(&self, handle: Handle) {
        *self.handle.lock().unwrap_or_else(|e| e.into_inner()) = Some(handle);
    }

    /// Requests a run. The gate is claimed and the run started now; the future completes when the
    /// run this call started finishes. A request that queued behind a running one completes at once.
    pub fn run(self: &Arc<Self>) -> BoxFuture<'static, ()> {
        {
            let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if s.0 {
                s.1 = true;
                return Box::pin(async {});
            }
            s.0 = true;
        }
        let handle = Handle::try_current().ok().or_else(|| self.handle.lock().unwrap_or_else(|e| e.into_inner()).clone());
        let Some(handle) = handle else {
            self.state.lock().unwrap_or_else(|e| e.into_inner()).0 = false;
            crate::paths::log_perf("single-flight run requested with no runtime");
            return Box::pin(async {});
        };
        let first = self.start_work();
        let me = self.clone();
        let task = handle.spawn(async move { me.run_loop(first).await });
        Box::pin(async move {
            let _ = task.await;
        })
    }

    fn start_work(&self) -> Option<BoxFuture<'static, ()>> {
        std::panic::catch_unwind(AssertUnwindSafe(|| (self.work)())).ok()
    }

    /// The first run's work was started by the caller, as a C# task starts hot: it has begun
    /// before `run` returns.
    async fn run_loop(self: Arc<Self>, mut started: Option<BoxFuture<'static, ()>>) {
        loop {
            if let Some(fut) = started.take() {
                let _ = AssertUnwindSafe(fut).catch_unwind().await;
            }
            let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if !s.1 {
                s.0 = false;
                return;
            }
            s.1 = false;
            drop(s);
            started = self.start_work();
        }
    }
}

pub const REPROJECT_INTERVAL: Duration = Duration::from_secs(5);

/// Two missed direct polls.
pub fn direct_stale_after() -> chrono::Duration {
    chrono::Duration::from_std(usage_api::POLL_INTERVAL).unwrap_or_default() * 5 / 2
}

pub type CodexMeters = Arc<dyn Fn() -> Vec<UsageMeterDto> + Send + Sync>;
pub type UsageHandler = Arc<dyn Fn(&UsageSnapshot) + Send + Sync>;

/// What the service reads and polls through; every piece can be replaced.
#[derive(Clone)]
pub struct UsageDeps {
    pub is_cpa_configured: Arc<dyn Fn() -> bool + Send + Sync>,
    pub fetch_cpa: Arc<dyn Fn() -> BoxFuture<'static, Option<CpaUsageSnapshot>> + Send + Sync>,
    pub fetch_api: Arc<dyn Fn() -> BoxFuture<'static, Option<Vec<UsageMeter>>> + Send + Sync>,
    pub read_account: Arc<dyn Fn() -> AccountInfo + Send + Sync>,
    /// The Codex plan meters, appended last (`CodexScanner.PlanMeters`).
    pub codex_meters: CodexMeters,
    pub utc_now: Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>,
    pub start_watcher: bool,
}

impl UsageDeps {
    pub fn new(codex_meters: CodexMeters) -> Self {
        Self {
            is_cpa_configured: Arc::new(cpa_usage_api::is_configured),
            fetch_cpa: Arc::new(|| Box::pin(cpa_usage_api::fetch())),
            fetch_api: Arc::new(|| Box::pin(usage_api::fetch())),
            read_account: Arc::new(account_scanner::read),
            codex_meters,
            utc_now: Arc::new(Utc::now),
            start_watcher: true,
        }
    }
}

#[derive(Default)]
struct State {
    disposed: bool,
    started: bool,
    live_meters: Option<Vec<UsageMeter>>,
    live_at: Option<DateTime<Utc>>,
    cpa: Option<CpaUsageSnapshot>,
    cpa_read_at: Option<DateTime<Utc>>,
    account_uuid: Option<String>,
    switches: i32,
    latest: UsageSnapshot,
    signature: String,
    tasks: Vec<JoinHandle<()>>,
    watcher: Option<CredentialsWatcher>,
}

struct Inner {
    deps: UsageDeps,
    poll: Arc<SingleFlight>,
    state: Mutex<State>,
    publish_gate: Mutex<()>,
    handlers: Mutex<Vec<UsageHandler>>,
}

pub struct UsageService {
    inner: Arc<Inner>,
}

impl UsageService {
    pub fn new(deps: UsageDeps) -> Self {
        let inner = Arc::new_cyclic(|weak: &Weak<Inner>| {
            let w = weak.clone();
            let work: Work = Arc::new(move || {
                let w = w.clone();
                Box::pin(async move {
                    if let Some(inner) = w.upgrade() {
                        inner.poll_once().await;
                    }
                })
            });
            Inner {
                deps,
                poll: SingleFlight::new(work),
                state: Mutex::new(State { latest: UsageSnapshot::default(), ..State::default() }),
                publish_gate: Mutex::new(()),
                handlers: Mutex::new(Vec::new()),
            }
        });
        Self { inner }
    }

    pub fn latest(&self) -> UsageSnapshot {
        self.inner.lock().latest.clone()
    }

    /// Raised when what the footer shows changes, outside every lock of the service.
    pub fn on_changed(&self, handler: impl Fn(&UsageSnapshot) + Send + Sync + 'static) {
        self.inner.handlers.lock().unwrap_or_else(|e| e.into_inner()).push(Arc::new(handler));
    }

    /// Starts the timers on the current tokio runtime, and the credentials watcher in direct mode.
    pub fn start(&self) {
        let inner = &self.inner;
        let cpa = (inner.deps.is_cpa_configured)();
        let interval = if cpa { cpa_usage_api::POLL_INTERVAL } else { usage_api::POLL_INTERVAL };
        let handle = Handle::current();
        inner.poll.bind(handle.clone());
        {
            let mut s = inner.lock();
            if s.disposed || s.started {
                return;
            }
            s.started = true;
            let weak = Arc::downgrade(inner);
            s.tasks.push(handle.spawn(every(interval, weak.clone(), |i| {
                drop(i.poll.run());
            })));
            s.tasks.push(handle.spawn(every(REPROJECT_INTERVAL, weak, |i| i.reproject())));
        }
        if !cpa && inner.deps.start_watcher {
            let watcher = CredentialsWatcher::new(&usage_api::credentials_file(), None);
            let weak = Arc::downgrade(inner);
            watcher.on_changed(move || {
                if let Some(i) = weak.upgrade() {
                    i.reproject();
                    drop(i.poll.run());
                }
            });
            watcher.start();
            let mut s = inner.lock();
            if s.disposed {
                return;
            }
            s.watcher = Some(watcher);
        }
        inner.reproject();
        drop(inner.poll.run());
    }

    /// With `force`, polls the selected source now (coalesced with a poll in flight); otherwise
    /// re-reads the account and re-projects what is in hand, which costs no network.
    pub fn refresh(&self, force: bool) -> BoxFuture<'static, ()> {
        if force {
            return self.inner.poll.run();
        }
        self.inner.reproject();
        Box::pin(async {})
    }

    pub fn dispose(&self) {
        let (tasks, watcher) = {
            let mut s = self.inner.lock();
            if s.disposed {
                return;
            }
            s.disposed = true;
            (std::mem::take(&mut s.tasks), s.watcher.take())
        };
        for t in tasks {
            t.abort();
        }
        drop(watcher);
    }
}

impl Drop for UsageService {
    fn drop(&mut self) {
        self.dispose();
    }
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

    fn is_disposed(&self) -> bool {
        self.lock().disposed
    }

    async fn poll_once(self: Arc<Self>) {
        if self.is_disposed() {
            return;
        }
        if (self.deps.is_cpa_configured)() {
            let cpa = (self.deps.fetch_cpa)().await;
            if let Some(cpa) = cpa {
                let now = (self.deps.utc_now)();
                let mut s = self.lock();
                s.cpa = Some(cpa);
                s.cpa_read_at = Some(now);
            }
            self.reproject();
            return;
        }

        let before = (self.deps.read_account)().account_uuid;
        let (switched, switches_before) = self.observe_account(&before);
        if switched {
            drop(self.poll.run());
        }
        let meters = (self.deps.fetch_api)().await;
        let after = (self.deps.read_account)().account_uuid;
        if self.observe_account(&after).0 {
            drop(self.poll.run());
        }
        let Some(meters) = meters.filter(|m| !m.is_empty()) else {
            self.reproject();
            return;
        };
        {
            let now = (self.deps.utc_now)();
            let mut s = self.lock();
            if account_changed(Some(&before), &after) || s.switches != switches_before {
                return;
            }
            s.live_meters = Some(meters);
            s.live_at = Some(now);
        }
        self.reproject();
    }

    /// Records the signed-in account; a transition drops the previous account's live numbers.
    fn observe_account(&self, uuid: &str) -> (bool, i32) {
        let mut s = self.lock();
        let switched = account_changed(s.account_uuid.as_deref(), uuid);
        s.account_uuid = Some(uuid.to_string());
        if switched {
            s.live_meters = None;
            s.live_at = None;
            s.switches += 1;
        }
        (switched, s.switches)
    }

    fn reproject(&self) {
        if self.is_disposed() {
            return;
        }
        let mut switched = false;
        {
            let _publish = self.publish_gate.lock().unwrap_or_else(|e| e.into_inner());
            let project = std::panic::catch_unwind(AssertUnwindSafe(|| {
                if (self.deps.is_cpa_configured)() { self.project_cpa() } else { self.project_direct(&mut switched) }
            }));
            let Ok(snapshot) = project else {
                crate::paths::log_perf("usage-service project failed");
                return;
            };
            let sig = signature(&snapshot);
            let changed = {
                let mut s = self.lock();
                let changed = sig != s.signature;
                s.signature = sig;
                s.latest = snapshot.clone();
                changed
            };
            if changed {
                let handlers: Vec<UsageHandler> = self.handlers.lock().unwrap_or_else(|e| e.into_inner()).clone();
                for h in handlers {
                    if std::panic::catch_unwind(AssertUnwindSafe(|| h(&snapshot))).is_err() {
                        crate::paths::log_perf("usage-service Changed handler panicked");
                    }
                }
            }
        }
        if switched {
            drop(self.poll.run());
        }
    }

    fn project_direct(&self, switched: &mut bool) -> UsageSnapshot {
        let acct = (self.deps.read_account)();
        *switched = self.observe_account(&acct.account_uuid).0;
        let (live, live_at) = {
            let s = self.lock();
            (s.live_meters.clone(), s.live_at)
        };
        let now = (self.deps.utc_now)();
        let is_live = live.is_some();
        let age = live_at.map(|t| now - t).unwrap_or_else(chrono::Duration::zero);
        let stale = is_live && age > direct_stale_after();
        let state = if stale {
            format!("\u{00b7} {} old", age_text(age))
        } else if !is_live {
            "\u{00b7} cached".to_string()
        } else {
            String::new()
        };
        let has_cache = acct.fetched_at.is_some() || !acct.meters.is_empty();
        let source = if is_live { "api" } else if has_cache { "cache" } else { "none" };
        let fetched_at = if is_live { live_at } else { acct.fetched_at };
        let chosen = live.unwrap_or_else(|| acct.meters.clone());
        UsageSnapshot {
            source: source.into(),
            email: acct.email,
            organization: acct.organization,
            account_uuid: acct.account_uuid,
            state_label: state,
            is_stale: stale,
            proxy_up: true,
            fetched_at_utc: fetched_at.map(json_time),
            meters: self.combine(&chosen, now),
        }
    }

    fn project_cpa(&self) -> UsageSnapshot {
        let (cpa, read_at) = {
            let mut s = self.lock();
            s.account_uuid = s.cpa.as_ref().map(|c| c.account_key.clone());
            (s.cpa.clone(), s.cpa_read_at)
        };
        let now = (self.deps.utc_now)();
        let Some(cpa) = cpa else {
            return UsageSnapshot {
                source: "cpa".into(),
                state_label: "\u{00b7} connecting".into(),
                meters: self.combine(&[], now),
                ..UsageSnapshot::default()
            };
        };
        let age = cpa.cache_age_at_read + read_at.map(|r| now - r).unwrap_or_else(chrono::Duration::zero);
        let stale = cpa.has_data && age > chrono::Duration::from_std(cpa_usage_api::STALE_AFTER).unwrap_or_default();
        let state = if !cpa.proxy_up {
            "\u{00b7} CPA offline".to_string()
        } else if !cpa.has_data {
            "\u{00b7} no usage".to_string()
        } else if stale {
            format!("\u{00b7} CPA \u{00b7} {} old", age_text(age))
        } else {
            "\u{00b7} CPA".to_string()
        };
        UsageSnapshot {
            source: "cpa".into(),
            email: cpa.email.clone(),
            organization: String::new(),
            account_uuid: cpa.account_key.clone(),
            state_label: state,
            is_stale: stale,
            proxy_up: cpa.proxy_up,
            fetched_at_utc: cpa.usage_fetched_at.map(json_time),
            meters: self.combine(&cpa.meters, now),
        }
    }

    /// Codex meters come last so the Claude meters keep their established positions.
    fn combine(&self, claude: &[UsageMeter], now: DateTime<Utc>) -> Vec<UsageMeterDto> {
        let mut combined: Vec<UsageMeterDto> = claude.iter().map(|m| m.to_dto(now)).collect();
        combined.extend((self.deps.codex_meters)());
        combined
    }
}

/// Everything the footer shows except tooltips, which embed the current time.
pub fn signature(s: &UsageSnapshot) -> String {
    let head = [
        s.source.clone(),
        s.email.clone(),
        s.organization.clone(),
        s.account_uuid.clone(),
        s.state_label.clone(),
        s.is_stale.to_string(),
        s.proxy_up.to_string(),
        s.fetched_at_utc.clone().unwrap_or_default(),
    ]
    .join("\u{1f}");
    let meters: Vec<String> = s
        .meters
        .iter()
        .map(|m| {
            format!(
                "{}:{}:{}:{}:{}:{}",
                m.label,
                m.percent,
                m.severity,
                m.resets_at_utc.as_deref().unwrap_or(""),
                m.note,
                m.read_at_utc.as_deref().unwrap_or("")
            )
        })
        .collect();
    format!("{head}\u{1e}{}", meters.join("|"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Local, TimeZone};
    use std::sync::atomic::{AtomicI32, Ordering};

    fn t0() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 18, 12, 0, 0).unwrap()
    }

    fn meter(label: &str, percent: i32, note: &str) -> UsageMeter {
        UsageMeter::new(label, percent, "normal", note)
    }

    type ApiFn = Arc<dyn Fn(i32, &UsageRig) -> Option<Vec<UsageMeter>> + Send + Sync>;

    #[derive(Clone)]
    struct UsageRig {
        now: Arc<Mutex<DateTime<Utc>>>,
        cpa: bool,
        cpa_reading: Option<CpaUsageSnapshot>,
        account: Arc<Mutex<AccountInfo>>,
        api: ApiFn,
        api_calls: Arc<AtomicI32>,
        codex: Arc<Mutex<Vec<UsageMeter>>>,
        events: Arc<Mutex<Vec<UsageSnapshot>>>,
    }

    impl UsageRig {
        fn new() -> Self {
            Self {
                now: Arc::new(Mutex::new(t0())),
                cpa: false,
                cpa_reading: None,
                account: Arc::new(Mutex::new(AccountInfo {
                    email: "a@example.com".into(),
                    organization: "Org".into(),
                    account_uuid: "u1".into(),
                    ..AccountInfo::default()
                })),
                api: Arc::new(|_, _| None),
                api_calls: Arc::new(AtomicI32::new(0)),
                codex: Arc::new(Mutex::new(vec![meter("Codex 5h", 10, "Codex plan")])),
                events: Arc::new(Mutex::new(Vec::new())),
            }
        }

        fn set_now(&self, t: DateTime<Utc>) {
            *self.now.lock().unwrap() = t;
        }

        fn build(&self) -> UsageService {
            let rig = self.clone();
            let cpa = self.cpa;
            let reading = self.cpa_reading.clone();
            let (r1, r2, r3, r4) = (rig.clone(), rig.clone(), rig.clone(), rig.clone());
            let deps = UsageDeps {
                is_cpa_configured: Arc::new(move || cpa),
                fetch_cpa: Arc::new(move || {
                    let r = reading.clone();
                    Box::pin(async move { r })
                }),
                fetch_api: Arc::new(move || {
                    let n = r1.api_calls.fetch_add(1, Ordering::SeqCst) + 1;
                    let result = (r1.api)(n, &r1);
                    Box::pin(async move { result })
                }),
                read_account: Arc::new(move || r2.account.lock().unwrap().clone()),
                codex_meters: Arc::new(move || {
                    let now = *r3.now.lock().unwrap();
                    r3.codex.lock().unwrap().iter().map(|m| m.to_dto(now)).collect()
                }),
                utc_now: Arc::new(move || *r4.now.lock().unwrap()),
                start_watcher: false,
            };
            let svc = UsageService::new(deps);
            let events = self.events.clone();
            svc.on_changed(move |s| events.lock().unwrap().push(s.clone()));
            svc
        }

        fn event_count(&self) -> usize {
            self.events.lock().unwrap().len()
        }
    }

    fn labels(s: &UsageSnapshot) -> Vec<(String, i32)> {
        s.meters.iter().map(|m| (m.label.clone(), m.percent)).collect()
    }

    fn pairs(v: &[(&str, i32)]) -> Vec<(String, i32)> {
        v.iter().map(|(l, p)| (l.to_string(), *p)).collect()
    }

    async fn within<F: std::future::Future>(f: F) -> F::Output {
        tokio::time::timeout(Duration::from_secs(10), f).await.expect("finished within 10 s")
    }

    #[tokio::test]
    async fn usage_cpa_mode_shows_the_selected_account_with_codex_meters_last_and_ages_to_stale() {
        let mut rig = UsageRig::new();
        rig.cpa = true;
        rig.cpa_reading = Some(CpaUsageSnapshot {
            account_key: "cpa:b@example.com".into(),
            email: "b@example.com".into(),
            proxy_up: true,
            has_data: true,
            meters: vec![meter("5h", 40, "CPA \u{00b7} selected Claude account")],
            ..CpaUsageSnapshot::default()
        });
        let svc = rig.build();
        within(svc.refresh(true)).await;

        let s = svc.latest();
        assert_eq!(
            ("cpa", "b@example.com", "cpa:b@example.com", "\u{00b7} CPA", false, true),
            (s.source.as_str(), s.email.as_str(), s.account_uuid.as_str(), s.state_label.as_str(), s.is_stale, s.proxy_up)
        );
        assert_eq!(pairs(&[("5h", 40), ("Codex 5h", 10)]), labels(&s));
        assert_eq!(None, s.meters[0].resets_at_utc);
        assert_eq!(None, s.meters[1].read_at_utc);
        assert_eq!(0, rig.api_calls.load(Ordering::SeqCst));

        rig.set_now(t0() + chrono::Duration::minutes(6));
        within(svc.refresh(false)).await;
        assert_eq!(("\u{00b7} CPA \u{00b7} 6m old", true), (svc.latest().state_label.as_str(), svc.latest().is_stale));
        assert_eq!(2, rig.event_count());
    }

    #[tokio::test]
    async fn usage_cpa_mode_before_a_reading_is_connecting_and_never_the_direct_login() {
        let mut rig = UsageRig::new();
        rig.cpa = true;
        let svc = rig.build();
        within(svc.refresh(true)).await;
        let s = svc.latest();
        assert_eq!(("cpa", "", "\u{00b7} connecting"), (s.source.as_str(), s.email.as_str(), s.state_label.as_str()));
        assert_eq!(vec!["Codex 5h".to_string()], s.meters.iter().map(|m| m.label.clone()).collect::<Vec<_>>());
    }

    #[tokio::test]
    async fn usage_direct_mode_prefers_the_api_and_appends_codex_meters() {
        let mut rig = UsageRig::new();
        rig.api = Arc::new(|_, _| Some(vec![meter("Week", 20, "")]));
        rig.account.lock().unwrap().meters = vec![meter("Week", 99, "")];
        let svc = rig.build();
        within(svc.refresh(true)).await;

        let s = svc.latest();
        assert_eq!(
            ("api", "a@example.com", "Org", "u1", "", false),
            (s.source.as_str(), s.email.as_str(), s.organization.as_str(), s.account_uuid.as_str(), s.state_label.as_str(), s.is_stale)
        );
        assert_eq!(Some(json_time(t0())), s.fetched_at_utc);
        assert_eq!(pairs(&[("Week", 20), ("Codex 5h", 10)]), labels(&s));

        rig.set_now(t0() + chrono::Duration::minutes(40));
        within(svc.refresh(false)).await;
        assert_eq!(("\u{00b7} 40m old", true), (svc.latest().state_label.as_str(), svc.latest().is_stale));
    }

    #[tokio::test]
    async fn usage_direct_mode_falls_back_to_the_config_cache_when_the_api_fails() {
        let cached_at = Local.with_ymd_and_hms(2026, 12, 18, 6, 30, 0).unwrap().with_timezone(&Utc);
        let rig = UsageRig::new();
        {
            let mut a = rig.account.lock().unwrap();
            a.meters = vec![meter("5h", 55, "")];
            a.fetched_at = Some(cached_at);
        }
        let svc = rig.build();
        within(svc.refresh(true)).await;

        let s = svc.latest();
        assert_eq!(("cache", "\u{00b7} cached", false), (s.source.as_str(), s.state_label.as_str(), s.is_stale));
        assert_eq!(Some(json_time(cached_at)), s.fetched_at_utc);
        assert_eq!(pairs(&[("5h", 55), ("Codex 5h", 10)]), labels(&s));
        assert_eq!(1, rig.api_calls.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn usage_an_account_switch_during_the_fetch_discards_that_response_and_polls_again() {
        let mut rig = UsageRig::new();
        rig.api = Arc::new(|call, rig| {
            if call == 1 {
                *rig.account.lock().unwrap() =
                    AccountInfo { email: "c@example.com".into(), account_uuid: "u2".into(), meters: vec![meter("5h", 3, "")], ..AccountInfo::default() };
                return Some(vec![meter("5h", 77, "")]);
            }
            Some(vec![meter("5h", 11, "")])
        });
        let svc = rig.build();
        within(svc.refresh(true)).await;

        assert_eq!(2, rig.api_calls.load(Ordering::SeqCst));
        let s = svc.latest();
        assert_eq!(("api", "c@example.com", "u2"), (s.source.as_str(), s.email.as_str(), s.account_uuid.as_str()));
        assert_eq!(pairs(&[("5h", 11), ("Codex 5h", 10)]), labels(&s));
        assert!(!rig.events.lock().unwrap().iter().any(|e| e.meters.iter().any(|m| m.percent == 77)));
    }

    #[tokio::test]
    async fn usage_an_unchanged_reading_does_not_raise_changed_again() {
        let mut rig = UsageRig::new();
        rig.api = Arc::new(|_, _| Some(vec![meter("5h", 30, "")]));
        let svc = rig.build();
        within(svc.refresh(true)).await;
        assert_eq!(1, rig.event_count());

        rig.set_now(t0() + chrono::Duration::minutes(1));
        within(svc.refresh(false)).await;
        *rig.codex.lock().unwrap() = vec![meter("Codex 5h", 10, "Codex plan")];
        within(svc.refresh(false)).await;

        assert_eq!(1, rig.event_count());
        assert_eq!(Some(json_time(t0())), svc.latest().fetched_at_utc);
    }

    #[tokio::test]
    async fn requests_during_a_run_collapse_into_one_rerun() {
        let (tx, rx) = tokio::sync::watch::channel(false);
        let runs = Arc::new(AtomicI32::new(0));
        let r = runs.clone();
        let flight = SingleFlight::new(Arc::new(move || {
            r.fetch_add(1, Ordering::SeqCst);
            let mut rx = rx.clone();
            Box::pin(async move {
                let _ = rx.wait_for(|open| *open).await;
            })
        }));
        let first = flight.run();
        for _ in 0..5 {
            within(flight.run()).await;
        }
        assert_eq!(1, runs.load(Ordering::SeqCst));
        tx.send(true).unwrap();
        within(first).await;
        assert_eq!(2, runs.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn sequential_requests_each_get_their_own_run() {
        let runs = Arc::new(AtomicI32::new(0));
        let r = runs.clone();
        let flight = SingleFlight::new(Arc::new(move || {
            r.fetch_add(1, Ordering::SeqCst);
            Box::pin(async {})
        }));
        for _ in 0..3 {
            within(flight.run()).await;
        }
        assert_eq!(3, runs.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn a_failing_run_does_not_wedge_the_gate() {
        let runs = Arc::new(AtomicI32::new(0));
        let r = runs.clone();
        let flight = SingleFlight::new(Arc::new(move || -> BoxFuture<'static, ()> {
            r.fetch_add(1, Ordering::SeqCst);
            panic!("poll blew up");
        }));
        within(flight.run()).await;
        within(flight.run()).await;
        assert_eq!(2, runs.load(Ordering::SeqCst));
    }
}
