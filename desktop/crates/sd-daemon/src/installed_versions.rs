//! The CLI versions installed on this machine, as the shell that launches sessions would resolve
//! them (`InstalledVersions.cs`). A running session that reports an older version than this has had
//! its CLI updated underneath it, and only a restart picks the new one up.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use regex::Regex;

use crate::gh_cli;
use crate::paths;
use crate::pr_source::min_time;
use crate::types::SessionProvider;

static VERSION_PATTERN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\d+\.\d+\.\d+").expect("version pattern"));

struct State {
    claude: String,
    codex: String,
    checked_at: DateTime<Utc>,
}

static STATE: LazyLock<Mutex<State>> =
    LazyLock::new(|| Mutex::new(State { claude: String::new(), codex: String::new(), checked_at: min_time() }));
static RUNNING: AtomicBool = AtomicBool::new(false);
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

type Handler = Arc<dyn Fn() + Send + Sync>;
static SUBSCRIBERS: LazyLock<Mutex<HashMap<u64, Handler>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

const QUERY_TIMEOUT: Duration = Duration::from_secs(30);

pub fn claude() -> String {
    STATE.lock().unwrap_or_else(|e| e.into_inner()).claude.clone()
}

pub fn codex() -> String {
    STATE.lock().unwrap_or_else(|e| e.into_inner()).codex.clone()
}

pub fn checked_at() -> DateTime<Utc> {
    STATE.lock().unwrap_or_else(|e| e.into_inner()).checked_at
}

/// Called off the caller's thread whenever either version differs from the previous check.
pub fn subscribe(handler: impl Fn() + Send + Sync + 'static) -> u64 {
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    SUBSCRIBERS.lock().unwrap_or_else(|e| e.into_inner()).insert(id, Arc::new(handler));
    id
}

pub fn unsubscribe(id: u64) {
    SUBSCRIBERS.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
}

/// Only Claude and Codex are probed; the other providers report nothing, so they are never behind.
pub fn for_provider(provider: SessionProvider) -> String {
    match provider {
        SessionProvider::Codex => codex(),
        SessionProvider::Claude => claude(),
        _ => String::new(),
    }
}

pub fn is_behind(provider: SessionProvider, running: &str) -> bool {
    compare(running, &for_provider(provider))
}

/// True when `running` is an older `major.minor.patch` than `installed`.
pub fn compare(running: &str, installed: &str) -> bool {
    if installed.is_empty() || running.is_empty() {
        return false;
    }
    let (Some(r), Some(i)) = (VERSION_PATTERN.find(running), VERSION_PATTERN.find(installed)) else {
        return false;
    };
    match (parse_version(r.as_str()), parse_version(i.as_str())) {
        (Some(rv), Some(iv)) => rv < iv,
        _ => false,
    }
}

fn parse_version(s: &str) -> Option<[i32; 3]> {
    let mut parts = s.split('.');
    let mut out = [0i32; 3];
    for slot in &mut out {
        *slot = parts.next()?.parse().ok()?;
    }
    Some(out)
}

pub fn refresh() {
    if RUNNING.swap(true, Ordering::AcqRel) {
        return;
    }
    let spawned = std::thread::Builder::new().name("installed-versions".into()).spawn(|| {
        requery_now();
        RUNNING.store(false, Ordering::Release);
    });
    if spawned.is_err() {
        RUNNING.store(false, Ordering::Release);
    }
}

/// Queries both CLIs on the calling thread, for a caller that must know the answer before going on.
pub fn requery_now() {
    let claude_now = query("claude");
    let codex_now = query("codex");
    apply(claude_now, codex_now, Utc::now());
}

fn apply(claude_now: String, codex_now: String, now: DateTime<Utc>) -> bool {
    let (changed, line) = {
        let mut s = STATE.lock().unwrap_or_else(|e| e.into_inner());
        let changed = claude_now != s.claude || codex_now != s.codex;
        if !claude_now.is_empty() {
            s.claude = claude_now;
        }
        if !codex_now.is_empty() {
            s.codex = codex_now;
        }
        s.checked_at = now;
        (changed, format!("installed-versions claude={} codex={}{}", s.claude, s.codex, if changed { " changed" } else { "" }))
    };
    paths::log_perf(&line);
    if changed {
        let handlers: Vec<Handler> = SUBSCRIBERS.lock().unwrap_or_else(|e| e.into_inner()).values().cloned().collect();
        for h in handlers {
            if let Err(e) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| h())) {
                paths::log_error(&format!("installed-versions handler panicked: {:?}", e.downcast_ref::<&str>()));
            }
        }
    }
    changed
}

/// Runs `<cli> --version` under the same PowerShell the hosts use, so the same profile and PATH apply.
fn query(cli: &str) -> String {
    let started = Instant::now();
    let args = ["-NoLogo", "-NonInteractive", "-Command", &format!("{cli} --version")].map(String::from);
    let r = gh_cli::run_hidden(&resolve_powershell(), &args, None, &[], Some(QUERY_TIMEOUT));
    if r.not_found || r.timed_out {
        paths::log_error(&format!("installed-versions {cli}: {} after {:?}", if r.timed_out { "timed out" } else { "no shell" }, started.elapsed()));
        return String::new();
    }
    VERSION_PATTERN.find(&r.stdout).map(|m| m.as_str().to_string()).unwrap_or_default()
}

/// `SessionLauncher.ResolvePowerShell`: an absolute PowerShell 7 path, else built-in Windows PowerShell,
/// because a daemon can inherit a stale PATH that has no `pwsh` on it.
pub fn resolve_powershell() -> String {
    let env = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty());
    for root in [env("ProgramFiles"), env("ProgramW6432")].into_iter().flatten() {
        let p = std::path::Path::new(&root).join("PowerShell").join("7").join("pwsh.exe");
        if p.is_file() {
            return p.to_string_lossy().into_owned();
        }
    }
    if let Some(windir) = env("SystemRoot").or_else(|| env("windir")) {
        let p = std::path::Path::new(&windir).join("System32").join("WindowsPowerShell").join("v1.0").join("powershell.exe");
        if p.is_file() {
            return p.to_string_lossy().into_owned();
        }
    }
    "pwsh.exe".to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn behind_only_when_running_is_older_than_installed() {
        let rows = [
            ("2.0.1", "2.0.2", true),
            ("2.0.2", "2.0.2", false),
            ("2.0.3", "2.0.2", false),
            ("1.9.9 (Claude Code)", "2.0.0", true),
            ("codex-cli 0.156.0", "0.157.0", true),
            ("", "2.0.2", false),
            ("2.0.1", "", false),
            ("garbage", "2.0.2", false),
        ];
        for (running, installed, expected) in rows {
            assert_eq!(expected, compare(running, installed), "{running} vs {installed}");
        }
    }

    #[test]
    fn components_compare_as_numbers_not_text() {
        assert!(compare("2.0.9", "2.0.10"));
        assert!(!compare("2.0.10", "2.0.9"));
    }

    #[test]
    fn providers_that_are_not_probed_are_never_behind() {
        assert_eq!("", for_provider(SessionProvider::Agy));
        assert!(!is_behind(SessionProvider::Agy, "0.0.1"));
    }
}
