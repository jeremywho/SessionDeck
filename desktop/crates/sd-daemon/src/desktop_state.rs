//! The daemon's one owner of the session list and the state around it: settings, the read ledger,
//! groups, the crash-recovery registry, and the rows the scan pairs with hosts
//! (`DesktopStateService.cs`). Builds the phone's catalog and the desktop's richer list from the
//! same rows, so both see one order and one answer to "is this unread".
//!
//! Scans run outside the state lock and one at a time; every mutation and projection runs inside
//! it. Listeners are called after the lock is released. Lock order: the save lock before the state
//! lock. Scanning, pairing and the host actions come in through `DesktopStateHooks`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, TryLockError, Weak};
use std::thread::JoinHandle;
use std::time::{Duration as StdDuration, Instant, SystemTime};

use chrono::{DateTime, Duration, Utc};
use notify::{EventKind, RecursiveMode, Watcher};
use serde_json::Value;

use sd_host::HostRecord;
use sd_host::title_marks;
use sd_protocol::{DeckLayout, DesktopSessionEntry, DesktopSessionsPayload, ExternalSessionEntry, ROW_ORDER_NAME, SessionGroup, Settings};

use crate::atomic_file;
use crate::phone_end_store;
use crate::phone_read_store::{self, PhoneReadStore};
use crate::read_ledger::{ReadLedger, from_ms, get_ci, ms};
use crate::session_catalog;
use crate::session_group;
use crate::session_registry::{self, SessionRegistry};
use crate::session_row::{self, CONTEXT_WINDOW, RowEnv, SessionRow, compare_rows};
use crate::settings_io;
use crate::types::{AgentView, CatalogEntry, ScanResult, SessionInfo, SessionProvider, SessionState};

pub const READ_LEDGER_KEEP: Duration = Duration::days(30);
pub const CTRL_LOGOFF_EVENT: u32 = 5;
pub const CTRL_SHUTDOWN_EVENT: u32 = 6;

/// What `SessionPipeline.Pair` makes of a scan: one pair per host, and the indexes in
/// `ScanResult::sessions` of the sessions a host claimed. The rest are sessions outside the deck.
#[derive(Clone, Debug, Default)]
pub struct Pairing {
    pub pairs: Vec<(HostRecord, SessionInfo)>,
    pub claimed: HashSet<usize>,
}

pub type ScanFn = Arc<dyn Fn(bool) -> ScanResult + Send + Sync>;
pub type PairFn = Arc<dyn Fn(&ScanResult) -> Pairing + Send + Sync>;
pub type DescendsFromFn = Arc<dyn Fn(u32, u32, &HashMap<u32, u32>) -> bool + Send + Sync>;
pub type SettledAtHook = Arc<dyn Fn(&str) -> Option<DateTime<Utc>> + Send + Sync>;
pub type SessionHook = Arc<dyn Fn(&str) + Send + Sync>;
pub type HostHook = Arc<dyn Fn(&HostRecord) + Send + Sync>;
pub type Listener = Arc<dyn Fn() + Send + Sync>;

/// What the service asks of the rest of the daemon. `scan` is `SessionPipeline.Scan(prune)` and
/// `pair` is `SessionPipeline.Pair`; the host hooks are `HostManager.Kill` / `HostManager.Forget`.
/// With a registry handed in, `settled_at` and `forget_session` default to that registry's.
#[derive(Clone)]
pub struct DesktopStateHooks {
    pub scan: ScanFn,
    pub pair: PairFn,
    pub descends_from: DescendsFromFn,
    pub utc_now: Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>,
    pub settled_at: Option<SettledAtHook>,
    pub forget_session: Option<SessionHook>,
    pub kill_host: Option<HostHook>,
    pub forget_host: Option<HostHook>,
    pub row_env: Option<Arc<RowEnv>>,
    pub log_error: Arc<dyn Fn(&str) + Send + Sync>,
}

impl DesktopStateHooks {
    pub fn new(scan: ScanFn, pair: PairFn) -> Self {
        Self {
            scan,
            pair,
            descends_from: Arc::new(descends_from),
            utc_now: Arc::new(Utc::now),
            settled_at: None,
            forget_session: None,
            kill_host: None,
            forget_host: None,
            row_env: None,
            log_error: Arc::new(crate::paths::log_error),
        }
    }
}

pub struct DesktopStateOptions {
    pub data_dir: PathBuf,
    /// Defaults to `settings.json` in `data_dir`.
    pub settings_path: Option<PathBuf>,
    /// `manageRegistry`: writes `active-sessions.json` through this registry. `None` for tests.
    pub registry: Option<Arc<SessionRegistry>>,
    /// Also writes desktop read marks to `phone-read.json`, which the WPF window still folds in.
    pub mirror_phone_read: bool,
    /// The gateway's own store, so the two write that file through one map.
    pub phone_read: Option<Arc<PhoneReadStore>>,
    /// False while the WPF window may still own `settings.json` and `active-sessions.json`.
    pub desktop_owned: bool,
}

impl DesktopStateOptions {
    pub fn new(data_dir: impl Into<PathBuf>) -> Self {
        Self { data_dir: data_dir.into(), settings_path: None, registry: None, mirror_phone_read: true, phone_read: None, desktop_owned: true }
    }
}

/// `SessionPipeline.DescendsFrom`: `pid` is `ancestor` or under it, within twelve hops.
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
            Some(&parent) => pid = parent,
            None => return false,
        }
    }
    false
}

/// Is this a session a human sits in front of, and could therefore want back after a reboot?
pub fn is_restorable(s: &SessionInfo) -> bool {
    match s.provider {
        SessionProvider::Codex => s.kind == "tui",
        SessionProvider::Agy => true,
        _ => s.kind == "interactive",
    }
}

/// `PrSessionView.StateToken`.
pub fn state_token(state: SessionState) -> &'static str {
    match state {
        SessionState::Working => "working",
        SessionState::Awaiting => "awaiting",
        SessionState::Error => "error",
        SessionState::Scheduled => "scheduled",
        _ => "idle",
    }
}

/// `PrSessionView.DescribeUnowned`.
pub fn describe_unowned(s: &SessionInfo) -> AgentView {
    let name = if s.provider == SessionProvider::Codex { format!("Codex {} {}", s.kind, s.short_id()) } else { s.display_name().to_string() };
    AgentView { name, provider: s.provider.to_string(), state: "working".into(), clickable: false }
}

/// Returns false so the default handling (and any other handler) still runs.
pub fn on_console_ctrl(ctrl_type: u32, freeze: &dyn Fn()) -> bool {
    if ctrl_type == CTRL_LOGOFF_EVENT || ctrl_type == CTRL_SHUTDOWN_EVENT {
        freeze();
    }
    false
}

/// Windows ends the CLI processes before it ends this one; a scan in between would save an empty
/// live set over the one a reboot needs.
pub fn freeze_for_shutdown(registry: &SessionRegistry) {
    registry.freeze();
}

type Stamp = Option<(SystemTime, u64)>;

fn stamp(path: &Path) -> Stamp {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    Some((meta.modified().ok()?, meta.len()))
}

#[derive(Clone)]
struct Succession {
    grouped_as: String,
    last_changed: Option<DateTime<Utc>>,
    sort_priority: Option<i32>,
}

struct Inner {
    settings: Settings,
    rows: Vec<SessionRow>,
    successors: HashMap<String, Succession>,
    /// Timestamps of recent hibernation wakes by new host id (resets the 24h idle-hibernation
    /// clock independently of `state_since`, preserving exact read/unread status).
    woken_at: HashMap<String, DateTime<Utc>>,
    phone_ends_done: HashSet<String>,
    chat_sessions: Vec<(String, String)>,
    external: Vec<SessionInfo>,
    inside_deck: Vec<bool>,
    unowned: Vec<SessionInfo>,
    settings_stamp: Stamp,
    mobile: Arc<Vec<CatalogEntry>>,
    desktop: Arc<DesktopSessionsPayload>,
    hosts_by_id: Arc<HashMap<String, HostRecord>>,
    signature: String,
    save_seq: u64,
}

#[derive(Default)]
struct SettledCache {
    stamp: Stamp,
    by_id: HashMap<String, i64>,
}

#[derive(Default)]
struct Listeners {
    changed: Vec<Listener>,
    settings_changed: Vec<Listener>,
    ownership_taken: Vec<Listener>,
    ownership_released: Vec<Listener>,
}

#[derive(Default)]
struct Background {
    watchers: Vec<notify::RecommendedWatcher>,
    debouncer: Option<Arc<RefreshDebouncer>>,
    poll: Option<JoinHandle<()>>,
    probe: Option<JoinHandle<()>>,
    ctrl_registered: bool,
}

#[derive(Default)]
struct StopSignal {
    stopped: Mutex<bool>,
    cv: Condvar,
}

impl StopSignal {
    /// Waits up to `every`; true once stopped.
    fn wait(&self, every: StdDuration) -> bool {
        let guard = lock(&self.stopped);
        if *guard {
            return true;
        }
        let (guard, _) = self.cv.wait_timeout_while(guard, every, |stopped| !*stopped).unwrap_or_else(|e| e.into_inner());
        *guard
    }

    fn stop(&self) {
        *lock(&self.stopped) = true;
        self.cv.notify_all();
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn same_id(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}

fn panic_text(p: &(dyn std::any::Any + Send)) -> String {
    p.downcast_ref::<&str>().map(|s| s.to_string()).or_else(|| p.downcast_ref::<String>().cloned()).unwrap_or_else(|| "panic".into())
}

fn join_bounded(handle: JoinHandle<()>, limit: StdDuration) {
    if handle.thread().id() == std::thread::current().id() {
        return;
    }
    let until = Instant::now() + limit;
    while !handle.is_finished() && Instant::now() < until {
        std::thread::sleep(StdDuration::from_millis(10));
    }
    if handle.is_finished() {
        let _ = handle.join();
    }
}

pub struct DesktopState {
    me: Weak<DesktopState>,
    settings_path: PathBuf,
    data_dir: PathBuf,
    hooks: DesktopStateHooks,
    registry: Option<Arc<SessionRegistry>>,
    mirror_phone_read: bool,
    phone_read: Option<Arc<PhoneReadStore>>,
    env: Arc<RowEnv>,

    gate: Mutex<Inner>,
    scan_gate: Mutex<()>,
    save_gate: Mutex<u64>,
    settled_cache: Mutex<SettledCache>,
    listeners: Mutex<Listeners>,
    background: Mutex<Background>,
    stop: Arc<StopSignal>,

    owned: AtomicBool,
    wanted: AtomicBool,
    disposed: AtomicBool,
}

impl DesktopState {
    pub fn new(options: DesktopStateOptions, mut hooks: DesktopStateHooks) -> Arc<Self> {
        let settings_path = options.settings_path.clone().unwrap_or_else(|| options.data_dir.join("settings.json"));
        if let Some(registry) = &options.registry {
            if hooks.settled_at.is_none() {
                let r = registry.clone();
                hooks.settled_at = Some(Arc::new(move |id: &str| r.settled_at(id)));
            }
            if hooks.forget_session.is_none() {
                let r = registry.clone();
                hooks.forget_session = Some(Arc::new(move |id: &str| r.forget(id)));
            }
        }

        // Load fills in new defaults and saves them, and sets aside a file that does not parse: both are writes.
        let (mut settings, settings_stamp) = if options.desktop_owned {
            (settings_io::load(&settings_path), None)
        } else {
            let s = stamp(&settings_path);
            (settings_io::peek(&settings_path), s)
        };
        let phone_marks = phone_read_store::read(&options.data_dir.join(phone_read_store::FILE_NAME));
        let merged = match settings.read_at.as_mut() {
            Some(read_at) if !phone_marks.is_empty() => ReadLedger::new(read_at).merge(&phone_marks),
            _ => false,
        };

        let env = hooks.row_env.clone().unwrap_or_else(RowEnv::shared_default);
        let state = Arc::new_cyclic(|me| DesktopState {
            me: me.clone(),
            settings_path,
            data_dir: options.data_dir,
            hooks,
            registry: options.registry,
            mirror_phone_read: options.mirror_phone_read,
            phone_read: options.phone_read,
            env,
            gate: Mutex::new(Inner {
                settings,
                rows: Vec::new(),
                successors: HashMap::new(),
                woken_at: HashMap::new(),
                phone_ends_done: HashSet::new(),
                chat_sessions: Vec::new(),
                external: Vec::new(),
                inside_deck: Vec::new(),
                unowned: Vec::new(),
                settings_stamp,
                mobile: Arc::new(Vec::new()),
                desktop: Arc::new(DesktopSessionsPayload::default()),
                hosts_by_id: Arc::new(HashMap::new()),
                signature: String::new(),
                save_seq: 0,
            }),
            scan_gate: Mutex::new(()),
            save_gate: Mutex::new(0),
            settled_cache: Mutex::new(SettledCache::default()),
            listeners: Mutex::new(Listeners::default()),
            background: Mutex::new(Background::default()),
            stop: Arc::new(StopSignal::default()),
            owned: AtomicBool::new(options.desktop_owned),
            wanted: AtomicBool::new(false),
            disposed: AtomicBool::new(false),
        });
        if merged {
            state.save_settings();
        }
        state
    }

    fn log_error(&self, text: &str) {
        (self.hooks.log_error)(text);
    }

    fn phone_read_path(&self) -> PathBuf {
        self.data_dir.join(phone_read_store::FILE_NAME)
    }

    fn phone_end_path(&self) -> PathBuf {
        self.data_dir.join(phone_end_store::FILE_NAME)
    }

    pub fn hosts_dir(&self) -> PathBuf {
        self.data_dir.join("hosts")
    }

    pub fn settings_path(&self) -> &Path {
        &self.settings_path
    }

    /// The store desktop marks are mirrored through when one was handed in. A `PhoneReadStore`
    /// rewrites the whole file from the map it holds, so two stores over one file erase each other's marks.
    pub fn phone_read(&self) -> Option<&Arc<PhoneReadStore>> {
        self.phone_read.as_ref()
    }

    // ---------------- listeners ----------------

    /// The mobile catalog or the desktop list differs from the last build.
    pub fn on_changed(&self, f: impl Fn() + Send + Sync + 'static) {
        lock(&self.listeners).changed.push(Arc::new(f));
    }

    /// A setting changed through `patch_settings`, `mutate_settings`, `update_groups` or a retake.
    pub fn on_settings_changed(&self, f: impl Fn() + Send + Sync + 'static) {
        lock(&self.listeners).settings_changed.push(Arc::new(f));
    }

    pub fn on_ownership_taken(&self, f: impl Fn() + Send + Sync + 'static) {
        lock(&self.listeners).ownership_taken.push(Arc::new(f));
    }

    pub fn on_ownership_released(&self, f: impl Fn() + Send + Sync + 'static) {
        lock(&self.listeners).ownership_released.push(Arc::new(f));
    }

    fn raise(&self, pick: fn(&Listeners) -> &Vec<Listener>, guarded: bool) {
        let list: Vec<Listener> = pick(&lock(&self.listeners)).clone();
        for f in list {
            if guarded {
                if let Err(p) = catch_unwind(AssertUnwindSafe(|| f())) {
                    self.log_error(&panic_text(&*p));
                }
            } else {
                f();
            }
        }
    }

    fn raise_changed(&self) {
        self.raise(|l| &l.changed, false);
    }

    fn raise_settings_changed(&self) {
        self.raise(|l| &l.settings_changed, false);
    }

    // ---------------- ownership ----------------

    /// Whether this service owns `settings.json`, `active-sessions.json` and the phone-end cleanup.
    /// Until a desktop client claims it, the WPF window may be running and writing those files, so
    /// this service only reads them.
    pub fn desktop_owned(&self) -> bool {
        self.owned.load(Ordering::SeqCst)
    }

    /// Become the single writer, starting from the settings and the registry on disk now. Returns
    /// false when already the owner.
    pub fn take_ownership(&self) -> bool {
        if self.desktop_owned() {
            return false;
        }
        let fresh = settings_io::load(&self.settings_path);
        let changed;
        {
            let mut g = lock(&self.gate);
            if self.desktop_owned() {
                return false;
            }
            g.settings = fresh;
            if let Some(registry) = &self.registry {
                registry.reload();
            }
            self.owned.store(true, Ordering::SeqCst);
            changed = self.project(&mut g);
        }
        self.raise(|l| &l.ownership_taken, true);
        self.raise_settings_changed();
        if changed {
            self.raise_changed();
        }
        true
    }

    /// Go back to reading. Once this returns, no settings save is in flight and none starts, and
    /// the next scan re-reads `settings.json`. Returns false when not the owner.
    pub fn release_ownership(&self) -> bool {
        if !self.desktop_owned() {
            return false;
        }
        {
            let mut saved = lock(&self.save_gate);
            let mut g = lock(&self.gate);
            if !self.desktop_owned() {
                return false;
            }
            self.owned.store(false, Ordering::SeqCst);
            g.settings_stamp = None;
            *saved = g.save_seq;
        }
        self.raise(|l| &l.ownership_released, true);
        true
    }

    /// Not owned: the settings as the window last saved them, or `None` when the file has not changed.
    fn reload_if_changed(&self) -> Option<Settings> {
        if self.desktop_owned() {
            return None;
        }
        let now = stamp(&self.settings_path);
        {
            let mut g = lock(&self.gate);
            if g.settings_stamp == now {
                return None;
            }
            g.settings_stamp = now;
        }
        Some(settings_io::peek(&self.settings_path))
    }

    /// Not owned: settled times as the window last wrote them, re-read when the file changes.
    fn settled_from_file(&self) -> HashMap<String, i64> {
        let path = self.data_dir.join(session_registry::FILE_NAME);
        let now = stamp(&path);
        let mut cache = lock(&self.settled_cache);
        if now != cache.stamp {
            cache.by_id = if now.is_none() { HashMap::new() } else { session_registry::read_settled(&path) };
            cache.stamp = now;
        }
        cache.by_id.clone()
    }

    // ---------------- reads ----------------

    /// For phones and the LAN: no port, no token.
    pub fn mobile_catalog(&self) -> Arc<Vec<CatalogEntry>> {
        lock(&self.gate).mobile.clone()
    }

    /// For the loopback desktop only: carries each host's port and token.
    pub fn desktop_sessions(&self) -> Arc<DesktopSessionsPayload> {
        lock(&self.gate).desktop.clone()
    }

    /// Keyed by the host id, lower-cased.
    pub fn hosts_by_id(&self) -> Arc<HashMap<String, HostRecord>> {
        lock(&self.gate).hosts_by_id.clone()
    }

    pub fn host_by_id(&self, host_id: &str) -> Option<HostRecord> {
        lock(&self.gate).hosts_by_id.get(&host_id.to_ascii_lowercase()).cloned()
    }

    /// A copy: the live instance is this service's alone to write.
    pub fn settings_snapshot(&self) -> Settings {
        lock(&self.gate).settings.clone()
    }

    // ---------------- scanning ----------------

    /// Scan, pair, and rebuild both lists. One scan runs at a time; a call that arrives while one
    /// runs returns at once and the running one scans again after it, so a burst costs two scans.
    pub fn rebuild(&self, prune: bool) {
        self.wanted.store(true, Ordering::SeqCst);
        loop {
            let guard = match self.scan_gate.try_lock() {
                Ok(g) => g,
                Err(TryLockError::Poisoned(e)) => e.into_inner(),
                Err(TryLockError::WouldBlock) => return,
            };
            while self.wanted.swap(false, Ordering::SeqCst) && !self.disposed.load(Ordering::SeqCst) {
                let scan = (self.hooks.scan)(prune && self.desktop_owned());
                self.apply(scan);
            }
            drop(guard);
            if !self.wanted.load(Ordering::SeqCst) || self.disposed.load(Ordering::SeqCst) {
                return;
            }
        }
    }

    fn safe_rebuild(&self) {
        if let Err(p) = catch_unwind(AssertUnwindSafe(|| self.rebuild(true))) {
            self.log_error(&format!("rebuild: {}", panic_text(&*p)));
        }
    }

    fn apply(&self, scan: ScanResult) {
        let pairing = (self.hooks.pair)(&scan);
        let external: Vec<SessionInfo> =
            scan.sessions.iter().enumerate().filter(|(i, _)| !pairing.claimed.contains(i)).map(|(_, s)| s.clone()).collect();
        let inside_deck = self.inside_deck(&external, &scan.hosts, &scan.parents);
        let phone_read = phone_read_store::read(&self.phone_read_path());
        let now = (self.hooks.utc_now)();
        let reloaded = self.reload_if_changed();
        let owned = self.desktop_owned();
        let settled_at: Option<SettledAtHook> = if owned || self.registry.is_none() {
            self.hooks.settled_at.clone()
        } else {
            let by_id = self.settled_from_file();
            Some(Arc::new(move |id: &str| {
                if id.is_empty() {
                    return None;
                }
                by_id.get(&id.to_lowercase()).copied().filter(|&at| at > 0).and_then(from_ms)
            }))
        };

        let mut save = false;
        let changed;
        let mut restorable: Vec<SessionInfo> = Vec::new();
        let mut settled: Vec<Option<DateTime<Utc>>> = Vec::new();
        let mut profile_of: Vec<String> = Vec::new();
        let mut kind_of: Vec<String> = Vec::new();
        let chats_before;
        let chats_now: Vec<(String, String)>;
        let hosts: Vec<HostRecord>;
        {
            let mut g = lock(&self.gate);
            if let Some(s) = reloaded
                && !self.desktop_owned()
            {
                g.settings = s;
            }
            let inner = &mut *g;
            let mut seen: HashSet<String> = HashSet::new();
            for (host, info) in pairing.pairs {
                seen.insert(host.id.to_ascii_lowercase());
                if let Some(row) = inner.rows.iter_mut().find(|r| same_id(r.id(), &host.id)) {
                    row.update(info, Some(&host));
                    continue;
                }
                let key = host.id.to_ascii_lowercase();
                let mut row = SessionRow::with_env(host, info, self.env.clone());
                if let Some(from) = inner.successors.remove(&key) {
                    row.inherit(&from.grouped_as, from.last_changed, from.sort_priority);
                } else if let Some(f) = &settled_at
                    && !row.live_session_id().is_empty()
                {
                    let id = row.live_session_id().to_string();
                    row.hold(f(&id));
                }
                inner.rows.push(row);
            }
            inner.rows.retain(|r| seen.contains(&r.id().to_ascii_lowercase()));
            inner.woken_at.retain(|id, _| seen.contains(id) || inner.successors.contains_key(id));
            inner.external = external;
            inner.inside_deck = inside_deck;
            inner.unowned = scan.unowned;

            if session_group::apply(&mut inner.settings.session_groups, inner.rows.iter_mut()) {
                save = true;
            }

            if inner.settings.read_at.is_none() && !inner.rows.is_empty() {
                let mut map = BTreeMap::new();
                {
                    let mut seed = ReadLedger::new(&mut map);
                    for row in &inner.rows {
                        seed.mark_read(row.live_session_id(), now);
                    }
                }
                inner.settings.read_at = Some(map);
                save = true;
            }
            if let Some(read_at) = inner.settings.read_at.as_mut() {
                let mut ledger = ReadLedger::new(read_at);
                if !phone_read.is_empty() && ledger.merge(&phone_read) {
                    save = true;
                }
                if ledger.prune(inner.rows.iter().map(|r| r.live_session_id()), now, READ_LEDGER_KEEP) > 0 {
                    save = true;
                }
            }

            for row in &inner.rows {
                let h = row.host();
                let info = row.info();
                if (h.has_exited() && !h.was_killed())
                    || h.agent_status == "ended"
                    || info.session_id.is_empty()
                    || !(h.is_chat() || is_restorable(info))
                {
                    continue;
                }
                restorable.push(info.clone());
                settled.push(
                    if matches!(row.state(), SessionState::Completed | SessionState::Idle | SessionState::Hibernated) {
                        row.last_changed()
                    } else {
                        None
                    },
                );
                profile_of.push(h.profile.clone());
                kind_of.push(h.kind.clone());
            }
            chats_now = inner
                .rows
                .iter()
                .filter(|r| r.host().is_chat() && !r.host().has_exited() && !r.host().hibernated)
                .map(|r| (r.id().to_string(), r.live_session_id().to_string()))
                .collect();
            chats_before = std::mem::replace(&mut inner.chat_sessions, chats_now.clone());
            hosts = inner.rows.iter().map(|r| r.host().clone()).collect();

            changed = self.project(&mut g);
        }

        if save {
            self.save_settings();
        }
        if owned {
            let mut again = false;
            {
                // Ownership can be released while the scan ran; release takes the save lock, so it waits for these writes.
                let _saving = lock(&self.save_gate);
                if self.desktop_owned() {
                    if let Some(registry) = &self.registry {
                        let index = |s: &SessionInfo| {
                            restorable
                                .iter()
                                .position(|r| std::ptr::eq(r, s))
                                .or_else(|| restorable.iter().position(|r| same_id(&r.session_id, &s.session_id)))
                        };
                        let settled_fn = |s: &SessionInfo| index(s).and_then(|i| settled[i]);
                        let profile_fn = |s: &SessionInfo| index(s).map(|i| profile_of[i].clone()).unwrap_or_default();
                        let kind_fn = |s: &SessionInfo| index(s).map(|i| kind_of[i].clone()).unwrap_or_default();
                        registry.record(&restorable, Some(&settled_fn), Some(&profile_fn), Some(&kind_fn));
                        for left in session_registry::left_behind(&chats_before, &chats_now) {
                            registry.forget(&left);
                        }
                    }
                    again = self.apply_phone_ends(&hosts);
                }
            }
            if again {
                self.wanted.store(true, Ordering::SeqCst);
            }
        }
        if changed {
            self.raise_changed();
        }
    }

    /// External sessions that run inside a deck host's process tree (a Codex exec under an AGY pane,
    /// a second CLI in a shell tab). Their nearest window is a deck window, so they are never focused
    /// or adopted as "elsewhere".
    fn inside_deck(&self, external: &[SessionInfo], hosts: &[HostRecord], parents: &HashMap<u32, u32>) -> Vec<bool> {
        let mut roots: Vec<u32> = hosts.iter().flat_map(|h| [h.host_pid, h.child_pid]).filter(|&p| p > 0).collect();
        roots.push(std::process::id());
        roots.sort_unstable();
        roots.dedup();
        external
            .iter()
            .map(|s| s.pid > 0 && roots.iter().any(|&root| (self.hooks.descends_from)(s.pid, root, parents)))
            .collect()
    }

    /// A session a phone ended is finished here as the window finishes it: forgotten so a reboot does
    /// not bring it back, its host ended again if it still runs, and its record removed once it has
    /// stopped. Returns whether a record was removed, which needs another scan to drop the row.
    fn apply_phone_ends(&self, hosts: &[HostRecord]) -> bool {
        let hooks = &self.hooks;
        if hooks.forget_session.is_none() && hooks.kill_host.is_none() && hooks.forget_host.is_none() {
            return false;
        }
        let ended = phone_end_store::read(&self.phone_end_path());
        if ended.is_empty() {
            return false;
        }
        let steps = {
            let g = lock(&self.gate);
            phone_end_store::plan(&ended, hosts.iter(), &g.phone_ends_done)
        };
        let mut removed = false;
        for step in steps {
            if let Some(f) = &hooks.forget_session {
                f(&step.session_id);
            }
            if step.kill
                && let Some(f) = &hooks.kill_host
            {
                f(&step.host);
            }
            if !step.remove {
                continue;
            }
            if let Some(f) = &hooks.forget_host {
                f(&step.host);
            }
            lock(&self.gate).phone_ends_done.insert(step.host.id.to_lowercase());
            removed = true;
        }
        removed
    }

    /// The row that replaces `old_host_id` (a restart) keeps its group and its place until it takes
    /// a turn, as the window's restart does. Returns false when there is no such row.
    pub fn register_successor(&self, old_host_id: &str, new_host_id: &str) -> bool {
        let mut g = lock(&self.gate);
        let Some(row) = g.rows.iter().find(|r| same_id(r.id(), old_host_id)) else {
            return false;
        };
        let waking = row.state() == SessionState::Hibernated;
        // Keep `last_changed` so waking a previously-read session never falsely marks it Unread,
        // drop the Hibernated sort band, and track `woken_at` separately so upkeep gives it a
        // fresh idle-hibernation window.
        let succession = Succession {
            grouped_as: row.grouped_as.clone(),
            last_changed: row.last_changed(),
            sort_priority: if waking { None } else { Some(row.sort_priority()) },
        };
        let key = new_host_id.to_ascii_lowercase();
        g.successors.insert(key.clone(), succession);
        if waking {
            g.woken_at.insert(key, (self.hooks.utc_now)());
        }
        true
    }

    pub fn woken_at(&self, host_id: &str) -> Option<DateTime<Utc>> {
        lock(&self.gate).woken_at.get(&host_id.to_ascii_lowercase()).copied()
    }

    /// A deck host's record, its scanned session, and the conversation it runs now (which follows
    /// `/resume`; the record's id does not).
    pub fn host_detail(&self, host_id: &str) -> Option<(HostRecord, SessionInfo, String)> {
        let g = lock(&self.gate);
        g.rows
            .iter()
            .find(|r| same_id(r.id(), host_id))
            .map(|r| (r.host().clone(), r.info().clone(), r.live_session_id().to_string()))
    }

    /// A live session outside the deck by id, as the last scan found it. Never a deck host's session
    /// and never one running inside a deck host's process tree, so its process id is safe to kill or
    /// to look up a window for.
    pub fn external_session(&self, session_id: &str) -> Option<SessionInfo> {
        if session_id.is_empty() {
            return None;
        }
        let g = lock(&self.gate);
        g.external
            .iter()
            .zip(g.inside_deck.iter())
            .find(|(s, inside)| !**inside && s.pid > 0 && same_id(&s.session_id, session_id))
            .map(|(s, _)| s.clone())
    }

    /// Every session the pull requests board may attribute work to: deck rows, sessions elsewhere,
    /// and headless threads no session claimed.
    pub fn pr_sessions(&self) -> Vec<SessionInfo> {
        let g = lock(&self.gate);
        g.rows.iter().map(|r| r.info().clone()).chain(g.external.iter().cloned()).chain(g.unowned.iter().cloned()).collect()
    }

    /// How the pull requests board names a session, as the window's `DescribeSession` does.
    pub fn describe_session(&self, session_id: &str) -> Option<AgentView> {
        let g = lock(&self.gate);
        if let Some(row) = g.rows.iter().find(|r| same_id(r.live_session_id(), session_id)) {
            return Some(AgentView {
                name: row.name(),
                provider: row.info().provider.to_string(),
                state: state_token(row.state()).into(),
                clickable: true,
            });
        }
        if let Some(external) = g.external.iter().find(|s| same_id(&s.session_id, session_id)) {
            let state = if external.api_error { SessionState::Error } else { SessionState::from_status(&external.status) };
            return Some(AgentView {
                name: external.display_name().to_string(),
                provider: external.provider.to_string(),
                state: state_token(state).into(),
                clickable: true,
            });
        }
        g.unowned.iter().find(|s| same_id(&s.session_id, session_id)).map(describe_unowned)
    }

    // ---------------- projection ----------------

    /// Rebuild both lists from the rows as they are. Call under the state lock. Returns whether
    /// either differs from the last.
    fn project(&self, g: &mut Inner) -> bool {
        let inner = &mut *g;
        for row in inner.rows.iter_mut() {
            let at = read_at_ms(&inner.settings, row);
            row.set_read_at(if at > 0 { from_ms(at) } else { None });
        }
        let by_name = inner.settings.row_order == ROW_ORDER_NAME;
        let mut ordered: Vec<&SessionRow> = inner.rows.iter().collect();
        ordered.sort_by(|a, b| compare_rows(a, b, by_name));

        let mobile: Vec<CatalogEntry> = ordered.iter().map(|r| session_catalog::entry(r, read_at_ms(&inner.settings, r))).collect();
        let sessions: Vec<DesktopSessionEntry> = ordered.iter().map(|r| desktop_entry(r, read_at_ms(&inner.settings, r))).collect();
        let external: Vec<ExternalSessionEntry> = inner.external.iter().map(external_entry).collect();
        let external_count = inner.external.iter().filter(|s| s.kind != "companion").count() as i32;
        let desktop = DesktopSessionsPayload { sessions, external, external_count };
        let hosts_by_id: HashMap<String, HostRecord> = ordered.iter().map(|r| (r.id().to_ascii_lowercase(), r.host().clone())).collect();

        let signature =
            format!("{}\n{}", session_catalog::to_json(&mobile), serde_json::to_string(&desktop).unwrap_or_default());
        inner.mobile = Arc::new(mobile);
        inner.desktop = Arc::new(desktop);
        inner.hosts_by_id = Arc::new(hosts_by_id);
        if signature == inner.signature {
            return false;
        }
        inner.signature = signature;
        true
    }

    // ---------------- read ledger ----------------

    /// Records that a live tab was viewed in the focused desktop window, advancing `read_at` at most
    /// once per 15 minutes so browsing tabs resets their idle-hibernation clock without thrashing disk.
    pub fn touch_viewed(&self, host_id: &str, now_utc: Option<DateTime<Utc>>) -> bool {
        if host_id.is_empty() {
            return false;
        }
        let now = now_utc.unwrap_or_else(|| (self.hooks.utc_now)());
        const THROTTLE_MS: i64 = 15 * 60 * 1000;
        let session_id = {
            let g = lock(&self.gate);
            let Some(row) = g.rows.iter().find(|r| same_id(r.id(), host_id)) else {
                return false;
            };
            if row.host().hibernated || row.host().has_exited() {
                return false;
            }
            let sid = row.live_session_id().to_string();
            if sid.is_empty() {
                return false;
            }
            let prev = g.settings.read_at.as_ref().and_then(|m| get_ci(m, &sid)).copied().unwrap_or(0);
            if ms(now) - prev < THROTTLE_MS {
                return false;
            }
            sid
        };
        self.mark_read(&session_id, Some(now))
    }

    /// The session is being looked at now. Returns whether its mark moved forward.
    pub fn mark_read(&self, session_id: &str, now_utc: Option<DateTime<Utc>>) -> bool {
        if session_id.is_empty() {
            return false;
        }
        let now = now_utc.unwrap_or_else(|| (self.hooks.utc_now)());
        let changed;
        {
            let mut g = lock(&self.gate);
            // Before the first scan seeds the ledger there is nothing to mark against; the seed marks everything read.
            let Some(read_at) = g.settings.read_at.as_mut() else {
                return false;
            };
            if !ReadLedger::new(read_at).mark_read(session_id, now) {
                return false;
            }
            changed = self.project(&mut g);
        }
        self.mirror_to_phone(&[session_id.to_string()], now);
        self.save_settings();
        if changed {
            self.raise_changed();
        }
        true
    }

    /// Every live session that finished a turn out of sight is read now. Returns how many were unread.
    pub fn mark_all_read(&self, now_utc: Option<DateTime<Utc>>) -> usize {
        let now = now_utc.unwrap_or_else(|| (self.hooks.utc_now)());
        let mut marked: Vec<String> = Vec::new();
        let changed;
        {
            let mut g = lock(&self.gate);
            let inner = &mut *g;
            let Some(read_at) = inner.settings.read_at.as_mut() else {
                return 0;
            };
            let mut ledger = ReadLedger::new(read_at);
            for row in &inner.rows {
                if row.is_unread() && ledger.mark_read(row.live_session_id(), now) {
                    marked.push(row.live_session_id().to_string());
                }
            }
            if marked.is_empty() {
                return 0;
            }
            changed = self.project(&mut g);
        }
        self.mirror_to_phone(&marked, now);
        self.save_settings();
        if changed {
            self.raise_changed();
        }
        marked.len()
    }

    fn mirror_to_phone(&self, session_ids: &[String], now: DateTime<Utc>) {
        if !self.mirror_phone_read {
            return;
        }
        // Without the gateway's store, one is opened per write so it starts from the file as it is now.
        let opened;
        let store = match &self.phone_read {
            Some(s) => s.as_ref(),
            None => {
                opened = PhoneReadStore::new(self.phone_read_path());
                &opened
            }
        };
        for id in session_ids {
            store.mark(id, now);
        }
    }

    // ---------------- settings ----------------

    /// Replace the groups (order, names, members, collapsed). Returns the groups as saved, or why
    /// they were refused: a group has no name, or two share one (rows find their group by name).
    pub fn update_groups(&self, groups: &[SessionGroup]) -> Result<Vec<SessionGroup>, String> {
        let copy = session_group::normalize(groups)?;
        let changed;
        let saved;
        {
            let mut g = lock(&self.gate);
            let inner = &mut *g;
            inner.settings.session_groups = copy;
            session_group::apply(&mut inner.settings.session_groups, inner.rows.iter_mut());
            changed = self.project(&mut g);
            saved = g.settings.session_groups.clone();
        }
        self.save_settings();
        self.raise_settings_changed();
        if changed {
            self.raise_changed();
        }
        Ok(saved)
    }

    pub fn update_layout(&self, layout: &DeckLayout) {
        lock(&self.gate).settings.deck = layout.clone();
        self.save_settings();
    }

    /// Apply a partial update and save it. Returns the settings now (a copy), and whether the
    /// gateway's settings changed, which needs its listener or relay restarted. A malformed patch
    /// changes nothing.
    pub fn patch_settings(&self, patch: &Value) -> Result<(Settings, bool), String> {
        let gateway_changed;
        let changed;
        let result;
        {
            let mut g = lock(&self.gate);
            let (updated, gw) = settings_io::apply_patch(&g.settings, patch)?;
            gateway_changed = gw;
            g.settings = updated;
            changed = self.project(&mut g);
            result = g.settings.clone();
        }
        self.save_settings();
        self.raise_settings_changed();
        if changed {
            self.raise_changed();
        }
        Ok((result, gateway_changed))
    }

    /// For the daemon's other services (PR sections, remembered folders): edit the live settings
    /// under the lock, then save.
    pub fn mutate_settings(&self, edit: impl FnOnce(&mut Settings)) {
        let changed;
        {
            let mut g = lock(&self.gate);
            edit(&mut g.settings);
            changed = self.project(&mut g);
        }
        self.save_settings();
        self.raise_settings_changed();
        if changed {
            self.raise_changed();
        }
    }

    /// The text is taken under the state lock and written outside it; a sequence number keeps a slow
    /// write from replacing a newer one.
    fn save_settings(&self) {
        if !self.desktop_owned() {
            return;
        }
        let (json, seq) = {
            let mut g = lock(&self.gate);
            g.save_seq += 1;
            (settings_io::to_disk_json(&g.settings), g.save_seq)
        };
        let mut saved = lock(&self.save_gate);
        if !self.desktop_owned() || seq <= *saved {
            return;
        }
        if !atomic_file::write(&self.settings_path, &json) {
            self.log_error(&format!("settings: could not write {}", self.settings_path.display()));
        }
        *saved = seq;
    }

    // ---------------- shutdown freeze ----------------

    /// Freeze the registry on logoff and shutdown. Returns whether the handler was registered.
    pub fn register_shutdown_handler(&self) -> bool {
        *lock(&SHUTDOWN_REGISTRY) = self.registry.clone();
        let ok = set_console_ctrl_handler(true);
        if ok {
            lock(&self.background).ctrl_registered = true;
        }
        ok
    }

    // ---------------- watchers and background work ----------------

    /// Rebuild soon after a CLI's session record or a host record changes, through the debounce.
    /// `hosts_dir` defaults to `hosts` in the data folder; `wrapper_session_dirs` are the `sessions`
    /// folders of the Claude wrapper profiles.
    pub fn start_watchers(&self, claude_sessions_dir: Option<PathBuf>, hosts_dir: Option<PathBuf>, wrapper_session_dirs: &[PathBuf]) {
        if !lock(&self.background).watchers.is_empty() {
            return;
        }
        self.ensure_debouncer();
        let claude = claude_sessions_dir.unwrap_or_else(|| crate::paths::user_home().join(".claude").join("sessions"));
        let hosts = hosts_dir.unwrap_or_else(|| self.hosts_dir());
        if let Err(e) = std::fs::create_dir_all(&hosts) {
            self.log_error(&format!("watchers: {e}"));
        }
        let mut dirs: Vec<PathBuf> = Vec::new();
        for dir in [claude, hosts].into_iter().chain(wrapper_session_dirs.iter().cloned()) {
            let text = dir.to_string_lossy().to_lowercase();
            if !dirs.iter().any(|d| d.to_string_lossy().to_lowercase() == text) {
                dirs.push(dir);
            }
        }
        for dir in dirs {
            if !dir.is_dir() {
                continue;
            }
            let me = self.me.clone();
            let watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
                if let Ok(event) = res
                    && is_record_event(&event)
                    && let Some(state) = me.upgrade()
                {
                    state.debounced_refresh();
                }
            });
            match watcher {
                Ok(mut w) => match w.watch(&dir, RecursiveMode::NonRecursive) {
                    Ok(()) => lock(&self.background).watchers.push(w),
                    Err(e) => self.log_error(&format!("watchers: {}: {e}", dir.display())),
                },
                Err(e) => self.log_error(&format!("watchers: {e}")),
            }
        }
    }

    fn ensure_debouncer(&self) -> Arc<RefreshDebouncer> {
        let mut bg = lock(&self.background);
        bg.debouncer
            .get_or_insert_with(|| {
                let me = self.me.clone();
                Arc::new(RefreshDebouncer::new(
                    Arc::new(move || {
                        if let Some(state) = me.upgrade() {
                            state.safe_rebuild();
                        }
                    }),
                    None,
                ))
            })
            .clone()
    }

    /// Ask for a rebuild through the watchers' debounce.
    pub fn debounced_refresh(&self) {
        if self.disposed.load(Ordering::SeqCst) {
            return;
        }
        self.ensure_debouncer().kick();
    }

    /// The steady rebuild the watchers cannot replace: subagents, transcripts and Codex rollouts
    /// change with no session record written.
    pub fn start_polling(&self, interval: Option<StdDuration>) {
        let mut bg = lock(&self.background);
        if bg.poll.is_some() {
            return;
        }
        let every = interval.unwrap_or(StdDuration::from_secs(5));
        let me = self.me.clone();
        let stop = self.stop.clone();
        bg.poll = std::thread::Builder::new()
            .name("desktop-poll".into())
            .spawn(move || {
                while !stop.wait(every) {
                    match me.upgrade() {
                        Some(state) => state.safe_rebuild(),
                        None => return,
                    }
                }
            })
            .ok();
    }

    /// Keep the Codex rollout-to-process map current on a thread of its own (`CodexScanner.Probe`):
    /// each Restart Manager query takes about 50 ms, too slow for a scan.
    pub fn start_codex_probe(&self, interval: Option<StdDuration>, probe: Arc<dyn Fn() + Send + Sync>) {
        let mut bg = lock(&self.background);
        if bg.probe.is_some() {
            return;
        }
        let every = interval.unwrap_or(StdDuration::from_secs(5));
        let stop = self.stop.clone();
        let log = self.hooks.log_error.clone();
        bg.probe = std::thread::Builder::new()
            .name("codex-probe".into())
            .spawn(move || {
                loop {
                    if let Err(p) = catch_unwind(AssertUnwindSafe(|| probe())) {
                        log(&format!("codex-probe-error: {}", panic_text(&*p)));
                    }
                    if stop.wait(every) {
                        return;
                    }
                }
            })
            .ok();
    }

    pub fn is_disposed(&self) -> bool {
        self.disposed.load(Ordering::SeqCst)
    }

    pub fn dispose(&self) {
        if self.disposed.swap(true, Ordering::SeqCst) {
            return;
        }
        self.stop.stop();
        let (watchers, debouncer, poll, probe, ctrl) = {
            let mut bg = lock(&self.background);
            (std::mem::take(&mut bg.watchers), bg.debouncer.take(), bg.poll.take(), bg.probe.take(), bg.ctrl_registered)
        };
        drop(watchers);
        if let Some(d) = debouncer {
            d.dispose();
        }
        if let Some(h) = poll {
            join_bounded(h, StdDuration::from_secs(2));
        }
        if let Some(h) = probe {
            join_bounded(h, StdDuration::from_secs(2));
        }
        if ctrl {
            set_console_ctrl_handler(false);
        }
    }
}

impl Drop for DesktopState {
    fn drop(&mut self) {
        self.dispose();
    }
}

fn is_record_event(event: &notify::Event) -> bool {
    let kind_counts = matches!(event.kind, EventKind::Any | EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_));
    kind_counts && event.paths.iter().any(|p| p.extension().is_some_and(|e| e.eq_ignore_ascii_case("json")))
}

fn read_at_ms(settings: &Settings, row: &SessionRow) -> i64 {
    let id = row.live_session_id();
    if id.is_empty() {
        return 0;
    }
    settings.read_at.as_ref().and_then(|m| get_ci(m, id)).copied().unwrap_or(0)
}

/// Every phone field (`session_catalog::entry`) plus what a desktop needs to attach and draw the row.
pub fn desktop_entry(r: &SessionRow, read_at_ms: i64) -> DesktopSessionEntry {
    let c = session_catalog::entry(r, read_at_ms);
    let info = r.info();
    let host = r.host();
    DesktopSessionEntry {
        host_id: c.host_id,
        session_id: c.session_id,
        provider: c.provider,
        name: c.name,
        model_chip: c.model_chip,
        effort: c.effort,
        state: c.state,
        state_since_ms: c.state_since_ms,
        subagents: c.subagents,
        group: c.group,
        group_order: c.group_order,
        sort_priority: c.sort_priority,
        cwd: c.cwd,
        host_exited: c.host_exited,
        mobile_ready: c.mobile_ready,
        read_at_ms: c.read_at_ms,
        kind: c.kind,
        chat_ready: c.chat_ready,
        port: host.port,
        token: host.token.clone(),
        protocol: host.protocol,
        chat_revision: host.chat_revision,
        pid: r.pid() as i32,
        version: r.version().to_string(),
        raw_status: r.status().to_string(),
        context_pct: r.context_pct(),
        context_tokens: info.context_tokens,
        context_window: if info.context_window > 0 { info.context_window } else { CONTEXT_WINDOW },
        last_tool: r.last_tool().to_string(),
        api_error: r.api_error(),
        error_text: info.error_text.clone(),
        subagents_total: info.subagents_total,
        background_tasks: info.background_tasks,
        background_work: info.background_work,
        background_shells: info.background_shells,
        is_background_agent: r.is_background_agent(),
        is_unread: r.is_unread(),
        update_pending: r.update_pending(),
        installed_version: (r.env().installed_version)(r.provider()),
        host_behind: r.host_behind(),
        env_behind: r.env_behind(),
        can_restart: r.can_restart(),
        profile: host.profile.clone(),
        transcript_path: r.transcript_path(),
        title: title_marks::strip(if info.title.is_empty() { &host.title } else { &info.title }),
        row_tooltip: r.row_tooltip(),
        state_updated_at_ms: r.last_changed().map(ms).unwrap_or(0),
        state_tooltip: r.state_tooltip().to_string(),
        model_tooltip: r.model_tooltip(),
        subagent_tooltip: r.subagent_tooltip(),
        host_pid: host.host_pid as i32,
        child_pid: host.child_pid as i32,
        hibernated: host.hibernated,
    }
}

pub fn external_entry(s: &SessionInfo) -> ExternalSessionEntry {
    let state = if s.api_error { SessionState::Error } else { SessionState::from_status(&s.status) };
    ExternalSessionEntry {
        session_id: s.session_id.clone(),
        provider: s.provider.to_string(),
        pid: s.pid as i32,
        name: s.display_name().to_string(),
        cwd: s.cwd.clone(),
        state: state.to_string(),
        model_chip: session_row::model_chip(&s.model),
        kind: s.kind.clone(),
        transcript_path: s.transcript_path.clone(),
    }
}

// ---------------- console control ----------------

static SHUTDOWN_REGISTRY: Mutex<Option<Arc<SessionRegistry>>> = Mutex::new(None);

#[cfg(windows)]
unsafe extern "system" fn console_ctrl(ctrl_type: u32) -> i32 {
    let registry = lock(&SHUTDOWN_REGISTRY).clone();
    let handled = on_console_ctrl(ctrl_type, &|| {
        if let Some(r) = &registry {
            freeze_for_shutdown(r);
        }
    });
    i32::from(handled)
}

#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn SetConsoleCtrlHandler(handler: Option<unsafe extern "system" fn(u32) -> i32>, add: i32) -> i32;
}

#[cfg(windows)]
fn set_console_ctrl_handler(add: bool) -> bool {
    // SAFETY: `console_ctrl` is a plain function with the signature the API expects, valid for the process's life.
    unsafe { SetConsoleCtrlHandler(Some(console_ctrl), i32::from(add)) != 0 }
}

#[cfg(not(windows))]
fn set_console_ctrl_handler(_add: bool) -> bool {
    false
}

// ---------------- debounce ----------------

/// Collapses a stream of kicks into callbacks: one after `quiet` without a kick, or `max_wait`
/// after the first pending kick if they keep coming, and never sooner than `min_spacing` after the
/// last. A window that restarted on every kick let a steady heartbeat hold it off indefinitely.
pub struct RefreshDebouncer {
    shared: Arc<(Mutex<DebounceState>, Condvar)>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

#[derive(Clone, Copy, Debug)]
pub struct DebounceTimes {
    pub quiet: StdDuration,
    pub max_wait: StdDuration,
    pub min_spacing: StdDuration,
}

impl Default for DebounceTimes {
    fn default() -> Self {
        Self { quiet: RefreshDebouncer::QUIET, max_wait: RefreshDebouncer::MAX_WAIT, min_spacing: RefreshDebouncer::MIN_SPACING }
    }
}

struct DebounceState {
    times: DebounceTimes,
    pending_since: Option<Instant>,
    due: Instant,
    last_fired: Option<Instant>,
    disposed: bool,
}

impl RefreshDebouncer {
    pub const QUIET: StdDuration = StdDuration::from_millis(200);
    pub const MAX_WAIT: StdDuration = StdDuration::from_millis(500);
    pub const MIN_SPACING: StdDuration = StdDuration::from_millis(500);

    pub fn new(fire: Arc<dyn Fn() + Send + Sync>, times: Option<DebounceTimes>) -> Self {
        let state = DebounceState {
            times: times.unwrap_or_default(),
            pending_since: None,
            due: Instant::now(),
            last_fired: None,
            disposed: false,
        };
        let shared = Arc::new((Mutex::new(state), Condvar::new()));
        let worker = shared.clone();
        let thread = std::thread::Builder::new().name("refresh-debounce".into()).spawn(move || run_debouncer(&worker, &*fire)).ok();
        Self { shared, thread: Mutex::new(thread) }
    }

    pub fn next_due(
        now: Instant,
        pending_since: Instant,
        last_fired: Option<Instant>,
        quiet: StdDuration,
        max_wait: StdDuration,
        min_spacing: StdDuration,
    ) -> Instant {
        let quiet_at = now + quiet;
        let cap_at = pending_since + max_wait;
        let due = quiet_at.min(cap_at);
        match last_fired {
            Some(last) => due.max(last + min_spacing),
            None => due,
        }
    }

    pub fn kick(&self) {
        let (m, cv) = &*self.shared;
        let mut st = lock(m);
        if st.disposed {
            return;
        }
        let now = Instant::now();
        let since = *st.pending_since.get_or_insert(now);
        let t = st.times;
        st.due = Self::next_due(now, since, st.last_fired, t.quiet, t.max_wait, t.min_spacing);
        cv.notify_all();
    }

    pub fn dispose(&self) {
        {
            let (m, cv) = &*self.shared;
            let mut st = lock(m);
            if st.disposed {
                return;
            }
            st.disposed = true;
            cv.notify_all();
        }
        if let Some(h) = lock(&self.thread).take() {
            join_bounded(h, StdDuration::from_secs(2));
        }
    }
}

impl Drop for RefreshDebouncer {
    fn drop(&mut self) {
        self.dispose();
    }
}

fn run_debouncer(shared: &(Mutex<DebounceState>, Condvar), fire: &(dyn Fn() + Send + Sync)) {
    let (m, cv) = shared;
    let mut st = lock(m);
    loop {
        if st.disposed {
            return;
        }
        if st.pending_since.is_none() {
            st = cv.wait(st).unwrap_or_else(|e| e.into_inner());
            continue;
        }
        let now = Instant::now();
        if now < st.due {
            let wait = st.due - now;
            st = cv.wait_timeout(st, wait).unwrap_or_else(|e| e.into_inner()).0;
            continue;
        }
        st.pending_since = None;
        st.last_fired = Some(now);
        drop(st);
        if let Err(p) = catch_unwind(AssertUnwindSafe(fire)) {
            crate::paths::log_error(&format!("refresh: {}", panic_text(&*p)));
        }
        st = lock(m);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use chrono::TimeZone;
    use sd_protocol::DeckColumn;

    use super::*;
    use crate::phone_end_store::PhoneEndStore;
    use crate::session_catalog::SessionCatalog;

    fn at(minutes: i64) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 10, 29, 12, 0, 0).unwrap() + Duration::minutes(minutes)
    }

    #[derive(Default)]
    struct World {
        hosts: Vec<HostRecord>,
        sessions: Vec<SessionInfo>,
    }

    struct Rig {
        dir: tempfile::TempDir,
        world: Arc<Mutex<World>>,
        scans: Arc<AtomicUsize>,
        services: Mutex<Vec<Arc<DesktopState>>>,
    }

    impl Drop for Rig {
        fn drop(&mut self) {
            for s in lock(&self.services).iter() {
                s.dispose();
            }
        }
    }

    /// `HostPairing` in miniature: a host takes the session that has its id, else a placeholder.
    fn fake_pair(scan: &ScanResult) -> Pairing {
        let mut pairing = Pairing::default();
        for host in &scan.hosts {
            let found = scan
                .sessions
                .iter()
                .enumerate()
                .find(|(i, s)| !pairing.claimed.contains(i) && !host.session_id.is_empty() && same_id(&s.session_id, &host.session_id));
            match found {
                Some((i, s)) => {
                    pairing.claimed.insert(i);
                    pairing.pairs.push((host.clone(), s.clone()));
                }
                None => pairing.pairs.push((host.clone(), SessionRow::placeholder(host))),
            }
        }
        pairing
    }

    impl Rig {
        fn new() -> Self {
            Self {
                dir: tempfile::tempdir().unwrap(),
                world: Arc::new(Mutex::new(World::default())),
                scans: Arc::new(AtomicUsize::new(0)),
                services: Mutex::new(Vec::new()),
            }
        }

        fn settings_path(&self) -> PathBuf {
            self.dir.path().join("settings.json")
        }

        fn scan(&self) -> ScanResult {
            let w = lock(&self.world);
            ScanResult { sessions: w.sessions.clone(), hosts: w.hosts.clone(), ..Default::default() }
        }

        fn hooks(&self) -> DesktopStateHooks {
            let world = self.world.clone();
            let scans = self.scans.clone();
            let mut hooks = DesktopStateHooks::new(
                Arc::new(move |_prune| {
                    scans.fetch_add(1, Ordering::SeqCst);
                    let w = lock(&world);
                    ScanResult { sessions: w.sessions.clone(), hosts: w.hosts.clone(), ..Default::default() }
                }),
                Arc::new(fake_pair),
            );
            hooks.utc_now = Arc::new(|| at(30));
            hooks.log_error = Arc::new(|_| {});
            hooks
        }

        fn build(&self, settings_json: Option<&str>, owned: bool, phone_read: Option<Arc<PhoneReadStore>>, hooks: DesktopStateHooks) -> Arc<DesktopState> {
            if let Some(text) = settings_json {
                std::fs::write(self.settings_path(), text).unwrap();
            }
            let mut options = DesktopStateOptions::new(self.dir.path());
            options.settings_path = Some(self.settings_path());
            options.desktop_owned = owned;
            options.phone_read = phone_read;
            let svc = DesktopState::new(options, hooks);
            lock(&self.services).push(svc.clone());
            svc
        }

        fn service(&self, settings_json: Option<&str>) -> Arc<DesktopState> {
            self.build(settings_json, true, None, self.hooks())
        }

        fn live(&self, pairs: Vec<(HostRecord, Option<SessionInfo>)>) {
            let mut w = lock(&self.world);
            w.hosts = pairs.iter().map(|(h, _)| h.clone()).collect();
            w.sessions = pairs.into_iter().filter_map(|(_, i)| i).collect();
        }

        fn phone_read_path(&self) -> PathBuf {
            self.dir.path().join(phone_read_store::FILE_NAME)
        }
    }

    const EMPTY_LEDGER: Option<&str> = Some("{\"ReadAt\":{}}");

    fn host(id: &str, session_id: &str) -> HostRecord {
        host_with(id, session_id, "idle", 4, at(0))
    }

    fn host_with(id: &str, session_id: &str, status: &str, protocol: i32, status_at: DateTime<Utc>) -> HostRecord {
        HostRecord {
            id: id.into(),
            session_id: session_id.into(),
            provider: "Claude".into(),
            port: 5555,
            token: "SECRETTOKEN".into(),
            agent_status: status.into(),
            last_event: "Stop".into(),
            status_at: Some(status_at),
            protocol,
            started_at: at(-60),
            ..Default::default()
        }
    }

    fn info(session_id: &str, status: &str, name: &str) -> SessionInfo {
        info_at(session_id, status, name, at(0))
    }

    fn info_at(session_id: &str, status: &str, name: &str, when: DateTime<Utc>) -> SessionInfo {
        SessionInfo {
            session_id: session_id.into(),
            status: status.into(),
            kind: "interactive".into(),
            name: name.into(),
            provider: SessionProvider::Claude,
            status_updated_at: Some(when),
            updated_at: Some(when),
            model: "claude-opus-5".into(),
            ..Default::default()
        }
    }

    fn entry(svc: &DesktopState, host_id: &str) -> DesktopSessionEntry {
        svc.desktop_sessions().sessions.iter().find(|e| e.host_id == host_id).cloned().unwrap()
    }

    fn host_ids(svc: &DesktopState) -> Vec<String> {
        svc.desktop_sessions().sessions.iter().map(|e| e.host_id.clone()).collect()
    }

    fn mobile_ids(svc: &DesktopState) -> Vec<String> {
        svc.mobile_catalog().iter().map(|e| e.host_id.clone()).collect()
    }

    fn counter(svc: &DesktopState, which: &str) -> Arc<AtomicUsize> {
        let n = Arc::new(AtomicUsize::new(0));
        let c = n.clone();
        let f = move || {
            c.fetch_add(1, Ordering::SeqCst);
        };
        match which {
            "changed" => svc.on_changed(f),
            "settings" => svc.on_settings_changed(f),
            "taken" => svc.on_ownership_taken(f),
            "released" => svc.on_ownership_released(f),
            _ => unreachable!(),
        }
        n
    }

    fn peek(rig: &Rig) -> Settings {
        settings_io::peek(&rig.settings_path())
    }

    fn wait_for(condition: impl Fn() -> bool, timeout_ms: u64) -> bool {
        let start = Instant::now();
        while start.elapsed() < StdDuration::from_millis(timeout_ms) {
            if condition() {
                return true;
            }
            std::thread::sleep(StdDuration::from_millis(20));
        }
        condition()
    }

    // ---------------- ownership ----------------

    #[test]
    fn releasing_ownership_stops_every_settings_write_follows_the_file_and_a_retake_starts_from_it() {
        let rig = Rig::new();
        rig.live(vec![(host("h1", "s1"), Some(info("s1", "idle", "one")))]);
        let reader = rig.build(EMPTY_LEDGER, false, None, rig.hooks());
        assert!(!reader.release_ownership());

        let svc = rig.service(EMPTY_LEDGER);
        let taken = counter(&svc, "taken");
        let released = counter(&svc, "released");
        svc.rebuild(true);
        assert!(svc.release_ownership());
        assert!(!svc.desktop_owned());
        assert!(!svc.release_ownership());
        assert_eq!(1, released.load(Ordering::SeqCst));

        std::fs::write(rig.settings_path(), "{\"ReadAt\":{},\"SessionGroups\":[{\"Name\":\"Window group\",\"Members\":[\"s1\"]}]}").unwrap();
        svc.rebuild(true);
        assert_eq!("Window group", svc.mobile_catalog()[0].group);

        let windows = std::fs::read(rig.settings_path()).unwrap();
        assert!(svc.mark_read("s1", Some(at(40))));
        svc.update_layout(&DeckLayout::default());
        svc.mutate_settings(|s| settings_io::remember_folder(s, r"C:\elsewhere"));
        assert_eq!(windows, std::fs::read(rig.settings_path()).unwrap());

        std::fs::write(rig.settings_path(), "{\"ReadAt\":{},\"SessionGroups\":[{\"Name\":\"Later group\",\"Members\":[\"s1\"]}]}").unwrap();
        assert!(svc.take_ownership());
        assert!(!svc.take_ownership());
        assert_eq!(1, taken.load(Ordering::SeqCst));
        assert!(svc.desktop_owned());
        assert_eq!("Later group", svc.settings_snapshot().session_groups[0].name);
        assert!(svc.mark_read("s1", Some(at(50))));
        let saved = peek(&rig);
        assert_eq!(ms(at(50)), saved.read_at.as_ref().unwrap()["s1"]);
        assert_eq!("Later group", saved.session_groups[0].name);
        assert!(saved.recent_folders.is_empty());
    }

    // ---------------- projection ----------------

    #[test]
    fn desktop_entries_carry_what_a_desktop_needs_and_the_mobile_catalog_carries_no_port_or_token() {
        let rig = Rig::new();
        let svc = rig.service(EMPTY_LEDGER);
        let mut alpha = info("s1", "idle", "alpha");
        alpha.context_tokens = 250_000;
        rig.live(vec![
            (host("h1", "s1"), Some(alpha)),
            (host_with("h2", "s2", "busy", 3, at(0)), Some(info("s2", "busy", "beta"))),
        ]);
        svc.rebuild(true);

        let h1 = entry(&svc, "h1");
        assert_eq!(5555, h1.port);
        assert_eq!("SECRETTOKEN", h1.token);
        assert_eq!(25, h1.context_pct);
        assert_eq!(250_000, h1.context_tokens);
        assert_eq!(CONTEXT_WINDOW, h1.context_window);
        assert_eq!("Completed", h1.state);
        assert_eq!("idle", h1.raw_status);
        assert!(h1.is_unread);
        assert!(h1.can_restart);
        assert!(!h1.host_behind);
        assert!(h1.row_tooltip.contains("alpha"));
        assert!(h1.row_tooltip.contains("Context: 25%"));
        assert_eq!(ms(at(0)), h1.state_updated_at_ms);

        let h2 = entry(&svc, "h2");
        assert!(h2.host_behind);
        assert_eq!(3, h2.protocol);
        assert!(!h2.is_unread);

        assert_eq!(vec!["h2", "h1"], host_ids(&svc));
        assert_eq!(vec!["h2", "h1"], mobile_ids(&svc));

        let mobile = session_catalog::to_json(&svc.mobile_catalog());
        assert!(!mobile.contains("SECRETTOKEN"));
        assert!(!mobile.contains("5555"));
        let desktop = serde_json::to_string(&*svc.desktop_sessions()).unwrap();
        assert!(desktop.contains("\"token\":\"SECRETTOKEN\""));
        assert!(desktop.contains("\"port\":5555"));
        assert!(desktop.contains("\"rowTooltip\":"));

        assert_eq!("h1", svc.hosts_by_id()["h1"].id);
        assert_eq!(2, svc.hosts_by_id().len());
        assert_eq!("h2", svc.host_by_id("H2").unwrap().id);
    }

    #[test]
    fn desktop_entries_carry_each_part_s_tooltip_both_pids_and_a_title_without_its_mark() {
        let rig = Rig::new();
        let svc = rig.service(EMPTY_LEDGER);
        let mut claude = host("h1", "s1");
        claude.title = "✳ local chess".into();
        claude.host_pid = 4100;
        claude.child_pid = 4200;
        let mut working = info("s1", "busy", "alpha");
        working.subagents_active = 2;
        working.subagents_total = 5;
        let shell = HostRecord {
            id: "h2".into(),
            provider: "Shell".into(),
            title: r"C:\Program Files\PowerShell\7\pwsh.exe".into(),
            protocol: 4,
            host_pid: 51,
            child_pid: 52,
            ..Default::default()
        };
        let named = host("h3", "s3");
        let mut titled = info("s3", "idle", "gamma");
        titled.title = "◐ Working".into();
        rig.live(vec![(claude, Some(working)), (shell, None), (named, Some(titled))]);
        svc.rebuild(true);

        let h1 = entry(&svc, "h1");
        assert_eq!("local chess", h1.title);
        assert_eq!("Working", h1.state_tooltip);
        assert_eq!("Claude Code · claude-opus-5", h1.model_tooltip);
        assert_eq!("2 subagents working · 5 this session", h1.subagent_tooltip);
        assert_eq!((4100, 4200), (h1.host_pid, h1.child_pid));

        let h2 = entry(&svc, "h2");
        assert_eq!("pwsh", h2.title);
        assert_eq!((51, 52), (h2.host_pid, h2.child_pid));
        assert_eq!("", h2.model_tooltip);
        assert_eq!("", h2.subagent_tooltip);

        let h3 = entry(&svc, "h3");
        assert_eq!("Working", h3.title);
        assert_eq!("Unread", h3.state_tooltip);

        let desktop = serde_json::to_string(&*svc.desktop_sessions()).unwrap();
        for key in ["\"stateTooltip\":", "\"modelTooltip\":", "\"subagentTooltip\":", "\"hostPid\":4100", "\"childPid\":4200"] {
            assert!(desktop.contains(key), "{key}");
        }
    }

    #[test]
    fn the_mobile_catalog_is_exactly_what_session_catalog_builds_from_the_same_pairs() {
        let rig = Rig::new();
        let json = format!("{{\"ReadAt\":{{\"s1\":{}}},\"SessionGroups\":[{{\"Name\":\"tr\",\"Members\":[\"s3\"]}}]}}", ms(at(5)));
        let svc = rig.service(Some(&json));
        let fresh = || {
            vec![
                (host("h1", "s1"), Some(info("s1", "idle", "alpha"))),
                (host_with("h2", "s2", "busy", 4, at(0)), Some(info("s2", "busy", "beta"))),
                (host_with("h3", "s3", "waiting", 4, at(0)), Some(info("s3", "waiting", "gamma"))),
                (HostRecord { id: "h4".into(), provider: "Shell".into(), title: "Terminal".into(), protocol: 4, ..Default::default() }, None),
            ]
        };
        rig.live(fresh());
        svc.rebuild(true);

        rig.live(fresh());
        let pairs = fake_pair(&rig.scan()).pairs;
        let expected = SessionCatalog::new().build(&pairs, &svc.settings_snapshot(), at(30), None, None);
        assert_eq!(session_catalog::to_json(&expected), session_catalog::to_json(&svc.mobile_catalog()));
        assert_eq!(expected.iter().map(|e| e.host_id.clone()).collect::<Vec<_>>(), host_ids(&svc));
    }

    #[test]
    fn a_rebuild_keeps_the_time_a_session_completed_so_a_read_session_stays_read() {
        let rig = Rig::new();
        let svc = rig.service(EMPTY_LEDGER);
        rig.live(vec![(host_with("h1", "s1", "idle", 4, at(10)), Some(info_at("s1", "idle", "alpha", at(10))))]);
        svc.rebuild(true);
        let since = entry(&svc, "h1").state_since_ms;
        assert_eq!(ms(at(10)), since);
        assert!(svc.mark_read("s1", Some(at(10) + Duration::seconds(30))));

        // Claude's idle notification a minute later moves the record's time, not the state.
        rig.live(vec![(host_with("h1", "s1", "idle", 4, at(10)), Some(info_at("s1", "idle", "alpha", at(11))))]);
        svc.rebuild(true);
        let again = entry(&svc, "h1");
        assert_eq!("Completed", again.state);
        assert_eq!(since, again.state_since_ms);
        assert!(!again.is_unread);
    }

    #[test]
    fn changed_is_raised_only_when_a_list_differs() {
        let rig = Rig::new();
        let svc = rig.service(EMPTY_LEDGER);
        let changed = counter(&svc, "changed");
        rig.live(vec![(host("h1", "s1"), Some(info("s1", "busy", "alpha")))]);
        svc.rebuild(true);
        svc.rebuild(true);
        assert_eq!(1, changed.load(Ordering::SeqCst));

        rig.live(vec![(host_with("h1", "s1", "idle", 4, at(2)), Some(info_at("s1", "idle", "alpha", at(2))))]);
        svc.rebuild(true);
        assert_eq!(2, changed.load(Ordering::SeqCst));
    }

    // ---------------- read ledger ----------------

    #[test]
    fn mark_read_and_mark_all_read_clear_unread_persist_mirror_to_the_phone_file_and_raise_changed() {
        let rig = Rig::new();
        let svc = rig.service(EMPTY_LEDGER);
        rig.live(vec![
            (host("h1", "s1"), Some(info("s1", "idle", "alpha"))),
            (host("h2", "s2"), Some(info("s2", "idle", "beta"))),
            (host_with("h3", "s3", "busy", 4, at(0)), Some(info("s3", "busy", "gamma"))),
        ]);
        svc.rebuild(true);
        assert!(entry(&svc, "h1").is_unread);
        assert!(entry(&svc, "h2").is_unread);
        let changed = counter(&svc, "changed");

        assert!(svc.mark_read("s1", Some(at(5))));
        assert_eq!(1, changed.load(Ordering::SeqCst));
        assert!(!entry(&svc, "h1").is_unread);
        assert_eq!(ms(at(5)), entry(&svc, "h1").read_at_ms);
        assert_eq!(ms(at(5)), svc.mobile_catalog().iter().find(|e| e.host_id == "h1").unwrap().read_at_ms);
        assert_eq!(ms(at(5)), peek(&rig).read_at.unwrap()["s1"]);
        assert_eq!(ms(at(5)), phone_read_store::read(&rig.phone_read_path())["s1"]);
        assert!(!svc.mark_read("s1", Some(at(4))));

        assert_eq!(1, svc.mark_all_read(Some(at(6))));
        assert_eq!(2, changed.load(Ordering::SeqCst));
        assert!(!entry(&svc, "h2").is_unread);
        let saved = peek(&rig).read_at.unwrap();
        assert_eq!(ms(at(6)), saved["s2"]);
        assert!(!saved.contains_key("s3"));
        assert_eq!(0, svc.mark_all_read(Some(at(7))));
    }

    #[test]
    fn the_first_scan_with_no_ledger_seeds_every_session_read_instead_of_flooding_unread() {
        let rig = Rig::new();
        let svc = rig.service(None);
        assert!(!svc.mark_read("s1", Some(at(1))));
        rig.live(vec![(host("h1", "s1"), Some(info("s1", "idle", "alpha"))), (host("h2", "s2"), Some(info("s2", "idle", "beta")))]);
        svc.rebuild(true);
        assert!(svc.desktop_sessions().sessions.iter().all(|e| !e.is_unread));
        let saved = peek(&rig).read_at.unwrap();
        assert_eq!(ms(at(30)), saved["s1"]);
        assert_eq!(ms(at(30)), saved["s2"]);
    }

    #[test]
    fn phone_read_marks_are_merged_at_startup_and_on_every_scan() {
        let rig = Rig::new();
        PhoneReadStore::new(rig.phone_read_path()).mark("s1", at(20));
        let svc = rig.service(EMPTY_LEDGER);
        assert_eq!(ms(at(20)), peek(&rig).read_at.unwrap()["s1"]);

        rig.live(vec![(host("h1", "s1"), Some(info("s1", "idle", "alpha"))), (host("h2", "s2"), Some(info("s2", "idle", "beta")))]);
        svc.rebuild(true);
        assert!(!entry(&svc, "h1").is_unread);
        assert!(entry(&svc, "h2").is_unread);

        PhoneReadStore::new(rig.phone_read_path()).mark("s2", at(21));
        svc.rebuild(true);
        assert!(!entry(&svc, "h2").is_unread);
        assert_eq!(ms(at(21)), peek(&rig).read_at.unwrap()["s2"]);
    }

    #[test]
    fn a_desktop_mark_never_erases_a_phone_mark_written_after_the_service_started() {
        let rig = Rig::new();
        let svc = rig.service(EMPTY_LEDGER);
        rig.live(vec![(host("h1", "s1"), Some(info("s1", "idle", "alpha"))), (host("h2", "s2"), Some(info("s2", "idle", "beta")))]);
        svc.rebuild(true);
        PhoneReadStore::new(rig.phone_read_path()).mark("s1", at(20));

        assert!(svc.mark_read("s2", Some(at(21))));
        svc.rebuild(true);

        assert_eq!(ms(at(20)), phone_read_store::read(&rig.phone_read_path())["s1"]);
        assert!(!entry(&svc, "h1").is_unread);
        assert!(!entry(&svc, "h2").is_unread);
    }

    #[test]
    fn a_phone_read_store_handed_in_is_the_one_desktop_marks_go_through() {
        let rig = Rig::new();
        let shared = Arc::new(PhoneReadStore::new(rig.phone_read_path()));
        let svc = rig.build(EMPTY_LEDGER, true, Some(shared.clone()), rig.hooks());
        assert!(Arc::ptr_eq(&shared, svc.phone_read().unwrap()));

        shared.mark("s1", at(20));
        assert!(svc.mark_read("s2", Some(at(21))));
        let marks = shared.snapshot();
        assert_eq!(ms(at(20)), marks["s1"]);
        assert_eq!(ms(at(21)), marks["s2"]);
        assert_eq!(ms(at(20)), phone_read_store::read(&rig.phone_read_path())["s1"]);
    }

    // ---------------- groups ----------------

    fn group(name: &str, members: &[&str]) -> SessionGroup {
        SessionGroup { name: name.into(), members: members.iter().map(|m| m.to_string()).collect(), ..Default::default() }
    }

    #[test]
    fn update_groups_persists_and_orders_grouped_rows_after_ungrouped_ones() {
        let rig = Rig::new();
        let svc = rig.service(EMPTY_LEDGER);
        rig.live(vec![(host("h1", "s1"), Some(info("s1", "idle", "alpha"))), (host("h2", "s2"), Some(info("s2", "idle", "beta")))]);
        svc.rebuild(true);
        assert_eq!(vec!["h1", "h2"], host_ids(&svc));
        let changed = counter(&svc, "changed");
        let settings_changed = counter(&svc, "settings");

        let saved = svc.update_groups(&[group("tr", &["s1"])]).unwrap();
        assert_eq!("tr", saved[0].name);
        assert_eq!(vec!["h2", "h1"], host_ids(&svc));
        assert_eq!(vec!["h2", "h1"], mobile_ids(&svc));
        assert_eq!("tr", entry(&svc, "h1").group);
        assert_eq!(1, entry(&svc, "h1").group_order);
        assert_eq!(1, changed.load(Ordering::SeqCst));
        assert_eq!(1, settings_changed.load(Ordering::SeqCst));
        assert_eq!(vec!["s1"], peek(&rig).session_groups[0].members);

        assert!(svc.update_groups(&[group("a", &[]), group("a", &[])]).is_err());
        assert!(svc.update_groups(&[group(" ", &[])]).is_err());
        assert_eq!("tr", svc.settings_snapshot().session_groups[0].name);
    }

    #[test]
    fn a_group_member_follows_a_session_that_learns_its_id_and_the_move_is_saved() {
        let rig = Rig::new();
        let svc = rig.service(Some("{\"ReadAt\":{},\"SessionGroups\":[{\"Name\":\"tr\",\"Members\":[\"h3\"]}]}"));
        rig.live(vec![(host("h3", ""), None)]);
        svc.rebuild(true);
        assert_eq!("tr", entry(&svc, "h3").group);

        rig.live(vec![(host("h3", "s3"), Some(info("s3", "idle", "gamma")))]);
        svc.rebuild(true);
        assert_eq!("tr", entry(&svc, "h3").group);
        assert_eq!(vec!["s3"], svc.settings_snapshot().session_groups[0].members);
        assert_eq!(vec!["s3"], peek(&rig).session_groups[0].members);
    }

    #[test]
    fn name_order_sorts_alphabetically_with_exited_hosts_last() {
        let rig = Rig::new();
        let svc = rig.service(Some("{\"ReadAt\":{},\"RowOrder\":\"Name\"}"));
        let mut gone = host("h3", "s3");
        gone.exit_code = Some(0);
        rig.live(vec![
            (host_with("h1", "s1", "busy", 4, at(0)), Some(info("s1", "busy", "zeta"))),
            (host("h2", "s2"), Some(info("s2", "idle", "alpha"))),
            (gone, Some(info("s3", "idle", "aardvark"))),
        ]);
        svc.rebuild(true);
        let names: Vec<String> = svc.desktop_sessions().sessions.iter().map(|e| e.name.clone()).collect();
        assert_eq!(vec!["alpha", "zeta", "aardvark"], names);
    }

    // ---------------- settings ----------------

    fn json(text: &str) -> Value {
        serde_json::from_str(text).unwrap()
    }

    #[test]
    fn patch_settings_applies_partial_fields_detects_gateway_changes_and_keeps_unknown_fields() {
        let rig = Rig::new();
        let svc = rig.service(Some(
            "{\"ReadAt\":{},\"FutureThing\":{\"a\":1},\"Gateway\":{\"Enabled\":true,\"Port\":7420,\"Relay\":{\"Key\":\"K1\"},\"FutureGw\":5}}",
        ));
        let settings_changed = counter(&svc, "settings");

        let (updated, gateway_changed) =
            svc.patch_settings(&json("{\"theme\":\"Light\",\"zoom\":1.5,\"readAt\":{\"x\":1},\"windowLeft\":null}")).unwrap();
        assert!(!gateway_changed);
        assert_eq!("Light", updated.theme);
        assert_eq!(1.5, updated.zoom);
        assert_eq!(None, updated.window_left);
        assert!(!updated.read_at.as_ref().unwrap().contains_key("x"));
        assert_eq!(1, settings_changed.load(Ordering::SeqCst));

        let (updated, gateway_changed) = svc.patch_settings(&json("{\"gateway\":{\"port\":7421}}")).unwrap();
        assert!(gateway_changed);
        assert_eq!(7421, updated.gateway.port);
        assert!(updated.gateway.enabled);
        assert_eq!("K1", updated.gateway.relay.key);

        let (updated, gateway_changed) = svc.patch_settings(&json("{\"Gateway\":{\"relay\":{\"enabled\":true}}}")).unwrap();
        assert!(gateway_changed);
        assert!(updated.gateway.relay.enabled);
        assert_eq!("K1", updated.gateway.relay.key);

        let (_, gateway_changed) = svc.patch_settings(&json("{\"gateway\":{\"enabled\":false}}")).unwrap();
        assert!(gateway_changed);
        let (_, gateway_changed) = svc.patch_settings(&json("{\"columnWidth\":{\"Pid\":80},\"TerminalScheme\":\"Deck\"}")).unwrap();
        assert!(!gateway_changed);

        let on_disk = std::fs::read_to_string(rig.settings_path()).unwrap();
        assert!(on_disk.contains("FutureThing"));
        assert!(on_disk.contains("FutureGw"));
        let saved = peek(&rig);
        assert_eq!("Light", saved.theme);
        assert_eq!(7421, saved.gateway.port);
        assert!(!saved.gateway.enabled);
        assert_eq!("Deck", saved.terminal_scheme);
        assert_eq!(80.0, saved.column_width["Pid"]);
        assert!(saved.unknown.contains_key("FutureThing"));

        // The ledger is the patched instance's: a mark after a patch is saved, not lost.
        assert!(svc.mark_read("s9", Some(at(40))));
        assert_eq!(ms(at(40)), peek(&rig).read_at.unwrap()["s9"]);
    }

    #[test]
    fn patch_settings_sets_and_saves_the_desktop_layout_fields_and_clears_the_chat_column_width() {
        let rig = Rig::new();
        let svc = rig.service(Some("{\"ReadAt\":{},\"Theme\":\"Dark\"}"));
        let settings_changed = counter(&svc, "settings");
        let before = svc.settings_snapshot();
        assert_eq!((0.0, 1.0, None), (before.sidebar_width, before.chat_zoom, before.chat_column_width));

        let (updated, gateway_changed) =
            svc.patch_settings(&json("{\"sidebarWidth\":296,\"chatZoom\":1.2,\"chatColumnWidth\":1040}")).unwrap();
        assert!(!gateway_changed);
        assert_eq!((296.0, 1.2, Some(1040.0)), (updated.sidebar_width, updated.chat_zoom, updated.chat_column_width));
        assert_eq!("Dark", updated.theme);
        let saved = peek(&rig);
        assert_eq!((296.0, 1.2, Some(1040.0)), (saved.sidebar_width, saved.chat_zoom, saved.chat_column_width));

        let (updated, _) = svc.patch_settings(&json("{\"ChatColumnWidth\":null}")).unwrap();
        assert_eq!(None, updated.chat_column_width);
        assert_eq!((296.0, 1.2), (updated.sidebar_width, updated.chat_zoom));
        let on_disk: Value = serde_json::from_str(&std::fs::read_to_string(rig.settings_path()).unwrap()).unwrap();
        assert_eq!(Some(&Value::Null), on_disk.get("ChatColumnWidth"));
        assert_eq!(None, peek(&rig).chat_column_width);
        assert_eq!(2, settings_changed.load(Ordering::SeqCst));
    }

    #[test]
    fn the_sidebar_width_and_chat_zoom_cannot_be_patched_to_null_or_a_non_number() {
        let rig = Rig::new();
        let svc = rig.service(EMPTY_LEDGER);
        svc.patch_settings(&json("{\"sidebarWidth\":300,\"chatZoom\":1.1}")).unwrap();
        assert!(svc.patch_settings(&json("{\"sidebarWidth\":null}")).is_err());
        assert!(svc.patch_settings(&json("{\"chatZoom\":null}")).is_err());
        assert!(svc.patch_settings(&json("{\"chatZoom\":\"NaN\"}")).is_err());
        assert!(svc.patch_settings(&json("{\"chatColumnWidth\":\"Infinity\"}")).is_err());
        let now = svc.settings_snapshot();
        assert_eq!((300.0, 1.1, None), (now.sidebar_width, now.chat_zoom, now.chat_column_width));
    }

    #[test]
    fn a_malformed_patch_changes_nothing() {
        let rig = Rig::new();
        let svc = rig.service(Some("{\"ReadAt\":{},\"Theme\":\"Dark\"}"));
        let settings_changed = counter(&svc, "settings");
        assert!(svc.patch_settings(&json("{\"theme\":null}")).is_err());
        assert!(svc.patch_settings(&json("{\"zoom\":\"big\"}")).is_err());
        assert!(svc.patch_settings(&json("[1]")).is_err());
        assert!(svc.patch_settings(&json("{\"gateway\":{\"port\":null}}")).is_err());
        let now = svc.settings_snapshot();
        assert_eq!("Dark", now.theme);
        assert_eq!(1.0, now.zoom);
        assert_eq!(7420, now.gateway.port);
        assert_eq!(0, settings_changed.load(Ordering::SeqCst));
    }

    #[test]
    fn mutate_settings_and_update_layout_save_under_the_service() {
        let rig = Rig::new();
        let svc = rig.service(EMPTY_LEDGER);
        svc.mutate_settings(|s| settings_io::remember_folder(s, r"C:\work"));
        let layout = DeckLayout {
            focused: 1,
            columns: vec![DeckColumn { hosts: vec!["h1".into()], fraction: 0.5, ..Default::default() }],
            ..Default::default()
        };
        svc.update_layout(&layout);
        let saved = peek(&rig);
        assert_eq!(r"C:\work", saved.recent_folders[0]);
        assert_eq!(1, saved.deck.focused);
        assert_eq!(vec!["h1"], saved.deck.columns[0].hosts);
    }

    // ---------------- external sessions ----------------

    #[test]
    fn sessions_no_host_runs_are_external_and_never_rows() {
        let rig = Rig::new();
        let svc = rig.service(EMPTY_LEDGER);
        let mut outside = info("s9", "busy", "outside");
        outside.pid = 9999;
        let mut companion = info("c1", "busy", "Codex Companion Task: review");
        companion.kind = "companion".into();
        companion.pid = 9998;
        companion.provider = SessionProvider::Codex;
        {
            let mut w = lock(&rig.world);
            w.hosts = vec![host("h1", "s1")];
            w.sessions = vec![info("s1", "idle", "alpha"), outside, companion];
        }
        svc.rebuild(true);

        assert_eq!(vec!["h1"], host_ids(&svc));
        assert_eq!(vec!["h1"], mobile_ids(&svc));
        let payload = svc.desktop_sessions();
        let external = &payload.external;
        assert_eq!(vec!["s9", "c1"], external.iter().map(|e| e.session_id.as_str()).collect::<Vec<_>>());
        assert_eq!(1, payload.external_count);
        let s9 = external.iter().find(|e| e.session_id == "s9").unwrap();
        assert_eq!("Working", s9.state);
        assert_eq!(9999, s9.pid);
        assert_eq!("Opus 5", s9.model_chip);
        assert_eq!("Claude", s9.provider);
        assert_eq!("companion", external.iter().find(|e| e.session_id == "c1").unwrap().kind);

        assert_eq!(9999, svc.external_session("S9").unwrap().pid);
        assert!(svc.external_session("s1").is_none());
        assert_eq!(3, svc.pr_sessions().len());
        assert_eq!("working", svc.describe_session("s9").unwrap().state);
        assert_eq!("alpha", svc.describe_session("s1").unwrap().name);
    }

    #[test]
    fn an_external_session_inside_a_deck_host_s_process_tree_is_never_offered() {
        let rig = Rig::new();
        let mut hooks = rig.hooks();
        let world = rig.world.clone();
        hooks.scan = Arc::new(move |_| {
            let w = lock(&world);
            let mut parents = HashMap::new();
            parents.insert(7001, 7000);
            ScanResult { sessions: w.sessions.clone(), hosts: w.hosts.clone(), parents, ..Default::default() }
        });
        let svc = rig.build(EMPTY_LEDGER, true, None, hooks);
        let mut deck = host("h1", "s1");
        deck.child_pid = 7000;
        let mut nested = info("x1", "busy", "nested");
        nested.pid = 7001;
        {
            let mut w = lock(&rig.world);
            w.hosts = vec![deck];
            w.sessions = vec![info("s1", "idle", "alpha"), nested];
        }
        svc.rebuild(true);
        assert_eq!(1, svc.desktop_sessions().external.len());
        assert!(svc.external_session("x1").is_none());
    }

    // ---------------- phone ends ----------------

    #[test]
    fn a_session_a_phone_ended_is_forgotten_and_its_host_ended_or_removed() {
        let rig = Rig::new();
        let forgotten = Arc::new(Mutex::new(Vec::<String>::new()));
        let killed = Arc::new(Mutex::new(Vec::<String>::new()));
        let removed = Arc::new(Mutex::new(Vec::<String>::new()));
        let mut hooks = rig.hooks();
        let (f, k, r) = (forgotten.clone(), killed.clone(), removed.clone());
        hooks.forget_session = Some(Arc::new(move |id: &str| lock(&f).push(id.to_string())));
        hooks.kill_host = Some(Arc::new(move |h: &HostRecord| lock(&k).push(h.id.clone())));
        hooks.forget_host = Some(Arc::new(move |h: &HostRecord| lock(&r).push(h.id.clone())));
        let svc = rig.build(EMPTY_LEDGER, true, None, hooks);
        let store = PhoneEndStore::new(rig.dir.path().join(phone_end_store::FILE_NAME));
        store.mark("h1", "s1", Utc::now());
        store.mark("h2", "s2", Utc::now());
        let mut exited = host("h2", "s2");
        exited.exit_code = Some(0);
        rig.live(vec![(host("h1", "s1"), Some(info("s1", "idle", "alpha"))), (exited, Some(info("s2", "idle", "beta")))]);

        // A removal asks for another scan at once; a host still running is ended again on every pass, as the window does.
        svc.rebuild(true);
        assert!(!lock(&killed).is_empty());
        assert!(lock(&killed).iter().all(|id| id == "h1"));
        assert_eq!(vec!["h2"], *lock(&removed));
        assert!(lock(&forgotten).iter().any(|s| s == "s1"));
        assert!(lock(&forgotten).iter().any(|s| s == "s2"));

        lock(&killed).clear();
        lock(&removed).clear();
        svc.rebuild(true);
        assert_eq!(vec!["h1"], *lock(&killed));
        assert!(lock(&removed).is_empty());
    }

    #[test]
    fn a_successor_keeps_the_restarted_row_s_group() {
        let rig = Rig::new();
        let svc = rig.service(Some("{\"ReadAt\":{},\"SessionGroups\":[{\"Name\":\"tr\",\"Members\":[\"s1\"]}]}"));
        rig.live(vec![(host("h1", "s1"), Some(info("s1", "idle", "alpha")))]);
        svc.rebuild(true);
        assert!(svc.register_successor("h1", "h2"));
        assert!(!svc.register_successor("nope", "h3"));
        rig.live(vec![(host("h2", "s1"), Some(info("s1", "idle", "alpha")))]);
        svc.rebuild(true);
        assert_eq!("tr", entry(&svc, "h2").group);
        let (h, _, live) = svc.host_detail("H2").unwrap();
        assert_eq!(("h2", "s1"), (h.id.as_str(), live.as_str()));
    }

    // ---------------- registry ----------------

    #[test]
    fn an_owned_scan_records_restorable_sessions_in_the_registry() {
        let rig = Rig::new();
        let registry = Arc::new(SessionRegistry::new(rig.dir.path().join(session_registry::FILE_NAME)));
        std::fs::write(rig.settings_path(), "{\"ReadAt\":{}}").unwrap();
        let mut options = DesktopStateOptions::new(rig.dir.path());
        options.registry = Some(registry.clone());
        let svc = DesktopState::new(options, rig.hooks());
        lock(&rig.services).push(svc.clone());
        let mut headless = info("s2", "busy", "headless");
        headless.kind = "bg".into();
        rig.live(vec![(host("h1", "s1"), Some(info("s1", "idle", "alpha"))), (host("h2", "s2"), Some(headless))]);
        svc.rebuild(true);
        let saved = registry.load_all();
        assert_eq!(vec!["s1"], saved.iter().map(|s| s.id.as_str()).collect::<Vec<_>>());
    }

    // ---------------- shutdown freeze ----------------

    #[test]
    fn logoff_and_shutdown_freeze_the_registry_and_nothing_else_does() {
        let frozen = AtomicUsize::new(0);
        let freeze = || {
            frozen.fetch_add(1, Ordering::SeqCst);
        };
        for t in [0, 1, 2] {
            assert!(!on_console_ctrl(t, &freeze));
        }
        assert_eq!(0, frozen.load(Ordering::SeqCst));
        assert!(!on_console_ctrl(5, &freeze));
        assert!(!on_console_ctrl(6, &freeze));
        assert_eq!(2, frozen.load(Ordering::SeqCst));
    }

    #[test]
    fn freeze_for_shutdown_sets_the_registry_frozen() {
        let dir = tempfile::tempdir().unwrap();
        let registry = SessionRegistry::new(dir.path().join(session_registry::FILE_NAME));
        assert!(!registry.is_frozen());
        freeze_for_shutdown(&registry);
        assert!(registry.is_frozen());
    }

    // ---------------- watchers, debounce, probe ----------------

    #[test]
    fn the_debounce_waits_for_quiet_caps_the_wait_and_spaces_refreshes() {
        let q = StdDuration::from_millis(200);
        let cap = StdDuration::from_millis(500);
        let gap = StdDuration::from_millis(500);
        let t0 = Instant::now();
        let after = |n: u64| t0 + StdDuration::from_millis(n);
        assert_eq!(after(200), RefreshDebouncer::next_due(t0, t0, None, q, cap, gap));
        assert_eq!(after(500), RefreshDebouncer::next_due(after(400), t0, None, q, cap, gap));
        assert_eq!(after(900), RefreshDebouncer::next_due(after(500), after(500), Some(after(400)), q, cap, gap));
    }

    #[test]
    fn a_burst_of_kicks_refreshes_once_and_a_steady_stream_is_not_starved() {
        let times = Arc::new(Mutex::new(Vec::<u128>::new()));
        let clock = Instant::now();
        let t = times.clone();
        let debouncer = RefreshDebouncer::new(Arc::new(move || lock(&t).push(clock.elapsed().as_millis())), None);
        for _ in 0..20 {
            debouncer.kick();
            std::thread::sleep(StdDuration::from_millis(5));
        }
        assert!(wait_for(|| !lock(&times).is_empty(), 3000));
        std::thread::sleep(StdDuration::from_millis(700));
        assert_eq!(1, lock(&times).len());

        let until = clock.elapsed() + StdDuration::from_millis(1800);
        while clock.elapsed() < until {
            debouncer.kick();
            std::thread::sleep(StdDuration::from_millis(50));
        }
        std::thread::sleep(StdDuration::from_millis(800));
        let times = lock(&times);
        assert!(times.len() >= 3, "fired {} times", times.len());
        for pair in times.windows(2) {
            assert!(pair[1] - pair[0] >= 450, "refreshes {}ms apart", pair[1] - pair[0]);
        }
    }

    #[test]
    fn a_write_to_a_watched_folder_triggers_a_rebuild() {
        let rig = Rig::new();
        let claude = rig.dir.path().join("claude-sessions");
        std::fs::create_dir_all(&claude).unwrap();
        let hosts = rig.dir.path().join("hosts");
        let svc = rig.service(EMPTY_LEDGER);
        svc.start_watchers(Some(claude.clone()), Some(hosts.clone()), &[]);
        assert_eq!(0, rig.scans.load(Ordering::SeqCst));

        std::fs::write(hosts.join("h1.json"), "{}").unwrap();
        assert!(wait_for(|| rig.scans.load(Ordering::SeqCst) >= 1, 5000), "a host record write did not rebuild");

        let after = rig.scans.load(Ordering::SeqCst);
        std::fs::write(claude.join("123.json"), "{}").unwrap();
        assert!(wait_for(|| rig.scans.load(Ordering::SeqCst) > after, 5000), "a session record write did not rebuild");

        svc.dispose();
        std::thread::sleep(StdDuration::from_millis(100));
        let disposed = rig.scans.load(Ordering::SeqCst);
        std::fs::write(hosts.join("h2.json"), "{}").unwrap();
        std::thread::sleep(StdDuration::from_millis(1000));
        assert_eq!(disposed, rig.scans.load(Ordering::SeqCst));
    }

    #[test]
    fn the_codex_probe_runs_on_its_own_thread_until_disposed() {
        let rig = Rig::new();
        let svc = rig.service(EMPTY_LEDGER);
        let probes = Arc::new(AtomicUsize::new(0));
        let p = probes.clone();
        svc.start_codex_probe(
            Some(StdDuration::from_millis(20)),
            Arc::new(move || {
                p.fetch_add(1, Ordering::SeqCst);
            }),
        );
        assert!(wait_for(|| probes.load(Ordering::SeqCst) >= 2, 3000));
        svc.dispose();
        let stopped = probes.load(Ordering::SeqCst);
        std::thread::sleep(StdDuration::from_millis(200));
        assert_eq!(stopped, probes.load(Ordering::SeqCst));
    }

    #[test]
    fn polling_rebuilds_until_disposed() {
        let rig = Rig::new();
        let svc = rig.service(EMPTY_LEDGER);
        svc.start_polling(Some(StdDuration::from_millis(20)));
        assert!(wait_for(|| rig.scans.load(Ordering::SeqCst) >= 2, 3000));
        svc.dispose();
        let stopped = rig.scans.load(Ordering::SeqCst);
        std::thread::sleep(StdDuration::from_millis(200));
        assert_eq!(stopped, rig.scans.load(Ordering::SeqCst));
    }

    #[test]
    fn waking_a_hibernated_successor_resets_idle_clock_and_leaves_the_hibernated_sort_band() {
        let rig = Rig::new();
        let read_ms = at(-47 * 60).timestamp_millis();
        let svc = rig.service(Some(&format!("{{\"ReadAt\":{{\"s1\":{read_ms}}}}}")));
        let stale = at(-48 * 60);
        let mut parked = host_with("h-old", "s1", "hibernated", 4, stale);
        parked.kind = "chat".into();
        parked.started_at = stale;
        parked.hibernated = true;
        parked.hibernated_at = Some(at(-24 * 60));
        let mut parked_info = info("s1", "hibernated", "parked");
        parked_info.status_updated_at = Some(stale);
        parked_info.updated_at = Some(stale);
        rig.live(vec![(parked, Some(parked_info))]);
        svc.rebuild(true);
        let before = entry(&svc, "h-old");
        assert_eq!(before.state, "Hibernated");
        assert_eq!(before.sort_priority, 6);
        assert!(!before.is_unread, "previously-read hibernated session starts read");

        assert!(svc.register_successor("h-old", "h-awake"));
        let mut live = host_with("h-awake", "s1", "idle", 4, at(30));
        live.kind = "chat".into();
        live.last_event.clear();
        live.started_at = at(30);
        let mut live_info = info("s1", "idle", "awake");
        live_info.status_updated_at = Some(at(30));
        rig.live(vec![(live, Some(live_info))]);
        svc.rebuild(true);
        let after = entry(&svc, "h-awake");
        assert_ne!(after.sort_priority, 6, "woken live host must not stay pinned in Hibernated sort band");
        assert!(!after.is_unread, "waking a previously-read session without a prompt must not mark it Unread");
        assert!(
            svc.woken_at("h-awake").is_some_and(|w| w >= at(29)),
            "waking records woken_at=now so upkeep does not re-hibernate within 60s"
        );
    }
}
