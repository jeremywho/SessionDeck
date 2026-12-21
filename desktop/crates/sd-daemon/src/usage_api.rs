//! Plan usage straight from the account's usage endpoint (`UsageApi.cs`), the one call to the public
//! internet. The polling interval is ours, so staleness is measured rather than guessed.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::Value;

use crate::account_scanner::{UsageMeter, parse_api_usage};

const URL: &str = "https://api.anthropic.com/api/oauth/usage";

/// Poll interval, and the basis of the staleness threshold (two and a half of them).
pub const POLL_INTERVAL: Duration = Duration::from_secs(15 * 60);

/// Claude Code's live auth state: read for the bearer token, watched because its replacement is what
/// an account switch looks like. Never written.
pub fn credentials_file() -> PathBuf {
    crate::paths::user_home().join(".claude").join(".credentials.json")
}

/// The current usage, or `None` on any failure (expired token, offline, endpoint moved); the caller
/// falls back to the config's cache.
pub async fn fetch() -> Option<Vec<UsageMeter>> {
    if std::env::var("SD_NO_USAGE_API").as_deref() == Ok("1") {
        return None;
    }
    let token = read_access_token(&credentials_file())?;
    let client = reqwest::Client::builder().timeout(Duration::from_secs(15)).build().ok()?;
    let res = client
        .get(URL)
        .header("Authorization", format!("Bearer {token}"))
        .header("anthropic-beta", "oauth-2025-04-20")
        .header("anthropic-version", "2023-06-01")
        .header("User-Agent", "SessionDeck")
        .send()
        .await
        .ok()?;
    if !res.status().is_success() {
        return None;
    }
    parse_api_usage(&res.text().await.ok()?)
}

/// The OAuth access token, re-read on every call (Claude Code rewrites the file when it refreshes).
/// Strictly read-only: an expired token just means [`fetch`] returns `None`.
pub fn read_access_token(path: &Path) -> Option<String> {
    let text = crate::atomic_file::read_shared_string(path).ok()?;
    parse_access_token(&text)
}

pub fn parse_access_token(json: &str) -> Option<String> {
    let root: Value = serde_json::from_str(json).ok()?;
    let token = root.get("claudeAiOauth").filter(|o| o.is_object())?.get("accessToken")?.as_str()?;
    (!token.is_empty()).then(|| token.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_token_is_read_from_the_oauth_block_only() {
        assert_eq!(Some("abc".to_string()), parse_access_token(r#"{ "claudeAiOauth": { "accessToken": "abc", "refreshToken": "r" } }"#));
        assert_eq!(None, parse_access_token(r#"{ "claudeAiOauth": { "accessToken": "" } }"#));
        assert_eq!(None, parse_access_token(r#"{ "accessToken": "abc" }"#));
        assert_eq!(None, parse_access_token(r#"{ "claudeAiOauth": "abc" }"#));
        assert_eq!(None, parse_access_token("not json"));
    }

    #[test]
    fn a_missing_credentials_file_yields_no_token() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(None, read_access_token(&dir.path().join(".credentials.json")));
    }
}
