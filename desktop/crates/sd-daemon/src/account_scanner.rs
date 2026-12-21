//! The signed-in account and plan-usage limits from `~/.claude.json`, a different file from
//! everything under `~/.claude/` (`AccountScanner.cs`). The usage API body has the same shape as the
//! cached `utilization` object, so one parser serves both.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

use chrono::{DateTime, Duration, Local, TimeZone, Utc};
use serde_json::Value;
use sd_protocol::UsageMeterDto;

use crate::pr_source::{json_time, parse_utc};

/// One usage limit as the server reports it. Not an enum: the set of limits is server-driven and grows.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UsageMeter {
    pub label: String,
    pub percent: i32,
    /// `normal` / `warning` / `critical`, an open set.
    pub severity: String,
    pub resets_at: Option<DateTime<Utc>>,
    /// Extra tooltip line naming where the number came from (e.g. the Codex plan).
    pub note: String,
    /// When the source wrote this reading: the Codex numbers are only as fresh as the last Codex turn.
    pub read_at: Option<DateTime<Utc>>,
}

impl UsageMeter {
    pub fn new(label: &str, percent: i32, severity: &str, note: &str) -> Self {
        Self { label: label.into(), percent, severity: severity.into(), note: note.into(), ..Self::default() }
    }

    pub fn tooltip(&self, now: DateTime<Utc>) -> String {
        let mut s = format!("{} \u{2014} {}% used", self.label, self.percent);
        if let Some(resets) = self.resets_at {
            let d = resets - now;
            let local = resets.with_timezone(&Local);
            if d.num_seconds() <= 0 {
                s.push_str("\nResetting now");
            } else if d.num_hours() < 24 {
                s.push_str(&format!("\nResets in {}h {}m ({})", d.num_hours(), d.num_minutes() % 60, local.format("%-I:%M %p")));
            } else {
                s.push_str(&format!("\nResets in {}d {}h ({})", d.num_days(), d.num_hours() % 24, local.format("%a %-I:%M %p")));
            }
        }
        if !self.note.is_empty() {
            s.push('\n');
            s.push_str(&self.note);
        }
        if let Some(read) = self.read_at {
            s.push_str(&format!("\nAs of your last Codex turn, {} ago", age_text(now - read)));
        }
        s
    }

    pub fn to_dto(&self, now: DateTime<Utc>) -> UsageMeterDto {
        UsageMeterDto {
            label: self.label.clone(),
            percent: self.percent,
            severity: self.severity.clone(),
            resets_at_utc: self.resets_at.map(json_time),
            note: self.note.clone(),
            read_at_utc: self.read_at.map(json_time),
            tooltip: self.tooltip(now),
        }
    }
}

/// Signed-in account plus the usage meters, as cached on disk by Claude Code.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AccountInfo {
    pub email: String,
    pub organization: String,
    /// Stable id of the signed-in account; addresses repeat across logins and vanish when signed out.
    pub account_uuid: String,
    pub meters: Vec<UsageMeter>,
    /// `None` when the file carried no usage cache.
    pub fetched_at: Option<DateTime<Utc>>,
}

impl AccountInfo {
    pub fn age(&self, now: DateTime<Utc>) -> Duration {
        self.fetched_at.map(|f| now - f).unwrap_or_else(Duration::zero)
    }

    pub fn age_display(&self, now: DateTime<Utc>) -> String {
        age_text(self.age(now))
    }
}

/// Coarse "how long ago", largest useful unit only.
pub fn age_text(age: Duration) -> String {
    let ms = age.num_milliseconds() as f64;
    let hours = ms / 3_600_000.0;
    let minutes = ms / 60_000.0;
    if hours >= 24.0 {
        format!("{}d", (ms / 86_400_000.0) as i64)
    } else if minutes >= 60.0 {
        format!("{}h", hours as i64)
    } else {
        format!("{}m", minutes as i64)
    }
}

pub fn config_file() -> PathBuf {
    crate::paths::user_home().join(".claude.json")
}

struct Cache {
    info: AccountInfo,
    mtime: Option<SystemTime>,
    size: u64,
}

static CACHE: Mutex<Option<Cache>> = Mutex::new(None);

/// The current account, re-parsed only when the file's mtime or size moved. A torn read (the file is
/// written non-atomically) keeps the last good parse.
pub fn read() -> AccountInfo {
    read_from(&config_file())
}

pub fn read_from(path: &Path) -> AccountInfo {
    let mut guard = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    let cached = guard.as_ref().map(|c| c.info.clone()).unwrap_or_default();
    let Ok(meta) = std::fs::metadata(path) else { return cached };
    let (mtime, size) = (meta.modified().ok(), meta.len());
    if let Some(c) = guard.as_ref()
        && c.mtime == mtime
        && c.size == size
    {
        return cached;
    }
    let Ok(text) = crate::atomic_file::read_shared_string(path) else { return cached };
    let Some(parsed) = parse(&text) else { return cached };
    *guard = Some(Cache { info: parsed.clone(), mtime, size });
    parsed
}

/// Did the signed-in account change between two readings? The first reading is not a switch;
/// signing out (a uuid going empty) is.
pub fn account_changed(previous: Option<&str>, current: &str) -> bool {
    previous.is_some_and(|p| p != current)
}

/// Parses the config text; `None` when it is not valid JSON (a torn read).
pub fn parse(json: &str) -> Option<AccountInfo> {
    let root: Value = serde_json::from_str(json).ok()?;
    let mut info = AccountInfo::default();
    if let Some(acct) = root.get("oauthAccount").filter(|a| a.is_object()) {
        info.email = str_of(acct, "emailAddress");
        info.organization = str_of(acct, "organizationName");
        info.account_uuid = str_of(acct, "accountUuid");
    }
    let Some(cache) = root.get("cachedUsageUtilization").filter(|c| c.is_object()) else {
        return Some(info);
    };
    if let Some(ms) = cache.get("fetchedAtMs").and_then(Value::as_i64) {
        info.fetched_at = Utc.timestamp_millis_opt(ms).single();
    }
    if let Some(util) = cache.get("utilization").filter(|u| u.is_object()) {
        info.meters = parse_limits(util);
    }
    Some(info)
}

/// The usage API's body; `None` unless it is a JSON object.
pub fn parse_api_usage(json: &str) -> Option<Vec<UsageMeter>> {
    let root: Value = serde_json::from_str(json).ok()?;
    root.is_object().then(|| parse_limits(&root))
}

/// The self-describing `limits` array, never the `five_hour` / `seven_day_opus` siblings: per-model
/// limits appear only here, and each carries the server's own severity.
fn parse_limits(utilization: &Value) -> Vec<UsageMeter> {
    let Some(limits) = utilization.get("limits").and_then(Value::as_array) else { return Vec::new() };
    limits
        .iter()
        .filter(|l| l.is_object())
        .map(|l| UsageMeter {
            label: label_for(&str_of(l, "kind"), l),
            percent: l.get("percent").and_then(Value::as_i64).and_then(|p| i32::try_from(p).ok()).unwrap_or(0),
            severity: str_of(l, "severity"),
            resets_at: parse_utc(&str_of(l, "resets_at")),
            ..UsageMeter::default()
        })
        .collect()
}

fn label_for(kind: &str, limit: &Value) -> String {
    match kind {
        "session" => "5h".into(),
        "weekly_all" => "Week".into(),
        "weekly_scoped" => {
            let name = limit
                .get("scope")
                .filter(|s| s.is_object())
                .and_then(|s| s.get("model"))
                .filter(|m| m.is_object())
                .map(|m| str_of(m, "display_name"))
                .unwrap_or_default();
            if name.is_empty() { "Scoped".into() } else { name }
        }
        other => other.into(),
    }
}

fn str_of(e: &Value, name: &str) -> String {
    e.get(name).and_then(Value::as_str).unwrap_or("").to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    const CONFIG: &str = r#"
    {
      "numStartups": 76,
      "oauthAccount": {
        "emailAddress": "someone@example.com",
        "organizationName": "someone@example.com's Organization",
        "organizationType": "claude_max"
      },
      "cachedUsageUtilization": {
        "fetchedAtMs": 1784727417458,
        "utilization": {
          "five_hour": { "utilization": 3 },
          "seven_day": { "utilization": 75 },
          "seven_day_opus": null,
          "seven_day_sonnet": null,
          "limits": [
            { "kind": "session", "percent": 3, "severity": "normal",
              "resets_at": "2026-07-22T18:09:59.994223+00:00", "scope": null },
            { "kind": "weekly_all", "percent": 75, "severity": "warning",
              "resets_at": "2026-07-25T22:59:59.994243+00:00", "scope": null },
            { "kind": "weekly_scoped", "percent": 100, "severity": "critical",
              "resets_at": "2026-07-25T22:59:59.994450+00:00",
              "scope": { "model": { "id": null, "display_name": "Fable" }, "surface": null } }
          ]
        }
      }
    }
    "#;

    const API_RESPONSE: &str = r#"
    {
      "five_hour": { "utilization": 6.0, "resets_at": "2026-07-22T18:09:59.703915+00:00" },
      "seven_day": { "utilization": 75.0, "resets_at": "2026-07-25T22:59:59.703935+00:00" },
      "seven_day_opus": null,
      "limits": [
        { "kind": "session", "group": "session", "percent": 6, "severity": "normal",
          "resets_at": "2026-07-22T18:09:59.703915+00:00", "scope": null, "is_active": false },
        { "kind": "weekly_all", "group": "weekly", "percent": 75, "severity": "warning",
          "resets_at": "2026-07-25T22:59:59.703935+00:00", "scope": null, "is_active": false },
        { "kind": "weekly_scoped", "group": "weekly", "percent": 100, "severity": "critical",
          "resets_at": "2026-07-25T22:59:59.704193+00:00",
          "scope": { "model": { "id": null, "display_name": "Fable" }, "surface": null },
          "is_active": true }
      ]
    }
    "#;

    fn labels(m: &[UsageMeter]) -> Vec<&str> {
        m.iter().map(|m| m.label.as_str()).collect()
    }

    #[test]
    fn reads_the_account_and_every_limit() {
        let info = parse(CONFIG).unwrap();
        assert_eq!("someone@example.com", info.email);
        assert_eq!(3, info.meters.len());
        assert_eq!(("5h", 3, "normal"), (info.meters[0].label.as_str(), info.meters[0].percent, info.meters[0].severity.as_str()));
        assert_eq!(("Week", 75, "warning"), (info.meters[1].label.as_str(), info.meters[1].percent, info.meters[1].severity.as_str()));
        assert_eq!(("Fable", 100, "critical"), (info.meters[2].label.as_str(), info.meters[2].percent, info.meters[2].severity.as_str()));
        assert!(info.meters[2].resets_at.is_some());
        assert_eq!(Utc.timestamp_millis_opt(1784727417458).single(), info.fetched_at);
    }

    #[test]
    fn torn_read_is_rejected_rather_than_half_parsed() {
        assert!(parse(&CONFIG[..CONFIG.len() / 2]).is_none());
        assert!(parse("").is_none());
    }

    #[test]
    fn account_without_a_usage_cache_still_yields_the_email() {
        let info = parse(r#"{ "oauthAccount": { "emailAddress": "someone@example.com" } }"#).unwrap();
        assert_eq!("someone@example.com", info.email);
        assert!(info.meters.is_empty());
        assert_eq!(None, info.fetched_at);
    }

    #[test]
    fn unknown_limit_kinds_survive_under_their_raw_name() {
        let info = parse(
            r#"{ "cachedUsageUtilization": { "utilization": { "limits": [
            { "kind": "monthly_something", "percent": 12, "severity": "normal" },
            { "kind": "weekly_scoped", "percent": 5, "severity": "normal", "scope": {} }
        ] } } }"#,
        )
        .unwrap();
        assert_eq!(2, info.meters.len());
        assert_eq!(("monthly_something", 12), (info.meters[0].label.as_str(), info.meters[0].percent));
        assert_eq!("Scoped", info.meters[1].label);
    }

    #[test]
    fn api_response_parses_through_the_same_path_as_the_cache() {
        let live = parse_api_usage(API_RESPONSE).unwrap();
        assert_eq!(vec!["5h", "Week", "Fable"], labels(&live));
        assert_eq!(vec![6, 75, 100], live.iter().map(|m| m.percent).collect::<Vec<_>>());
        assert_eq!(vec!["normal", "warning", "critical"], live.iter().map(|m| m.severity.as_str()).collect::<Vec<_>>());
    }

    #[test]
    fn cache_and_api_agree_on_labels_and_severities() {
        let cached = parse(CONFIG).unwrap().meters;
        let live = parse_api_usage(API_RESPONSE).unwrap();
        assert_eq!(labels(&cached), labels(&live));
        assert_eq!(
            cached.iter().map(|m| m.severity.clone()).collect::<Vec<_>>(),
            live.iter().map(|m| m.severity.clone()).collect::<Vec<_>>()
        );
    }

    #[test]
    fn api_garbage_is_rejected_rather_than_shown() {
        assert!(parse_api_usage("not json").is_none());
        assert!(parse_api_usage("").is_none());
        assert!(parse_api_usage("[1,2,3]").is_none());
        assert!(parse_api_usage("{}").unwrap().is_empty());
    }

    #[test]
    fn age_reads_in_the_largest_useful_unit() {
        let now = Utc::now();
        let at = |d: Duration| AccountInfo { fetched_at: Some(now - d), ..AccountInfo::default() }.age_display(now);
        assert_eq!("20m", at(Duration::minutes(20)));
        assert_eq!("3h", at(Duration::hours(3)));
        assert_eq!("2d", at(Duration::days(2)));
    }

    #[test]
    fn the_account_uuid_is_read_alongside_the_address() {
        let info = parse(r#"{ "oauthAccount": { "emailAddress": "someone@example.com", "accountUuid": "11111111-2222-3333-4444-555555555555" } }"#).unwrap();
        assert_eq!("11111111-2222-3333-4444-555555555555", info.account_uuid);
    }

    #[test]
    fn a_missing_account_uuid_reads_as_empty_rather_than_null() {
        assert_eq!("", parse(r#"{ "oauthAccount": {} }"#).unwrap().account_uuid);
    }

    #[test]
    fn account_switches_are_transitions_only() {
        assert!(!account_changed(None, "abc"));
        assert!(!account_changed(Some("abc"), "abc"));
        assert!(account_changed(Some("abc"), "def"));
        assert!(account_changed(Some("abc"), ""));
    }

    #[test]
    fn a_meter_tooltip_names_the_reset_the_note_and_the_reading_age() {
        let now = Utc.with_ymd_and_hms(2026, 12, 18, 12, 0, 0).unwrap();
        let m = UsageMeter {
            resets_at: Some(now + Duration::minutes(135)),
            read_at: Some(now - Duration::minutes(7)),
            ..UsageMeter::new("5h", 42, "normal", "Codex plan")
        };
        let tip = m.tooltip(now);
        assert!(tip.starts_with("5h \u{2014} 42% used\nResets in 2h 15m ("), "{tip}");
        assert!(tip.ends_with("\nCodex plan\nAs of your last Codex turn, 7m ago"), "{tip}");
        let past = UsageMeter { resets_at: Some(now - Duration::minutes(1)), ..UsageMeter::new("Week", 1, "", "") };
        assert_eq!("Week \u{2014} 1% used\nResetting now", past.tooltip(now));
    }
}
