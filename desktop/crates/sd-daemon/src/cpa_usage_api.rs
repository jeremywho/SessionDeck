//! The account CPA is routing right now and its usage, from the sanitized loopback dashboard
//! (`CpaUsageApi.cs`). Sends no credentials and never opens CPA's auth files.

use std::time::Duration;

use chrono::{DateTime, Utc};
use serde_json::Value;

use crate::account_scanner::UsageMeter;
use crate::pr_source::parse_utc;

const DEFAULT_URL: &str = "http://127.0.0.1:8318/api/usage";
pub const URL_VARIABLE: &str = "SD_CPA_USAGE_URL";

/// The dashboard itself polls every 20 s; matching it shows an account switch promptly.
pub const POLL_INTERVAL: Duration = Duration::from_secs(20);

/// The dashboard tries a usage-cache refresh after two minutes; more than two missed refreshes is stale.
pub const STALE_AFTER: Duration = Duration::from_secs(5 * 60);

/// One sanitized reading from the dashboard.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CpaUsageSnapshot {
    pub account_key: String,
    pub email: String,
    pub proxy_up: bool,
    pub has_data: bool,
    pub state: String,
    pub meters: Vec<UsageMeter>,
    pub usage_fetched_at: Option<DateTime<Utc>>,
    pub binding_at: Option<DateTime<Utc>>,
    pub cache_age_at_read: chrono::Duration,
}

pub fn is_configured() -> bool {
    std::env::var(URL_VARIABLE).is_ok_and(|v| !v.trim().is_empty()) || is_cpa_base_url(std::env::var("ANTHROPIC_BASE_URL").ok().as_deref())
}

pub fn is_cpa_base_url(value: Option<&str>) -> bool {
    let Some(Ok(url)) = value.map(url::Url::parse) else { return false };
    let loopback = match url.host() {
        Some(url::Host::Domain(d)) => d.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    };
    loopback && url.port_or_known_default() == Some(8317)
}

pub async fn fetch() -> Option<CpaUsageSnapshot> {
    let url = std::env::var(URL_VARIABLE).ok().filter(|u| !u.is_empty()).unwrap_or_else(|| DEFAULT_URL.to_string());
    let client = reqwest::Client::builder().timeout(Duration::from_secs(40)).build().ok()?;
    let res = client.get(url).send().await.ok()?;
    if !res.status().is_success() {
        return None;
    }
    parse(&res.text().await.ok()?)
}

/// The dashboard row named by `serving.account`; the rest of the pool is deliberately ignored.
pub fn parse(json: &str) -> Option<CpaUsageSnapshot> {
    let root: Value = serde_json::from_str(json).ok()?;
    let serving = root.get("serving").filter(|s| s.is_object())?;
    let account = str_of(serving, "account");
    if account.is_empty() {
        return None;
    }
    let mut snapshot = CpaUsageSnapshot {
        account_key: format!("cpa:{}", account.to_lowercase()),
        email: account.clone(),
        proxy_up: bool_of(&root, "proxyUp"),
        binding_at: parse_utc(&str_of(serving, "when")),
        usage_fetched_at: parse_utc(&str_of(&root, "fetchedAt")),
        ..CpaUsageSnapshot::default()
    };
    if let Some(ms) = root.get("cacheAgeMs").and_then(Value::as_f64) {
        snapshot.cache_age_at_read = chrono::Duration::milliseconds(ms.max(0.0) as i64);
    }
    let Some(rows) = root.get("rows").and_then(Value::as_array) else { return Some(snapshot) };
    for row in rows {
        if !row.is_object() || !str_of(row, "email").eq_ignore_ascii_case(&account) {
            continue;
        }
        snapshot.has_data = bool_of(row, "hasData");
        snapshot.state = str_of(row, "state");
        let Some(meters) = row.get("meters").and_then(Value::as_array) else { return Some(snapshot) };
        for m in meters {
            let Some(used) = m.get("pct").and_then(Value::as_f64).filter(|_| m.is_object()) else { continue };
            snapshot.meters.push(UsageMeter {
                label: compact_label(&str_of(m, "label")),
                percent: (used.round() as i64).clamp(0, 100) as i32,
                severity: str_of(m, "severity"),
                note: "CPA \u{00b7} selected Claude account".into(),
                resets_at: parse_utc(&str_of(m, "resetsAt")),
                read_at: None,
            });
        }
        return Some(snapshot);
    }
    Some(snapshot)
}

pub fn compact_label(label: &str) -> String {
    if label.eq_ignore_ascii_case("5-hour") {
        return "5h".into();
    }
    if label.eq_ignore_ascii_case("Weekly (all)") {
        return "Week".into();
    }
    const PREFIX: &str = "weekly (";
    if label.len() > PREFIX.len() && label.get(..PREFIX.len()).is_some_and(|p| p.eq_ignore_ascii_case(PREFIX)) && label.ends_with(')') {
        return label[PREFIX.len()..label.len() - 1].to_string();
    }
    label.to_string()
}

fn str_of(e: &Value, name: &str) -> String {
    e.get(name).and_then(Value::as_str).unwrap_or("").to_string()
}

fn bool_of(e: &Value, name: &str) -> bool {
    e.get(name).and_then(Value::as_bool).unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    const DASHBOARD: &str = r#"
    {
      "rows": [
        {
          "email": "waiting@example.com", "priority": 20, "disabled": false, "hasData": true, "state": "healthy",
          "meters": [ { "label": "5-hour", "pct": 99, "resetsAt": null, "severity": "critical" } ]
        },
        {
          "email": "serving@example.com", "priority": 10, "disabled": false, "hasData": true, "state": "healthy",
          "meters": [
            { "label": "5-hour", "pct": 3.6, "resetsAt": "2026-08-22T20:00:00.000Z", "severity": "normal" },
            { "label": "Weekly (all)", "pct": 12, "resetsAt": "2026-08-28T20:00:00.000Z", "severity": "warning" },
            { "label": "Weekly (Fable)", "pct": 87, "resetsAt": "2026-08-28T20:00:00.000Z", "severity": "critical" }
          ]
        }
      ],
      "fetchedAt": "2026-08-22T17:30:00.000Z",
      "cacheAgeMs": 90000,
      "generatedAt": "2026-08-22T17:31:30.000Z",
      "serving": { "account": "SERVING@example.com", "when": "2026-08-22T17:00:00.000Z" },
      "proxyUp": true
    }
    "#;

    #[test]
    fn selects_only_the_account_named_by_the_current_binding() {
        let s = parse(DASHBOARD).unwrap();
        assert!(s.email.eq_ignore_ascii_case("serving@example.com"));
        assert_eq!("cpa:serving@example.com", s.account_key);
        assert!(s.proxy_up);
        assert!(s.has_data);
        assert_eq!("healthy", s.state);
        assert_eq!(chrono::Duration::seconds(90), s.cache_age_at_read);
        assert!(s.usage_fetched_at.is_some());
        assert!(s.binding_at.is_some());
        assert_eq!(vec!["5h", "Week", "Fable"], s.meters.iter().map(|m| m.label.as_str()).collect::<Vec<_>>());
        assert_eq!(vec![4, 12, 87], s.meters.iter().map(|m| m.percent).collect::<Vec<_>>());
        assert_eq!(vec!["normal", "warning", "critical"], s.meters.iter().map(|m| m.severity.as_str()).collect::<Vec<_>>());
        assert!(s.meters.iter().all(|m| m.note == "CPA \u{00b7} selected Claude account"));
        assert!(!s.meters.iter().any(|m| m.percent == 99));
    }

    #[test]
    fn a_bound_account_without_a_matching_cache_row_keeps_identity_but_has_no_data() {
        let s = parse(r#"{ "rows": [], "serving": { "account": "new@example.com", "when": "2026-08-22T17:00:00Z" }, "proxyUp": false }"#).unwrap();
        assert_eq!("new@example.com", s.email);
        assert!(!s.proxy_up);
        assert!(!s.has_data);
        assert!(s.meters.is_empty());
    }

    #[test]
    fn missing_or_invalid_binding_is_rejected() {
        for json in ["{}", "{ \"serving\": null }", "{ \"serving\": {} }", "not json"] {
            assert!(parse(json).is_none(), "{json}");
        }
    }

    #[test]
    fn detects_only_the_loopback_cpa_proxy() {
        for (url, expected) in [
            ("http://127.0.0.1:8317/", true),
            ("http://localhost:8317/v1", true),
            ("http://[::1]:8317/", true),
            ("http://127.0.0.1:8318/", false),
            ("https://api.anthropic.com/", false),
            ("not a url", false),
        ] {
            assert_eq!(expected, is_cpa_base_url(Some(url)), "{url}");
        }
        assert!(!is_cpa_base_url(None));
    }

    #[test]
    fn dashboard_labels_are_compacted_for_the_footer() {
        for (input, expected) in [("5-hour", "5h"), ("Weekly (all)", "Week"), ("Weekly (Fable)", "Fable"), ("Monthly", "Monthly")] {
            assert_eq!(expected, compact_label(input));
        }
    }
}
