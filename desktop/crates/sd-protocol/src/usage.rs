use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct UsageMeterDto {
    pub label: String,
    pub percent: i32,
    pub severity: String,
    pub resets_at_utc: Option<String>,
    pub note: String,
    pub read_at_utc: Option<String>,
    pub tooltip: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct UsageSnapshot {
    /// `none`, `api`, `cache` or `cpa`.
    pub source: String,
    pub email: String,
    pub organization: String,
    pub account_uuid: String,
    pub state_label: String,
    pub is_stale: bool,
    pub proxy_up: bool,
    pub fetched_at_utc: Option<String>,
    pub meters: Vec<UsageMeterDto>,
}

impl Default for UsageSnapshot {
    fn default() -> Self {
        Self {
            source: "none".into(),
            email: String::new(),
            organization: String::new(),
            account_uuid: String::new(),
            state_label: String::new(),
            is_stale: false,
            proxy_up: false,
            fetched_at_utc: None,
            meters: Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::round_trip;

    #[test]
    fn usage_snapshot_with_meters() {
        let json = r#"{
  "source": "api",
  "email": "someone@example.com",
  "organization": "Example Org",
  "accountUuid": "5d1c4a52-0f0e-4f33-9d55-2b2f7d0f3a11",
  "stateLabel": "",
  "isStale": false,
  "proxyUp": false,
  "fetchedAtUtc": "2026-12-18T08:45:00Z",
  "meters": [
    {"label":"5h","percent":42,"severity":"normal","resetsAtUtc":"2026-12-18T11:00:00Z","note":"","readAtUtc":"2026-12-18T08:45:00Z","tooltip":"Resets in 2h 15m"},
    {"label":"Codex 5h","percent":88,"severity":"critical","resetsAtUtc":null,"note":"","readAtUtc":null,"tooltip":""}
  ]
}"#;
        let u: UsageSnapshot = round_trip(json);
        assert_eq!(u.meters.len(), 2);
        assert_eq!(u.meters[0].percent, 42);
        assert!(u.meters[1].resets_at_utc.is_none());
    }

    #[test]
    fn empty_usage_snapshot_matches_csharp_empty() {
        let json = r#"{"source":"none","email":"","organization":"","accountUuid":"","stateLabel":"","isStale":false,"proxyUp":false,"fetchedAtUtc":null,"meters":[]}"#;
        let u: UsageSnapshot = round_trip(json);
        assert_eq!(u, UsageSnapshot::default());
    }
}
