//! Discovers live Codex CLI sessions from `~/.codex/` (`CodexScanner.cs`).
//!
//! Codex publishes no live registry: only the append-only rollout per thread
//! (`sessions/YYYY/MM/DD/rollout-<ts>-<id>.jsonl`), and `codex resume` appends to the ORIGINAL
//! file, so its name, folder and mtime all lie about liveness. A running Codex holds its rollout
//! open, and [`crate::file_holders`] turns that into a pid. That call costs ~50 ms, so it runs on a
//! background probe thread ([`probe`]) with a budget, while [`scan`] only reads the resulting map.

use std::cell::Cell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex, MutexGuard};
use std::time::SystemTime;

use chrono::{DateTime, Local, NaiveDateTime, TimeDelta, Utc};
use serde_json::Value;

use crate::file_holders::{self, FileOwnerResult, FileOwnerState};
use crate::native;
use crate::types::{SessionInfo, SessionProvider};

/// How far back to look for rollout files that could still be open.
const WINDOW_DAYS: i64 = 30;

/// Day-folders stat'd on every pass. Two: a rollout lives in the folder its session STARTED in, so
/// a live session that crossed midnight is in yesterday's.
const FAST_WINDOW_DAYS: i64 = 2;

/// How often the full 30-day catalog is re-enumerated; between, a pass stats only the fast window
/// and the files already known to be live.
const CATALOG_RESCAN: TimeDelta = TimeDelta::seconds(60);

const PROBE_BUDGET: i32 = 24;
const FIRST_PROBE_BUDGET: i32 = 48;
pub const CANDIDATE_BATCH_SIZE: usize = 32;

const SUBAGENT_ACTIVE: TimeDelta = TimeDelta::seconds(30);

pub const VERIFY_INTERVAL: TimeDelta = TimeDelta::seconds(120);
const VERIFY_PER_PASS: usize = 8;

fn home() -> PathBuf {
    crate::paths::user_home().join(".codex")
}

/// The rollout tree.
pub fn sessions_directory() -> PathBuf {
    home().join("sessions")
}

fn index_file() -> PathBuf {
    home().join("session_index.jsonl")
}

/// The Codex `session_index.jsonl` file that persists thread renames.
pub fn index_file_path() -> PathBuf {
    index_file()
}

/// Returns the rollout path for a thread id if one exists in the rollout tree.
pub fn rollout_path_for(session_id: &str) -> String {
    if session_id.trim().is_empty() {
        return String::new();
    }
    rollout_for(session_id)
}

/// Whether a Codex thread has a rollout file on disk and can be resumed.
pub fn has_rollout(session_id: &str) -> bool {
    !rollout_path_for(session_id).is_empty()
}

/// Aggregate, privacy-safe results from one rollout ownership probe pass.
#[derive(Clone, Debug, Default)]
pub struct CodexProbeStats {
    errors: BTreeMap<String, i32>,
    pub files: i32,
    pub known_before: i32,
    pub known_after: i32,
    pub candidate_checks: i32,
    pub verification_checks: i32,
    pub rm_calls: i32,
    pub owned: i32,
    pub unowned: i32,
    pub indeterminate: i32,
    pub forgotten: i32,
}

impl CodexProbeStats {
    pub fn error_summary(&self) -> String {
        if self.errors.is_empty() {
            return "none".into();
        }
        self.errors.iter().map(|(k, v)| format!("{k}x{v}")).collect::<Vec<_>>().join(",")
    }

    pub fn record(&mut self, result: &FileOwnerResult, verification: bool) {
        if verification {
            self.verification_checks += 1;
        } else {
            self.candidate_checks += 1;
        }
        match result.state {
            FileOwnerState::Owned => self.owned += 1,
            FileOwnerState::Unowned => self.unowned += 1,
            FileOwnerState::Indeterminate => {
                self.indeterminate += 1;
                *self.errors.entry(format!("{}:{}", result.error_stage, result.error_code)).or_default() += 1;
            }
        }
    }
}

/// A Codex plan limit. Codex sends no severity of its own, so it is derived here.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UsageMeter {
    pub label: String,
    pub percent: i32,
    pub severity: String,
    pub resets_at: Option<DateTime<Utc>>,
    pub note: String,
    pub read_at: Option<DateTime<Utc>>,
}

/// First-line `session_meta` facts, parsed once per file. `id` is THIS thread; `session_id` is the
/// ROOT thread, so on a subagent's rollout they differ.
#[derive(Clone, Debug, Default)]
struct Head {
    id: String,
    root_id: String,
    cwd: String,
    version: String,
    originator: String,
    is_subagent: bool,
}

#[derive(Default)]
struct Ownership {
    owner: HashMap<String, u32>,
    sub_parent: HashMap<String, String>,
    probed: HashMap<String, i64>,
    misses: HashMap<String, i32>,
    verified: HashMap<String, DateTime<Utc>>,
    retry_after: HashMap<String, DateTime<Utc>>,
    grew_at: HashMap<String, DateTime<Utc>>,
}

impl Ownership {
    /// Clearing the probe record too is the point: it lets the file be reconsidered later even if it
    /// never changes size again.
    fn forget(&mut self, path: &str) {
        self.owner.remove(path);
        self.probed.remove(path);
        self.misses.remove(path);
        self.verified.remove(path);
        self.retry_after.remove(path);
    }
}

struct ProbeState {
    catalog_at: Option<DateTime<Utc>>,
    first_pass: bool,
    seeded: bool,
    growth: HashMap<String, (i64, DateTime<Utc>)>,
}

#[derive(Clone, Debug, Default)]
struct Detail {
    model: String,
    effort: String,
    last_tool: String,
    status: String,
    title: String,
    ctx: i64,
    window: i64,
    status_at: Option<DateTime<Utc>>,
    last_at: Option<DateTime<Utc>>,
    mtime: Option<SystemTime>,
    size: u64,
    full: bool,
}

#[derive(Default)]
struct ScanState {
    detail: HashMap<String, Detail>,
    names: HashMap<String, String>,
    names_mtime: Option<SystemTime>,
}

#[derive(Default)]
struct Plan {
    meters: Vec<UsageMeter>,
    at: Option<DateTime<Utc>>,
    plan_type: String,
}

static GATE: LazyLock<Mutex<Ownership>> = LazyLock::new(|| Mutex::new(Ownership::default()));
static HEADS: LazyLock<Mutex<HashMap<String, Head>>> = LazyLock::new(|| Mutex::new(HashMap::new()));
static PROBE: LazyLock<Mutex<ProbeState>> =
    LazyLock::new(|| Mutex::new(ProbeState { catalog_at: None, first_pass: true, seeded: false, growth: HashMap::new() }));
static SCAN: LazyLock<Mutex<ScanState>> = LazyLock::new(|| Mutex::new(ScanState::default()));
static PLAN: LazyLock<Mutex<Plan>> = LazyLock::new(|| Mutex::new(Plan::default()));

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn head_of(path: &str) -> Option<Head> {
    lock(&HEADS).get(path).cloned()
}

// ================================================================ scan

/// Live Codex sessions, from the ownership map the probe thread maintains.
pub fn scan() -> Vec<SessionInfo> {
    let (owners, subs, grew_at) = {
        let g = lock(&GATE);
        if g.owner.is_empty() {
            drop(g);
            lock(&SCAN).detail.clear();
            return Vec::new();
        }
        (g.owner.clone(), g.sub_parent.clone(), g.grew_at.clone())
    };

    let mut st = lock(&SCAN);
    let names = names(&mut st);
    let mut dead = Vec::new();
    let mut list = Vec::new();

    for (path, pid) in &owners {
        if !is_alive(*pid) {
            dead.push(path.clone());
            continue;
        }
        let Some(head) = head_of(path) else { continue };
        if head.is_subagent {
            continue;
        }
        let mut s = SessionInfo {
            provider: SessionProvider::Codex,
            pid: *pid,
            session_id: head.id.clone(),
            cwd: head.cwd.clone(),
            version: head.version.clone(),
            kind: kind_for(&head.originator).into(),
            transcript_path: path.clone(),
            name: names.get(&head.id).cloned().unwrap_or_default(),
            ..Default::default()
        };
        enrich(&mut st.detail, &mut s);
        count_subagents(&mut s, &subs, &grew_at, Utc::now());
        list.push(s);
    }

    // A dead pid is unambiguous (unlike a Restart Manager miss), so no second strike.
    if !dead.is_empty() {
        let mut g = lock(&GATE);
        for p in &dead {
            g.forget(p);
        }
    }

    let live: HashSet<&str> = list.iter().map(|s| s.session_id.as_str()).collect();
    st.detail.retain(|k, _| live.contains(k.as_str()));
    list
}

/// Is this thread running right now? One Restart Manager call for one known id, so it is usable on
/// the startup path before the probe has mapped anything.
pub fn is_thread_live(session_id: &str) -> bool {
    if session_id.trim().is_empty() {
        return false;
    }
    let known = {
        let g = lock(&GATE);
        g.owner.iter().find_map(|(path, pid)| head_of(path).filter(|h| h.id == session_id).map(|_| *pid))
    };
    if let Some(pid) = known {
        return is_alive(pid);
    }
    let path = rollout_for(session_id);
    !path.is_empty() && file_holders::query_owner(&path, "codex").state == FileOwnerState::Owned
}

/// What is driving this thread, from the header's `originator`: `tui` a terminal, `chat` a
/// Session Deck chat pane, `exec` a headless one-shot, `companion` a thread another app drives
/// through the app server. Empty or unknown stays `tui`: misreading a terminal as a companion
/// silently breaks focus and restore.
pub fn kind_for(originator: &str) -> &'static str {
    let lower = originator.to_lowercase();
    if lower.contains("exec") {
        "exec"
    } else if lower == "session-deck" {
        "chat"
    } else if originator.is_empty() || lower.starts_with("codex") {
        "tui"
    } else {
        "companion"
    }
}

fn rollout_for(session_id: &str) -> String {
    let id = session_id.to_lowercase();
    recent_rollouts(WINDOW_DAYS)
        .into_iter()
        .find(|f| Path::new(&f.path).file_stem().is_some_and(|s| s.to_string_lossy().to_lowercase().ends_with(&id)))
        .map(|f| f.path)
        .unwrap_or_default()
}

/// The pid is alive and is a codex process (guards against pid reuse).
fn is_alive(pid: u32) -> bool {
    native::process_name(pid).to_lowercase().starts_with("codex") && native::is_process_alive(pid)
}

// ================================================================ probe

#[derive(Clone, Debug)]
struct Rollout {
    path: String,
    mtime: DateTime<Utc>,
    size: i64,
}

/// Refresh the rollout-to-pid map. Off the UI thread: passes are budgeted and probe newest first;
/// owned files are re-verified on a slower cadence (a TUI that switches threads closes the old file
/// while the process lives on). The ownership lock is never held across a Restart Manager call.
pub fn probe() -> CodexProbeStats {
    let mut stats = CodexProbeStats { known_before: lock(&GATE).owner.len() as i32, ..Default::default() };
    let mut ps = lock(&PROBE);

    // Before the liveness check: the plan meter should show with no Codex running.
    if !ps.seeded {
        ps.seeded = true;
        seed_plan_usage();
    }

    let any_codex = native::build_process_table().values().any(|(_, name)| native::exe_stem(name).eq_ignore_ascii_case("codex"));
    if !any_codex {
        let mut g = lock(&GATE);
        g.owner.clear();
        g.sub_parent.clear();
        g.probed.clear();
        g.misses.clear();
        g.verified.clear();
        g.retry_after.clear();
        return stats;
    }

    let owned = lock(&GATE).owner.clone();
    let now = Utc::now();
    let full_scan = ps.catalog_at.is_none_or(|at| now - at > CATALOG_RESCAN);
    if full_scan {
        ps.catalog_at = Some(now);
    }
    let files = if full_scan { recent_rollouts(WINDOW_DAYS) } else { fast_rollouts(&owned) };
    stats.files = files.len() as i32;
    if files.is_empty() {
        stats.known_after = lock(&GATE).owner.len() as i32;
        return stats;
    }

    for f in &files {
        read_head(&f.path);
    }
    track_growth(&mut ps.growth, &files);

    let budget = if ps.first_pass { FIRST_PROBE_BUDGET } else { PROBE_BUDGET };

    let now = Utc::now();
    let (due, candidates) = {
        let mut g = lock(&GATE);
        let g = &mut *g;
        for path in owned.keys() {
            if was_written_since_verified(path, &g.verified, &g.grew_at) {
                g.verified.insert(path.clone(), now);
                g.misses.remove(path);
            }
        }
        let due = due_for_verification(owned.keys(), &g.verified, now);
        let candidates: Vec<(String, i64)> = files
            .iter()
            .filter(|f| !owned.contains_key(&f.path))
            .filter(|f| g.probed.get(&f.path) != Some(&f.size))
            .filter(|f| g.retry_after.get(&f.path).is_none_or(|retry| now >= *retry))
            .map(|f| (f.path.clone(), f.size))
            .collect();
        (due, candidates)
    };

    let verify_reserved = budget.min(due.len() as i32);
    let mut candidate_budget = budget - verify_reserved;
    let rm_calls = Cell::new(0);

    let mut batch = |paths: &[String]| {
        rm_calls.set(rm_calls.get() + 1);
        file_holders::query_any_owned(paths, "codex")
    };
    let mut single = |path: &str| {
        rm_calls.set(rm_calls.get() + 1);
        file_holders::query_owner(path, "codex")
    };
    let mut on_result = |path: &str, size: i64, result: &FileOwnerResult| {
        stats.record(result, false);
        let mut g = lock(&GATE);
        if !should_cache_candidate_result(result.state) {
            g.retry_after.insert(path.to_string(), now + VERIFY_INTERVAL);
            return;
        }
        g.probed.insert(path.to_string(), size);
        g.retry_after.remove(path);
        if result.state == FileOwnerState::Owned {
            g.owner.insert(path.to_string(), result.pid);
            g.misses.remove(path);
            g.verified.insert(path.to_string(), now);
        }
    };
    probe_candidates(&candidates, &mut candidate_budget, &mut batch, &mut single, &mut on_result, CANDIDATE_BATCH_SIZE);

    let mut budget = candidate_budget + verify_reserved;

    // At most eight rechecks a pass, rotating because every check is timestamped. A miss still needs
    // two checks before the session is forgotten.
    for path in &due {
        if budget <= 0 {
            break;
        }
        budget -= 1;
        rm_calls.set(rm_calls.get() + 1);
        let result = file_holders::query_owner(path, "codex");
        stats.record(&result, true);
        let mut g = lock(&GATE);
        g.verified.insert(path.clone(), now);
        if result.state == FileOwnerState::Owned {
            g.owner.insert(path.clone(), result.pid);
            g.misses.remove(path);
            continue;
        }
        let previous = g.misses.get(path).copied().unwrap_or(0);
        let (forget, next) = should_forget_after_verification(result.state, previous);
        if forget {
            g.forget(path);
            stats.forgotten += 1;
        } else if result.state == FileOwnerState::Unowned {
            g.misses.insert(path.clone(), next);
        }
    }
    stats.rm_calls = rm_calls.get();

    ps.first_pass = false;
    rebuild_subagent_map(&files, full_scan);
    if full_scan {
        prune(&mut ps.growth, &files, &owned);
    }
    stats.known_after = lock(&GATE).owner.len() as i32;
    stats
}

/// Only a confirmed unowned result advances removal; an API failure is no evidence. Returns
/// `(forget, next_misses)`.
pub fn should_forget_after_verification(state: FileOwnerState, previous_misses: i32) -> (bool, i32) {
    let next = match state {
        FileOwnerState::Owned => 0,
        FileOwnerState::Unowned => previous_misses + 1,
        FileOwnerState::Indeterminate => previous_misses,
    };
    (state == FileOwnerState::Unowned && next >= 2, next)
}

/// An inconclusive first probe must stay retryable even if the rollout never grows.
pub fn should_cache_candidate_result(state: FileOwnerState) -> bool {
    state != FileOwnerState::Indeterminate
}

pub fn was_written_since_verified(
    path: &str,
    verified: &HashMap<String, DateTime<Utc>>,
    grew_at: &HashMap<String, DateTime<Utc>>,
) -> bool {
    matches!((verified.get(path), grew_at.get(path)), (Some(v), Some(g)) if g > v)
}

pub type BatchQuery<'a> = dyn FnMut(&[String]) -> FileOwnerResult + 'a;
pub type SingleQuery<'a> = dyn FnMut(&str) -> FileOwnerResult + 'a;
pub type OnResult<'a> = dyn FnMut(&str, i64, &FileOwnerResult) + 'a;

/// Probe candidates in batches: an unowned batch clears up to `batch_size` rollouts in one call,
/// bisecting only when a live codex holds one of them.
pub fn probe_candidates(
    candidates: &[(String, i64)],
    budget: &mut i32,
    query_batch: &mut BatchQuery<'_>,
    query_single: &mut SingleQuery<'_>,
    on_result: &mut OnResult<'_>,
    batch_size: usize,
) {
    let step = batch_size.max(1);
    let mut i = 0;
    while i < candidates.len() && *budget > 0 {
        let count = step.min(candidates.len() - i);
        if !probe_slice(&candidates[i..i + count], budget, query_batch, query_single, on_result) {
            break;
        }
        i += step;
    }
}

fn probe_singly(
    slice: &[(String, i64)],
    budget: &mut i32,
    query_single: &mut SingleQuery<'_>,
    on_result: &mut OnResult<'_>,
) -> bool {
    for (path, size) in slice {
        if *budget <= 0 {
            break;
        }
        *budget -= 1;
        let single = query_single(path);
        on_result(path, *size, &single);
        if single.state == FileOwnerState::Indeterminate && single.error_stage == "start" {
            return false;
        }
    }
    true
}

fn probe_slice(
    slice: &[(String, i64)],
    budget: &mut i32,
    query_batch: &mut BatchQuery<'_>,
    query_single: &mut SingleQuery<'_>,
    on_result: &mut OnResult<'_>,
) -> bool {
    if slice.is_empty() || *budget <= 0 {
        return true;
    }
    // Batching two paths can cost three calls if either is owned; probe one or two directly.
    if slice.len() <= 2 {
        return probe_singly(slice, budget, query_single, on_result);
    }

    *budget -= 1;
    let paths: Vec<String> = slice.iter().map(|(p, _)| p.clone()).collect();
    let batch = query_batch(&paths);
    match batch.state {
        FileOwnerState::Unowned => {
            for (path, size) in slice {
                on_result(path, *size, &batch);
            }
            true
        }
        FileOwnerState::Owned => {
            let left = slice.len() / 2;
            probe_slice(&slice[..left], budget, query_batch, query_single, on_result)
                && probe_slice(&slice[left..], budget, query_batch, query_single, on_result)
        }
        FileOwnerState::Indeterminate if batch.error_stage == "start" => {
            for (path, size) in slice {
                on_result(path, *size, &batch);
            }
            false
        }
        FileOwnerState::Indeterminate => probe_singly(slice, budget, query_single, on_result),
    }
}

/// Owned rollouts not verified within [`VERIFY_INTERVAL`], in order, at most eight.
pub fn due_for_verification<'a>(
    owned: impl IntoIterator<Item = &'a String>,
    verified: &HashMap<String, DateTime<Utc>>,
    now: DateTime<Utc>,
) -> Vec<String> {
    owned
        .into_iter()
        .filter(|path| verified.get(*path).is_none_or(|at| now - *at >= VERIFY_INTERVAL))
        .take(VERIFY_PER_PASS)
        .cloned()
        .collect()
}

fn stat(path: &str) -> Option<Rollout> {
    let meta = std::fs::metadata(path).ok()?;
    meta.is_file().then_some(())?;
    Some(Rollout { path: path.to_string(), mtime: meta.modified().ok()?.into(), size: meta.len() as i64 })
}

/// The fast window's rollouts plus owned files outside it.
fn fast_rollouts(owned: &HashMap<String, u32>) -> Vec<Rollout> {
    let mut list = recent_rollouts(FAST_WINDOW_DAYS);
    let have: HashSet<String> = list.iter().map(|f| f.path.to_lowercase()).collect();
    for path in owned.keys() {
        if !have.contains(&path.to_lowercase())
            && let Some(f) = stat(path)
        {
            list.push(f);
        }
    }
    list
}

/// Drop cache entries for rollouts that left the catalog window (unless still owned); otherwise the
/// header and growth maps grow for the life of the process.
fn prune(growth: &mut HashMap<String, (i64, DateTime<Utc>)>, catalog: &[Rollout], owned: &HashMap<String, u32>) {
    let keep: HashSet<&str> = catalog.iter().map(|f| f.path.as_str()).chain(owned.keys().map(String::as_str)).collect();
    lock(&HEADS).retain(|k, _| keep.contains(k.as_str()));
    growth.retain(|k, _| keep.contains(k.as_str()));
    let mut g = lock(&GATE);
    g.grew_at.retain(|k, _| keep.contains(k.as_str()));
    g.probed.retain(|k, _| keep.contains(k.as_str()));
    g.misses.retain(|k, _| keep.contains(k.as_str()));
    g.verified.retain(|k, _| keep.contains(k.as_str()));
    g.retry_after.retain(|k, _| keep.contains(k.as_str()));
}

/// Rollout files from the last `days` day-folders, newest write first.
fn recent_rollouts(days: i64) -> Vec<Rollout> {
    let root = sessions_directory();
    let mut result = Vec::new();
    if !root.is_dir() {
        return result;
    }
    let today = Local::now().date_naive();
    for i in 0..days {
        let d = today - TimeDelta::days(i);
        let dir = root.join(d.format("%Y").to_string()).join(d.format("%m").to_string()).join(d.format("%d").to_string());
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_lowercase();
            if !(name.starts_with("rollout-") && name.ends_with(".jsonl")) {
                continue;
            }
            if let Some(f) = stat(&entry.path().to_string_lossy()) {
                result.push(f);
            }
        }
    }
    result.sort_by_key(|f| std::cmp::Reverse(f.mtime));
    result
}

/// A file seen for the first time is stamped with its mtime, not now: otherwise every rollout in the
/// window would look freshly written and every session would show phantom live subagents.
fn track_growth(growth: &mut HashMap<String, (i64, DateTime<Utc>)>, files: &[Rollout]) {
    let now = Utc::now();
    let mut seen = Vec::with_capacity(files.len());
    for f in files {
        let g = match growth.get(&f.path) {
            Some(&(size, _)) if size != f.size => (f.size, now),
            Some(&g) => g,
            None => (f.size, f.mtime),
        };
        growth.insert(f.path.clone(), g);
        seen.push((f.path.clone(), g.1));
    }
    // Merged, not replaced: a fast pass carries only the fast window's files.
    let mut g = lock(&GATE);
    for (path, at) in seen {
        g.grew_at.insert(path, at);
    }
}

/// Map every subagent rollout to its root thread; `session_id` is the root at any depth.
fn rebuild_subagent_map(files: &[Rollout], full: bool) {
    let subs: Vec<(String, String)> = {
        let heads = lock(&HEADS);
        files
            .iter()
            .filter_map(|f| heads.get(&f.path).filter(|h| h.is_subagent && !h.root_id.is_empty()).map(|h| (f.path.clone(), h.root_id.clone())))
            .collect()
    };
    let mut g = lock(&GATE);
    if full {
        g.sub_parent.clear();
    }
    g.sub_parent.extend(subs);
}

// ================================================================ parsing

fn read_head(path: &str) {
    if lock(&HEADS).contains_key(path) {
        return;
    }
    let mut head = Head::default();
    if let Ok(f) = std::fs::File::open(path) {
        let mut line = Vec::new();
        if BufReader::new(f).read_until(b'\n', &mut line).is_ok()
            && let Ok(doc) = serde_json::from_slice::<Value>(trim_line(&line))
            && let Some(p) = doc.get("payload")
        {
            head.id = str_of(p, "id");
            head.root_id = str_of(p, "session_id");
            if head.root_id.is_empty() {
                head.root_id = head.id.clone();
            }
            if head.id.is_empty() {
                head.id = head.root_id.clone();
            }
            head.cwd = clean(&str_of(p, "cwd"));
            head.version = str_of(p, "cli_version");
            head.originator = str_of(p, "originator");
            head.is_subagent = str_of(p, "thread_source") == "subagent";
            if p.pointer("/source/subagent/thread_spawn").is_some() {
                head.is_subagent = true;
            }
        }
    }
    lock(&HEADS).insert(path.to_string(), head);
}

fn trim_line(line: &[u8]) -> &[u8] {
    let line = line.strip_suffix(b"\n").unwrap_or(line);
    line.strip_suffix(b"\r").unwrap_or(line)
}

/// Codex writes extended-length paths (`\\?\C:\…`); strip the prefix for display.
fn clean(path: &str) -> String {
    path.strip_prefix(r"\\?\").unwrap_or(path).to_string()
}

/// First pass over a session reads the whole file (`turn_context` is per turn and can sit megabytes
/// back); after that an unchanged file costs a stat and a changed one a tail read.
fn enrich(details: &mut HashMap<String, Detail>, s: &mut SessionInfo) {
    let (mtime, size) = std::fs::metadata(&s.transcript_path)
        .ok()
        .filter(|m| m.is_file())
        .map(|m| (m.modified().ok(), m.len()))
        .unwrap_or((None, 0));
    let prev = details.get(&s.session_id).cloned();

    if let Some(p) = &prev
        && p.full
        && p.mtime == mtime
        && p.size == size
    {
        apply(s, p);
        return;
    }

    let mut d = Detail { mtime, size, full: true, ..prev.clone().unwrap_or_default() };
    let read_full = prev.as_ref().is_none_or(|p| !p.full);
    let ok = if read_full {
        read_all(&s.transcript_path, &mut |line| parse_line(line, &mut d))
    } else {
        match crate::session_scanner::read_tail(&s.transcript_path, 512 * 1024) {
            Some(lines) => {
                for l in &lines {
                    parse_line(l.trim_end_matches('\r'), &mut d);
                }
                true
            }
            None => false,
        }
    };
    if !ok {
        d.full = prev.as_ref().is_some_and(|p| p.full);
    }
    apply(s, &d);
    details.insert(s.session_id.clone(), d);
}

fn apply(s: &mut SessionInfo, d: &Detail) {
    s.model = d.model.clone();
    s.effort = d.effort.clone();
    s.last_tool = d.last_tool.clone();
    s.status = d.status.clone();
    s.context_tokens = d.ctx;
    s.context_window = d.window;
    s.title = d.title.clone();
    // The rollout stamps every record, so the last one is the true last activity (unlike the mtime,
    // which Windows does not refresh for a file `codex exec` holds open).
    s.updated_at = d.last_at.or(d.mtime.map(DateTime::<Utc>::from));
    s.status_updated_at = d.status_at.or(s.updated_at);
}

/// Forward scan, last write wins. Cheap string guards first: rollout lines run to ~68 KB.
fn parse_line(line: &str, d: &mut Detail) {
    if line.len() < 16 {
        return;
    }
    let stamp = line_stamp(line);
    if stamp.is_some() {
        d.last_at = stamp;
    }

    if line.contains("\"type\":\"task_started\"") {
        d.status = "busy".into();
        if stamp.is_some() {
            d.status_at = stamp;
        }
        return;
    }
    if line.contains("\"type\":\"task_complete\"") || line.contains("\"type\":\"turn_aborted\"") {
        d.status = "idle".into();
        if stamp.is_some() {
            d.status_at = stamp;
        }
        return;
    }
    if line.contains("\"type\":\"turn_context\"") {
        if let Some(p) = payload(line) {
            set_if(&mut d.model, str_of(&p, "model"));
            set_if(&mut d.effort, str_of(&p, "effort"));
        }
        return;
    }
    // A mid-thread model or effort switch: it wins over the turn_context before it.
    if line.contains("\"type\":\"thread_settings_applied\"") {
        if let Some(t) = payload(line).and_then(|p| p.get("thread_settings").cloned()) {
            set_if(&mut d.model, str_of(&t, "model"));
            set_if(&mut d.effort, str_of(&t, "reasoning_effort"));
        }
        return;
    }
    if line.contains("\"type\":\"token_count\"") {
        if let Some(p) = payload(line) {
            if let Some(info) = p.get("info") {
                // last_token_usage is this turn's prompt, what is in the window; total_token_usage
                // is cumulative for the thread.
                if let Some(last) = info.get("last_token_usage") {
                    d.ctx = num(last, "input_tokens");
                }
                let w = num(info, "model_context_window");
                if w > 0 {
                    d.window = w;
                }
            }
            if let Some(rl) = p.get("rate_limits").filter(|v| v.is_object()) {
                note_plan_usage(rl, stamp);
            }
        }
        return;
    }
    if line.contains("\"type\":\"custom_tool_call\"") || line.contains("\"type\":\"function_call\"") {
        if let Some(p) = payload(line) {
            let t = str_of(&p, "type");
            if t == "custom_tool_call" || t == "function_call" {
                set_if(&mut d.last_tool, str_of(&p, "name"));
            }
        }
        return;
    }
    if d.title.is_empty()
        && line.contains("\"type\":\"user_message\"")
        && let Some(p) = payload(line)
    {
        let m = str_of(&p, "message").replace(['\r', '\n'], " ");
        let m = m.trim();
        d.title = if m.chars().count() > 90 {
            format!("{}…", m.chars().take(90).collect::<String>().trim_end())
        } else {
            m.to_string()
        };
    }
}

fn set_if(field: &mut String, value: String) {
    if !value.is_empty() {
        *field = value;
    }
}

fn payload(line: &str) -> Option<Value> {
    let mut doc: Value = serde_json::from_str(line).ok()?;
    doc.get_mut("payload").map(Value::take)
}

const STAMP_PREFIX: &str = "{\"timestamp\":\"";

/// The record's timestamp, read off the front of the line without parsing the rest.
fn line_stamp(line: &str) -> Option<DateTime<Utc>> {
    let rest = line.strip_prefix(STAMP_PREFIX)?;
    let end = rest.find('"').filter(|e| *e > 0)?;
    parse_stamp(&rest[..end])
}

fn parse_stamp(text: &str) -> Option<DateTime<Utc>> {
    if let Ok(t) = DateTime::parse_from_rfc3339(text) {
        return Some(t.with_timezone(&Utc));
    }
    NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M:%S%.f").ok().map(|n| n.and_utc())
}

// ================================================================ plan usage

/// The account's Codex plan usage, or empty if none has been seen. Codex stamps `rate_limits` on
/// every `token_count` record, so this needs no API call and no credentials.
pub fn plan_meters() -> Vec<UsageMeter> {
    lock(&PLAN).meters.clone()
}

/// When the reading shown was written by Codex (not when it was read).
pub fn plan_updated_at() -> Option<DateTime<Utc>> {
    lock(&PLAN).at
}

pub fn plan_type() -> String {
    lock(&PLAN).plan_type.clone()
}

/// Keeps the newest reading by the record's own time: limits are per account, so every live session
/// reports the same thing and the freshest wins.
fn note_plan_usage(rl: &Value, at: Option<DateTime<Utc>>) {
    let mut plan = lock(&PLAN);
    if let (Some(at), Some(prev)) = (at, plan.at)
        && at < prev
    {
        return;
    }
    let meters = build_plan_meters(rl, at);
    if meters.is_empty() {
        return;
    }
    plan.meters = meters;
    plan.at = at;
    plan.plan_type = str_of(rl, "plan_type");
}

/// Build the meters from a `rate_limits` object's JSON.
pub fn parse_plan_usage(json: &str) -> Vec<UsageMeter> {
    match serde_json::from_str::<Value>(json) {
        Ok(v) if v.is_object() => build_plan_meters(&v, None),
        _ => Vec::new(),
    }
}

fn build_plan_meters(rl: &Value, at: Option<DateTime<Utc>>) -> Vec<UsageMeter> {
    let mut meters: Vec<UsageMeter> = ["primary", "secondary"].iter().filter_map(|n| window(rl, n)).collect();
    if meters.is_empty() {
        return meters;
    }
    // Two windows need telling apart; a lone one doesn't, and the bar is full at 460 px.
    if meters.len() > 1 {
        for m in &mut meters {
            m.label = format!("Codex {}", m.label);
        }
    } else {
        meters[0].label = "Codex".into();
    }
    let plan = str_of(rl, "plan_type");
    for m in &mut meters {
        m.note = if plan.is_empty() { "Codex".into() } else { format!("Codex {} plan", plan_name(&plan)) };
        m.read_at = at;
    }
    meters
}

fn window(rl: &Value, name: &str) -> Option<UsageMeter> {
    let w = rl.get(name).filter(|w| w.is_object())?;
    let used = w.get("used_percent").and_then(Value::as_f64)?;
    let pct = used.round() as i32;
    let resets = num(w, "resets_at");
    Some(UsageMeter {
        label: window_label(num(w, "window_minutes")),
        percent: pct.clamp(0, 100),
        // Codex reports no severity; reuse the Context % thresholds so one number means one colour.
        severity: if pct > 85 {
            "critical"
        } else if pct > 70 {
            "warning"
        } else {
            "normal"
        }
        .into(),
        resets_at: (resets > 0).then(|| DateTime::<Utc>::from_timestamp(resets, 0)).flatten(),
        ..Default::default()
    })
}

/// An unknown plan id renders as is: the set is theirs to grow.
fn plan_name(plan: &str) -> String {
    match plan.to_lowercase().as_str() {
        "prolite" => "Pro Lite".into(),
        "pro" => "Pro".into(),
        "plus" => "Plus".into(),
        "team" => "Team".into(),
        "business" => "Business".into(),
        "enterprise" => "Enterprise".into(),
        _ => plan.into(),
    }
}

fn window_label(minutes: i64) -> String {
    match minutes {
        m if m <= 0 => String::new(),
        10080 => "wk".into(),
        300 => "5h".into(),
        m if m < 1440 => format!("{}h", m / 60),
        m => format!("{}d", m / 1440),
    }
}

/// The plan limits off the newest rollouts, once, so the meter shows before Codex is next run.
fn seed_plan_usage() {
    for f in recent_rollouts(WINDOW_DAYS).iter().take(3) {
        let mut d = Detail::default();
        if let Some(lines) = crate::session_scanner::read_tail(&f.path, 256 * 1024) {
            for l in &lines {
                parse_line(l.trim_end_matches('\r'), &mut d);
            }
        }
        if !lock(&PLAN).meters.is_empty() {
            return;
        }
    }
}

// ================================================================ subagents

/// Total subagent threads, and how many grew within the last 30 s. "Grew", not "modified": Windows
/// does not refresh the mtime of a file `codex exec` holds open.
fn count_subagents(s: &mut SessionInfo, subs: &HashMap<String, String>, grew_at: &HashMap<String, DateTime<Utc>>, now: DateTime<Utc>) {
    let mut total = 0;
    let mut active = 0;
    for (path, root) in subs {
        if !root.eq_ignore_ascii_case(&s.session_id) {
            continue;
        }
        total += 1;
        if grew_at.get(path).is_some_and(|at| now - *at < SUBAGENT_ACTIVE) {
            active += 1;
        }
    }
    s.subagents_total = total;
    s.subagents_active = active;
}

// ================================================================ names

/// Thread names from `session_index.jsonl`, re-read only when the file changes. The last line for
/// an id wins (renames).
fn names(st: &mut ScanState) -> HashMap<String, String> {
    let path = index_file();
    let Some(mtime) = std::fs::metadata(&path).ok().filter(|m| m.is_file()).and_then(|m| m.modified().ok()) else {
        return st.names.clone();
    };
    if st.names_mtime == Some(mtime) {
        return st.names.clone();
    }
    let mut map = HashMap::new();
    let ok = read_all(&path.to_string_lossy(), &mut |line| {
        if line.len() < 8 {
            return;
        }
        if let Ok(r) = serde_json::from_str::<Value>(line) {
            let (id, name) = (str_of(&r, "id"), str_of(&r, "thread_name"));
            if !id.is_empty() && !name.is_empty() {
                map.insert(id, name);
            }
        }
    });
    if ok {
        st.names_mtime = Some(mtime);
        st.names = map;
    }
    st.names.clone()
}

// ================================================================ io / json helpers

/// Streams every line of a file (no whole-file buffer); false when it could not be read.
fn read_all(path: &str, each: &mut dyn FnMut(&str)) -> bool {
    let Ok(f) = std::fs::File::open(path) else { return false };
    let mut reader = BufReader::new(f);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        match reader.read_until(b'\n', &mut buf) {
            Ok(0) => return true,
            Ok(_) => each(&String::from_utf8_lossy(trim_line(&buf))),
            Err(_) => return false,
        }
    }
}

fn str_of(v: &Value, name: &str) -> String {
    v.get(name).and_then(Value::as_str).unwrap_or("").to_string()
}

fn num(v: &Value, name: &str) -> i64 {
    v.get(name).and_then(Value::as_i64).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_confirmed_unowned_result_marks_a_miss_but_retains_the_session() {
        assert_eq!(should_forget_after_verification(FileOwnerState::Unowned, 0), (false, 1));
    }

    #[test]
    fn second_confirmed_unowned_result_forgets_the_session() {
        assert_eq!(should_forget_after_verification(FileOwnerState::Unowned, 1), (true, 2));
    }

    #[test]
    fn indeterminate_result_retains_owner_and_does_not_count_as_a_miss() {
        assert_eq!(should_forget_after_verification(FileOwnerState::Indeterminate, 1), (false, 1));
    }

    #[test]
    fn owned_result_clears_an_existing_miss() {
        assert_eq!(should_forget_after_verification(FileOwnerState::Owned, 1), (false, 0));
    }

    #[test]
    fn only_conclusive_candidate_results_are_cached() {
        assert!(should_cache_candidate_result(FileOwnerState::Owned));
        assert!(should_cache_candidate_result(FileOwnerState::Unowned));
        assert!(!should_cache_candidate_result(FileOwnerState::Indeterminate));
    }

    fn rollouts(n: usize, size: impl Fn(usize) -> i64) -> Vec<(String, i64)> {
        (0..n).map(|i| (format!("rollout-{i}.jsonl"), size(i))).collect()
    }

    #[test]
    fn unowned_candidate_batch_eliminates_all_files_in_one_call_per_batch() {
        let candidates = rollouts(40, |i| 100 + i as i64);
        let mut budget = 10;
        let (batch_calls, single_calls) = (Cell::new(0), Cell::new(0));
        let mut results = HashMap::new();
        probe_candidates(
            &candidates,
            &mut budget,
            &mut |_| {
                batch_calls.set(batch_calls.get() + 1);
                FileOwnerResult::unowned()
            },
            &mut |_| {
                single_calls.set(single_calls.get() + 1);
                FileOwnerResult::unowned()
            },
            &mut |path, _, r| {
                results.insert(path.to_string(), r.clone());
            },
            32,
        );
        assert_eq!(batch_calls.get(), 2);
        assert_eq!(single_calls.get(), 0);
        assert_eq!(budget, 8);
        assert_eq!(results.len(), 40);
        assert!(results.values().all(|r| r.state == FileOwnerState::Unowned));
    }

    #[test]
    fn owned_candidate_batch_bisects_to_find_the_exact_owner_in_logarithmic_calls() {
        let candidates = rollouts(32, |i| 100 + i as i64);
        const OWNED: &str = "rollout-19.jsonl";
        let mut budget = 24;
        let (batch_calls, single_calls) = (Cell::new(0), Cell::new(0));
        let mut results = HashMap::new();
        probe_candidates(
            &candidates,
            &mut budget,
            &mut |paths| {
                batch_calls.set(batch_calls.get() + 1);
                if paths.iter().any(|p| p == OWNED) { FileOwnerResult::owned(4242) } else { FileOwnerResult::unowned() }
            },
            &mut |path| {
                single_calls.set(single_calls.get() + 1);
                if path == OWNED { FileOwnerResult::owned(4242) } else { FileOwnerResult::unowned() }
            },
            &mut |path, _, r| {
                results.insert(path.to_string(), r.clone());
            },
            32,
        );
        assert!(batch_calls.get() + single_calls.get() <= 12, "{} batch + {} single", batch_calls.get(), single_calls.get());
        assert_eq!(results.len(), 32);
        assert_eq!(results[OWNED].state, FileOwnerState::Owned);
        assert_eq!(results[OWNED].pid, 4242);
        assert_eq!(results.values().filter(|r| r.state == FileOwnerState::Unowned).count(), 31);
    }

    #[test]
    fn batch_register_error_falls_back_to_single_file_probing() {
        let candidates = rollouts(4, |i| i as i64);
        let mut budget = 10;
        let single_calls = Cell::new(0);
        let mut results = HashMap::new();
        probe_candidates(
            &candidates,
            &mut budget,
            &mut |_| FileOwnerResult::indeterminate("register", 5),
            &mut |path| {
                single_calls.set(single_calls.get() + 1);
                if path == "rollout-2.jsonl" { FileOwnerResult::owned(9001) } else { FileOwnerResult::unowned() }
            },
            &mut |path, _, r| {
                results.insert(path.to_string(), r.clone());
            },
            32,
        );
        assert_eq!(single_calls.get(), 4);
        assert_eq!(results["rollout-2.jsonl"].state, FileOwnerState::Owned);
        assert_eq!(results["rollout-2.jsonl"].pid, 9001);
    }

    #[test]
    fn restart_manager_start_failure_aborts_the_pass_without_single_file_retries() {
        let candidates = rollouts(64, |i| i as i64);
        let mut budget = 10;
        let (batch_calls, single_calls) = (Cell::new(0), Cell::new(0));
        let mut results = HashMap::new();
        probe_candidates(
            &candidates,
            &mut budget,
            &mut |_| {
                batch_calls.set(batch_calls.get() + 1);
                FileOwnerResult::indeterminate("start", 353)
            },
            &mut |_| {
                single_calls.set(single_calls.get() + 1);
                FileOwnerResult::unowned()
            },
            &mut |path, _, r| {
                results.insert(path.to_string(), r.clone());
            },
            32,
        );
        assert_eq!(batch_calls.get(), 1);
        assert_eq!(single_calls.get(), 0);
        assert_eq!(results.len(), 32);
        assert!(results.values().all(|r| r.state == FileOwnerState::Indeterminate));
    }

    #[test]
    fn growth_since_last_verification_skips_restart_manager_recheck() {
        let verified_at = DateTime::parse_from_rfc3339("2026-12-18T12:00:00Z").unwrap().with_timezone(&Utc);
        let verified = HashMap::from([("a".to_string(), verified_at)]);
        let grew_after = HashMap::from([("a".to_string(), verified_at + TimeDelta::seconds(10))]);
        let grew_before = HashMap::from([("a".to_string(), verified_at - TimeDelta::seconds(10))]);
        assert!(was_written_since_verified("a", &verified, &grew_after));
        assert!(!was_written_since_verified("a", &verified, &grew_before));
        assert!(!was_written_since_verified("missing", &verified, &grew_after));
    }

    #[test]
    fn probe_stats_summarize_restart_manager_errors_by_stage_and_code() {
        let mut stats = CodexProbeStats::default();
        assert_eq!(stats.error_summary(), "none");
        stats.record(&FileOwnerResult::indeterminate("list", 234), false);
        stats.record(&FileOwnerResult::indeterminate("list", 234), true);
        stats.record(&FileOwnerResult::indeterminate("start", 5), false);
        stats.record(&FileOwnerResult::owned(1), false);
        assert_eq!(stats.error_summary(), "list:234x2,start:5x1");
        assert_eq!((stats.candidate_checks, stats.verification_checks, stats.indeterminate, stats.owned), (3, 1, 3, 1));
    }

    #[test]
    fn known_owner_verification_is_bounded_and_rotates_to_the_remainder() {
        let now = Utc::now();
        let owners: Vec<String> = (1..=12).map(|i| format!("rollout-{i}")).collect();
        let mut verified = HashMap::new();
        let first = due_for_verification(&owners, &verified, now);
        assert_eq!(first.len(), 8);
        for p in &first {
            verified.insert(p.clone(), now);
        }
        assert_eq!(due_for_verification(&owners, &verified, now), owners[8..].to_vec());
    }

    #[test]
    fn recently_verified_owner_is_not_due_again() {
        let now = Utc::now();
        let verified = HashMap::from([("rollout".to_string(), now - VERIFY_INTERVAL + TimeDelta::seconds(1))]);
        let one = vec!["rollout".to_string()];
        assert!(due_for_verification(&one, &verified, now).is_empty());
        assert_eq!(due_for_verification(&one, &verified, now + TimeDelta::seconds(1)).len(), 1);
    }

    #[test]
    fn originator_maps_to_kind() {
        for (originator, expected) in [
            ("codex-tui", "tui"),
            ("codex_exec", "exec"),
            ("session-deck", "chat"),
            ("Session-Deck", "chat"),
            ("Claude Code", "companion"),
            ("VS Code", "companion"),
            ("", "tui"),
        ] {
            assert_eq!(kind_for(originator), expected, "{originator}");
        }
    }

    const ONE_WINDOW: &str = r#"{"limit_id":"codex","limit_name":null,
     "primary":{"used_percent":59.0,"window_minutes":10080,"resets_at":1786326217},
     "secondary":null,
     "credits":{"has_credits":false,"unlimited":false,"balance":"0"},
     "plan_type":"prolite","rate_limit_reached_type":null}"#;

    const TWO_WINDOWS: &str = r#"{"limit_id":"codex",
     "primary":{"used_percent":12.4,"window_minutes":300,"resets_at":0},
     "secondary":{"used_percent":59.0,"window_minutes":10080,"resets_at":0},
     "plan_type":"pro"}"#;

    #[test]
    fn a_single_window_is_labelled_just_codex() {
        let meters = parse_plan_usage(ONE_WINDOW);
        assert_eq!(meters.len(), 1);
        let m = &meters[0];
        assert_eq!(m.label, "Codex");
        assert_eq!(m.percent, 59);
        assert_eq!(m.note, "Codex Pro Lite plan");
        assert!(m.resets_at.is_some());
    }

    #[test]
    fn two_windows_are_distinguished_by_their_span() {
        let meters = parse_plan_usage(TWO_WINDOWS);
        assert_eq!(meters.len(), 2);
        assert_eq!(meters[0].label, "Codex 5h");
        assert_eq!(meters[1].label, "Codex wk");
        assert_eq!(meters[0].percent, 12);
    }

    #[test]
    fn severity_is_derived_because_codex_reports_none() {
        for (used, expected) in [("10.0", "normal"), ("70.0", "normal"), ("70.6", "warning"), ("85.0", "warning"), ("92.0", "critical")] {
            let json = format!("{{\"primary\":{{\"used_percent\":{used},\"window_minutes\":10080}}}}");
            let meters = parse_plan_usage(&json);
            assert_eq!(meters.len(), 1);
            assert_eq!(meters[0].severity, expected, "{used}");
        }
    }

    #[test]
    fn an_unknown_plan_id_is_shown_as_is_rather_than_dropped() {
        let meters = parse_plan_usage(r#"{"primary":{"used_percent":5,"window_minutes":10080},"plan_type":"someNewTier"}"#);
        assert_eq!(meters.len(), 1);
        assert_eq!(meters[0].note, "Codex someNewTier plan");
    }

    #[test]
    fn missing_or_unparseable_limits_yield_nothing_rather_than_a_zero_meter() {
        assert!(parse_plan_usage(r#"{"primary":null,"secondary":null}"#).is_empty());
        assert!(parse_plan_usage("{}").is_empty());
        assert!(parse_plan_usage("not json").is_empty());
        assert!(parse_plan_usage(r#"{"primary":{"window_minutes":10080}}"#).is_empty());
    }

    #[test]
    fn a_rollout_yields_model_effort_context_status_tool_and_title() {
        let mut d = Detail::default();
        for line in [
            r#"{"timestamp":"2026-12-18T12:00:00.000Z","type":"turn_context","payload":{"model":"gpt-5.5","effort":"high"}}"#,
            r#"{"timestamp":"2026-12-18T12:00:01.000Z","type":"event_msg","payload":{"type":"task_started"}}"#,
            r#"{"timestamp":"2026-12-18T12:00:02.000Z","type":"event_msg","payload":{"type":"user_message","message":"fix\nthe build"}}"#,
            r#"{"timestamp":"2026-12-18T12:00:03.000Z","type":"response_item","payload":{"type":"function_call","name":"shell"}}"#,
            r#"{"timestamp":"2026-12-18T12:00:04.000Z","type":"response_item","payload":{"type":"function_call_output","name":"ignored"}}"#,
            r#"{"timestamp":"2026-12-18T12:00:05.000Z","type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":1200},"total_token_usage":{"input_tokens":99999999},"model_context_window":272000}}}"#,
            r#"{"timestamp":"2026-12-18T12:00:06.000Z","type":"event_msg","payload":{"type":"thread_settings_applied","thread_settings":{"model":"gpt-5.5-mini","reasoning_effort":"low"}}}"#,
            r#"{"timestamp":"2026-12-18T12:00:07.000Z","type":"event_msg","payload":{"type":"task_complete"}}"#,
        ] {
            parse_line(line, &mut d);
        }
        assert_eq!((d.model.as_str(), d.effort.as_str()), ("gpt-5.5-mini", "low"));
        assert_eq!((d.ctx, d.window), (1200, 272000));
        assert_eq!(d.status, "idle");
        assert_eq!(d.last_tool, "shell");
        assert_eq!(d.title, "fix the build");
        let at = |s| Some(DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc));
        assert_eq!(d.status_at, at("2026-12-18T12:00:07Z"));
        assert_eq!(d.last_at, at("2026-12-18T12:00:07Z"));
    }

    #[test]
    fn extended_length_cwd_prefixes_are_stripped() {
        assert_eq!(clean(r"\\?\C:\Work"), r"C:\Work");
        assert_eq!(clean(r"C:\Work"), r"C:\Work");
    }
}
