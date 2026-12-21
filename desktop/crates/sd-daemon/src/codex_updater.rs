//! Brings the installed Codex up to the newest release before a session resumes on it
//! (`CodexUpdater.cs`). Codex records a newer release in `~/.codex/version.json` and prompts at
//! startup until someone runs `codex update`; a session restarted into that prompt exits when the
//! update is taken from there, so the update runs here first, in its own process.

use std::path::PathBuf;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};

use crate::gh_cli;
use crate::installed_versions;
use crate::paths;
use crate::pr_source::min_time;

const RETRY_AFTER: Duration = Duration::from_secs(60 * 60);
const UPDATE_TIMEOUT: Duration = Duration::from_secs(5 * 60);

static GATE: LazyLock<tokio::sync::Mutex<()>> = LazyLock::new(|| tokio::sync::Mutex::new(()));
static ATTEMPT: LazyLock<Mutex<(String, DateTime<Utc>)>> = LazyLock::new(|| Mutex::new((String::new(), min_time())));

pub fn version_file() -> PathBuf {
    paths::user_home().join(".codex").join("version.json")
}

/// The newest release the Codex TUI has seen, or empty when it has not recorded one.
pub fn latest_available() -> String {
    std::fs::read_to_string(version_file()).map(|t| parse_latest(&t)).unwrap_or_default()
}

pub fn parse_latest(json: &str) -> String {
    serde_json::from_str::<serde_json::Value>(json)
        .ok()
        .and_then(|v| v.get("latest_version").and_then(|l| l.as_str()).map(str::to_string))
        .unwrap_or_default()
}

/// The binary on disk is older than the newest release Codex knows about.
pub fn needs_update(latest: &str, installed: &str) -> bool {
    installed_versions::compare(installed, latest)
}

pub fn needs_update_now() -> bool {
    needs_update(&latest_available(), &installed_versions::codex())
}

/// True when the installed binary is current afterwards. A failed attempt for one release is not
/// retried for an hour, so a broken download does not run on every tick.
pub async fn ensure_current_async() -> bool {
    let latest = latest_available();
    if !needs_update(&latest, &installed_versions::codex()) {
        return true;
    }
    let _gate = GATE.lock().await;
    if !needs_update(&latest, &installed_versions::codex()) {
        return true;
    }
    {
        let mut attempt = ATTEMPT.lock().unwrap_or_else(|e| e.into_inner());
        let now = Utc::now();
        if attempt.0 == latest && now - attempt.1 < chrono::Duration::from_std(RETRY_AFTER).unwrap_or_default() {
            return false;
        }
        *attempt = (latest.clone(), now);
    }
    let started = Instant::now();
    let (exit, tail) = tokio::task::spawn_blocking(run_update).await.unwrap_or((-3, "update task failed".to_string()));
    let _ = tokio::task::spawn_blocking(installed_versions::requery_now).await;
    let installed_now = installed_versions::codex();
    let current = !needs_update(&latest, &installed_now);
    paths::log_perf(&format!(
        "codex-update latest={latest} exit={exit} {:.0}s installed-now={installed_now} current={current}{}",
        started.elapsed().as_secs_f64(),
        if current { String::new() } else { format!(" tail={tail}") }
    ));
    current
}

fn run_update() -> (i32, String) {
    let args = ["-NoLogo", "-NonInteractive", "-Command", "codex update"].map(String::from);
    let r = gh_cli::run_hidden(&installed_versions::resolve_powershell(), &args, None, &[], Some(UPDATE_TIMEOUT));
    if r.not_found {
        return (-1, "no process".to_string());
    }
    if r.timed_out {
        return (-2, "timed out".to_string());
    }
    (r.exit_code, tail_of(&format!("{}{}", r.stdout, r.stderr)))
}

fn tail_of(output: &str) -> String {
    let lines: Vec<&str> = output.split('\n').map(str::trim).filter(|l| !l.is_empty()).collect();
    lines[lines.len().saturating_sub(3)..].join(" | ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_latest_release_is_read_from_codex_version_file() {
        assert_eq!(
            "0.160.1",
            parse_latest("{\"latest_version\":\"0.160.1\",\"last_checked_at\":\"2026-10-06T18:34:58Z\",\"dismissed_version\":\"0.156.0\"}")
        );
        assert_eq!("", parse_latest("{\"last_checked_at\":\"2026-10-06T18:34:58Z\"}"));
        assert_eq!("", parse_latest("not json"));
    }

    #[test]
    fn an_update_is_needed_only_when_the_binary_is_older_than_the_newest_release() {
        let rows = [
            ("0.160.1", "codex-cli 0.160.0", true),
            ("0.160.1", "codex-cli 0.160.1", false),
            ("0.160.0", "codex-cli 0.160.1", false),
            ("", "codex-cli 0.160.1", false),
            ("0.160.1", "", false),
        ];
        for (latest, installed, expected) in rows {
            assert_eq!(expected, needs_update(latest, installed), "{latest} vs {installed}");
        }
    }

    #[test]
    fn the_tail_keeps_the_last_three_non_empty_lines() {
        assert_eq!("b | c | d", tail_of("a\r\n\nb\n c \nd\n"));
        assert_eq!("only", tail_of("only"));
        assert_eq!("", tail_of(""));
    }
}
