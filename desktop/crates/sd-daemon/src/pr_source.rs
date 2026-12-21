//! The `gh` user's open pull requests, read through one GraphQL search (`PrSource.cs`).

use std::collections::HashMap;
use std::time::Duration;

use chrono::{DateTime, NaiveDateTime, TimeZone, Utc};
use serde_json::Value;

use crate::gh_cli::GhResult;
use crate::types::BoxFuture;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum CiState {
    #[default]
    None,
    Pending,
    Success,
    Failure,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum PrSourceStatus {
    #[default]
    Ok,
    GhMissing,
    NotAuthenticated,
    Failed,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PrKey {
    pub repo: String,
    pub number: i32,
}

impl PrKey {
    pub fn of(repo: &str, number: i32) -> Self {
        Self { repo: repo.to_lowercase(), number }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CheckInfo {
    pub name: String,
    pub state: String,
    pub started_at: Option<DateTime<Utc>>,
    pub url: String,
}

impl CheckInfo {
    pub fn new(name: &str, state: &str, started_at: Option<DateTime<Utc>>, url: &str) -> Self {
        Self { name: name.into(), state: state.into(), started_at, url: url.into() }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PullRequest {
    pub id: String,
    pub repo: String,
    pub number: i32,
    pub title: String,
    pub url: String,
    pub is_draft: bool,
    pub created_at: DateTime<Utc>,
    pub last_commit_at: Option<DateTime<Utc>>,
    pub base_ref: String,
    pub head_ref: String,
    pub head_oid: String,
    pub is_cross_repository: bool,
    pub head_repo: String,
    pub mergeable: String,
    pub merge_state: String,
    pub review_decision: String,
    pub open_threads: i32,
    pub ci: CiState,
    pub checks: Vec<CheckInfo>,
}

impl Default for PullRequest {
    fn default() -> Self {
        Self {
            id: String::new(),
            repo: String::new(),
            number: 0,
            title: String::new(),
            url: String::new(),
            is_draft: false,
            created_at: min_time(),
            last_commit_at: None,
            base_ref: String::new(),
            head_ref: String::new(),
            head_oid: String::new(),
            is_cross_repository: false,
            head_repo: String::new(),
            mergeable: String::new(),
            merge_state: String::new(),
            review_decision: String::new(),
            open_threads: 0,
            ci: CiState::None,
            checks: Vec::new(),
        }
    }
}

impl PullRequest {
    pub fn key(&self) -> PrKey {
        PrKey::of(&self.repo, self.number)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PrSnapshot {
    pub status: PrSourceStatus,
    pub prs: Vec<PullRequest>,
    pub warnings: Vec<String>,
    pub error: String,
    pub fetched_at: DateTime<Utc>,
}

#[derive(Clone, Debug, Default)]
pub struct SearchPage {
    pub prs: Vec<PullRequest>,
    pub warnings: Vec<String>,
    pub has_data: bool,
    pub has_next_page: bool,
    pub end_cursor: Option<String>,
}

pub const SEARCH_QUERY: &str = "is:pr is:open author:@me archived:false";
const MAX_PAGES: usize = 10;

pub const QUERY: &str = r#"query($q: String!, $cursor: String) {
  search(query: $q, type: ISSUE, first: 100, after: $cursor) {
    pageInfo { hasNextPage endCursor }
    nodes {
      ... on PullRequest {
        id number title url isDraft createdAt
        repository { nameWithOwner }
        baseRefName headRefName headRefOid
        isCrossRepository headRepository { nameWithOwner }
        mergeable mergeStateStatus reviewDecision
        reviewThreads(first: 100) { nodes { isResolved } }
        commits(last: 1) { nodes { commit { committedDate statusCheckRollup { state contexts(first: 100) { nodes {
          __typename
          ... on CheckRun { name status conclusion startedAt detailsUrl }
          ... on StatusContext { context state createdAt targetUrl }
        } } } } } }
      }
    }
  }
}"#;

const FAILING_CONCLUSIONS: [&str; 5] = ["FAILURE", "TIMED_OUT", "CANCELLED", "ACTION_REQUIRED", "STARTUP_FAILURE"];

/// `DateTime.MinValue`: what a pull request without a readable `createdAt` carries.
pub fn min_time() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(1, 1, 1, 0, 0, 0).single().unwrap_or(DateTime::<Utc>::MIN_UTC)
}

/// A time as System.Text.Json writes a `DateTime`: seconds, up to seven fractional digits with
/// trailing zeros dropped, and `Z` for UTC (none for `DateTime.MinValue`, which has no kind).
pub fn json_time(t: DateTime<Utc>) -> String {
    let base = t.format("%Y-%m-%dT%H:%M:%S").to_string();
    if t == min_time() {
        return base;
    }
    let ticks = t.timestamp_subsec_nanos() / 100;
    if ticks == 0 {
        return format!("{base}Z");
    }
    let frac = format!("{ticks:07}");
    format!("{base}.{}Z", frac.trim_end_matches('0'))
}

/// `DateTime.TryParse(.., AssumeUniversal | AdjustToUniversal)` for the ISO forms GitHub and the dashboards write.
pub fn parse_utc(s: &str) -> Option<DateTime<Utc>> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    if let Ok(t) = DateTime::parse_from_rfc3339(s) {
        return Some(t.with_timezone(&Utc));
    }
    for fmt in ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%d %H:%M:%S%.f", "%Y-%m-%dT%H:%M:%S%.f%:z", "%Y-%m-%d %H:%M:%S%.f%:z"] {
        if let Ok(t) = DateTime::parse_from_str(s, fmt) {
            return Some(t.with_timezone(&Utc));
        }
        if let Ok(t) = NaiveDateTime::parse_from_str(s, fmt) {
            return Some(Utc.from_utc_datetime(&t));
        }
    }
    chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d").ok().and_then(|d| d.and_hms_opt(0, 0, 0)).map(|t| Utc.from_utc_datetime(&t))
}

pub type GhRunner<'a> = &'a (dyn Fn(Vec<String>) -> BoxFuture<'static, GhResult> + Send + Sync);

pub async fn fetch(gh: GhRunner<'_>, now_utc: DateTime<Utc>, retry_delay: Duration) -> PrSnapshot {
    let mut prs: Vec<PullRequest> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();
    let mut cursor: Option<String> = None;
    for _ in 0..MAX_PAGES {
        let mut args: Vec<String> =
            vec!["api".into(), "graphql".into(), "-f".into(), format!("query={QUERY}"), "-f".into(), format!("q={SEARCH_QUERY}")];
        if let Some(c) = &cursor {
            args.push("-f".into());
            args.push(format!("cursor={c}"));
        }
        let result = gh(args).await;
        let parsed = parse_search(&result.stdout);
        if !parsed.has_data {
            if prs.is_empty() {
                return failure(&result, now_utc);
            }
            warnings.push(format!("Only the first {} pull requests loaded", prs.len()));
            break;
        }
        prs.extend(parsed.prs);
        for w in parsed.warnings {
            if !warnings.contains(&w) {
                warnings.push(w);
            }
        }
        match parsed.end_cursor {
            Some(c) if parsed.has_next_page => cursor = Some(c),
            _ => break,
        }
    }

    let unknown: Vec<String> = prs.iter().filter(|p| p.mergeable == "UNKNOWN").map(|p| p.id.clone()).collect();
    if !unknown.is_empty() {
        if !retry_delay.is_zero() {
            tokio::time::sleep(retry_delay).await;
        }
        let retry = gh(vec!["api".into(), "graphql".into(), "-f".into(), format!("query={}", mergeability_query(&unknown))]).await;
        let states = parse_mergeability(&retry.stdout);
        for p in &mut prs {
            if let Some((m, s)) = states.get(&p.id) {
                p.mergeable = m.clone();
                p.merge_state = s.clone();
            }
        }
    }
    PrSnapshot { status: PrSourceStatus::Ok, prs, warnings, error: String::new(), fetched_at: now_utc }
}

pub fn failure(r: &GhResult, now_utc: DateTime<Utc>) -> PrSnapshot {
    let snap = |status, error: String| PrSnapshot { status, prs: Vec::new(), warnings: Vec::new(), error, fetched_at: now_utc };
    if r.not_found {
        return snap(PrSourceStatus::GhMissing, "gh was not found".into());
    }
    let err = r.stderr.trim();
    let lower = err.to_lowercase();
    if lower.contains("gh auth login") || lower.contains("not logged in") {
        return snap(PrSourceStatus::NotAuthenticated, first_line(err));
    }
    let message = if !err.is_empty() {
        first_line(err)
    } else if r.timed_out {
        "gh timed out".into()
    } else {
        format!("gh exited with code {}", r.exit_code)
    };
    snap(PrSourceStatus::Failed, message)
}

fn first_line(s: &str) -> String {
    s.split('\n').next().unwrap_or("").trim().to_string()
}

pub fn parse_search(json: &str) -> SearchPage {
    if json.trim().is_empty() {
        return SearchPage::default();
    }
    let Ok(root) = serde_json::from_str::<Value>(json) else {
        return SearchPage::default();
    };
    let mut warnings = Vec::new();
    if let Some(errors) = arr(&root, "errors") {
        for e in errors {
            let m = str_of(e, "message");
            if !m.is_empty() && !warnings.contains(&m) {
                warnings.push(m);
            }
        }
    }
    let Some(search) = obj(&root, "data").and_then(|d| obj(d, "search")) else {
        return SearchPage { warnings, ..SearchPage::default() };
    };
    let mut prs = Vec::new();
    if let Some(nodes) = arr(search, "nodes") {
        for n in nodes {
            if n.is_object() && n.get("number").and_then(Value::as_i64).is_some_and(|v| i32::try_from(v).is_ok()) {
                prs.push(parse_pr(n));
            }
        }
    }
    let mut next = false;
    let mut cursor = None;
    if let Some(info) = obj(search, "pageInfo") {
        next = info.get("hasNextPage") == Some(&Value::Bool(true));
        let c = str_of(info, "endCursor");
        if !c.is_empty() {
            cursor = Some(c);
        }
    }
    SearchPage { prs, warnings, has_data: true, has_next_page: next, end_cursor: cursor }
}

fn parse_pr(n: &Value) -> PullRequest {
    let commit = obj(n, "commits").and_then(|c| arr(c, "nodes")).and_then(|a| a.first()).and_then(|c| obj(c, "commit"));
    let rollup = commit.and_then(|c| obj(c, "statusCheckRollup"));
    let mut checks = Vec::new();
    if let Some(nodes) = rollup.and_then(|r| obj(r, "contexts")).and_then(|c| arr(c, "nodes")) {
        checks.extend(nodes.iter().filter_map(check));
    }
    let open = obj(n, "reviewThreads")
        .and_then(|rt| arr(rt, "nodes"))
        .map(|t| t.iter().filter(|t| t.is_object() && t.get("isResolved") == Some(&Value::Bool(false))).count() as i32)
        .unwrap_or(0);
    PullRequest {
        id: str_of(n, "id"),
        repo: obj(n, "repository").map(|r| str_of(r, "nameWithOwner")).unwrap_or_default(),
        number: n.get("number").and_then(Value::as_i64).unwrap_or(0) as i32,
        title: str_of(n, "title"),
        url: str_of(n, "url"),
        is_draft: n.get("isDraft") == Some(&Value::Bool(true)),
        created_at: time_of(n, "createdAt").unwrap_or_else(min_time),
        last_commit_at: commit.and_then(|c| time_of(c, "committedDate")),
        base_ref: str_of(n, "baseRefName"),
        head_ref: str_of(n, "headRefName"),
        head_oid: str_of(n, "headRefOid"),
        is_cross_repository: n.get("isCrossRepository") == Some(&Value::Bool(true)),
        head_repo: obj(n, "headRepository").map(|r| str_of(r, "nameWithOwner")).unwrap_or_default(),
        mergeable: str_of(n, "mergeable"),
        merge_state: str_of(n, "mergeStateStatus"),
        review_decision: str_of(n, "reviewDecision"),
        open_threads: open,
        ci: match rollup {
            None => CiState::None,
            Some(r) => match str_of(r, "state").as_str() {
                "SUCCESS" => CiState::Success,
                "FAILURE" | "ERROR" => CiState::Failure,
                "PENDING" | "EXPECTED" => CiState::Pending,
                _ => CiState::None,
            },
        },
        checks,
    }
}

fn check(n: &Value) -> Option<CheckInfo> {
    match str_of(n, "__typename").as_str() {
        "CheckRun" => {
            let state = if str_of(n, "status") != "COMPLETED" {
                "pending"
            } else if FAILING_CONCLUSIONS.contains(&str_of(n, "conclusion").as_str()) {
                "failure"
            } else {
                "success"
            };
            Some(CheckInfo::new(&str_of(n, "name"), state, time_of(n, "startedAt"), &str_of(n, "detailsUrl")))
        }
        "StatusContext" => {
            let s = str_of(n, "state");
            let state = match s.as_str() {
                "FAILURE" | "ERROR" => "failure",
                "PENDING" | "EXPECTED" => "pending",
                _ => "success",
            };
            Some(CheckInfo::new(&str_of(n, "context"), state, time_of(n, "createdAt"), &str_of(n, "targetUrl")))
        }
        _ => None,
    }
}

pub fn mergeability_query(ids: &[String]) -> String {
    let parts: Vec<String> = ids
        .iter()
        .enumerate()
        .map(|(i, id)| {
            let quoted = serde_json::to_string(id).unwrap_or_else(|_| "\"\"".into());
            format!("n{i}: node(id: {quoted}) {{ ... on PullRequest {{ id mergeable mergeStateStatus }} }}")
        })
        .collect();
    format!("query {{ {} }}", parts.join(" "))
}

pub fn parse_mergeability(json: &str) -> HashMap<String, (String, String)> {
    let mut map = HashMap::new();
    if let Ok(root) = serde_json::from_str::<Value>(json)
        && let Some(Value::Object(data)) = obj(&root, "data")
    {
        for v in data.values() {
            let id = str_of(v, "id");
            if v.is_object() && !id.is_empty() {
                map.insert(id, (str_of(v, "mergeable"), str_of(v, "mergeStateStatus")));
            }
        }
    }
    map
}

fn obj<'a>(e: &'a Value, name: &str) -> Option<&'a Value> {
    e.get(name).filter(|v| v.is_object())
}

fn arr<'a>(e: &'a Value, name: &str) -> Option<&'a Vec<Value>> {
    e.get(name).and_then(Value::as_array)
}

fn str_of(e: &Value, name: &str) -> String {
    e.get(name).and_then(Value::as_str).unwrap_or("").to_string()
}

fn time_of(e: &Value, name: &str) -> Option<DateTime<Utc>> {
    parse_utc(&str_of(e, name))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 9, 29, 12, 0, 0).unwrap()
    }

    const PAGE: &str = r#"
        {"data":{"search":{"pageInfo":{"hasNextPage":false,"endCursor":"Y3Vyc29yOjM="},"nodes":[
         {"id":"PR_a1","number":101,"title":"Add the widget","url":"https://github.com/acme/web/pull/101","isDraft":false,"createdAt":"2026-09-20T10:00:00Z",
          "repository":{"nameWithOwner":"acme/web"},"baseRefName":"main","headRefName":"widget","headRefOid":"aaa111",
          "isCrossRepository":false,"headRepository":{"nameWithOwner":"acme/web"},
          "mergeable":"MERGEABLE","mergeStateStatus":"BLOCKED","reviewDecision":"REVIEW_REQUIRED",
          "reviewThreads":{"nodes":[{"isResolved":true},{"isResolved":false}]},
          "commits":{"nodes":[{"commit":{"committedDate":"2026-09-28T09:00:00Z","statusCheckRollup":{"state":"FAILURE","contexts":{"nodes":[
            {"__typename":"CheckRun","name":"build","status":"COMPLETED","conclusion":"FAILURE","startedAt":"2026-09-28T09:01:00Z","detailsUrl":"https://ci.example/run/1"},
            {"__typename":"CheckRun","name":"lint","status":"IN_PROGRESS","conclusion":null,"startedAt":"2026-09-28T09:02:00Z","detailsUrl":"https://ci.example/run/2"},
            {"__typename":"StatusContext","context":"ci/external","state":"SUCCESS","createdAt":"2026-09-28T09:03:00Z","targetUrl":"https://ci.example/s/3"}]}}}}]}},
         {"id":"PR_a2","number":102,"title":"Widget follow-up","url":"https://github.com/acme/web/pull/102","isDraft":true,"createdAt":"2026-09-21T10:00:00Z",
          "repository":{"nameWithOwner":"acme/web"},"baseRefName":"widget","headRefName":"widget-2","headRefOid":"bbb222",
          "isCrossRepository":true,"headRepository":{"nameWithOwner":"me/web"},
          "mergeable":"UNKNOWN","mergeStateStatus":"UNKNOWN","reviewDecision":null,
          "reviewThreads":{"nodes":[]},
          "commits":{"nodes":[{"commit":{"committedDate":"2026-09-22T09:00:00Z","statusCheckRollup":null}}]}},
         {}
        ]}}}
        "#;

    struct FakeGh {
        results: Mutex<Vec<GhResult>>,
        calls: Mutex<Vec<Vec<String>>>,
    }

    impl FakeGh {
        fn new(results: Vec<GhResult>) -> Arc<Self> {
            Arc::new(Self { results: Mutex::new(results.into_iter().rev().collect()), calls: Mutex::new(Vec::new()) })
        }

        fn runner(self: &Arc<Self>) -> impl Fn(Vec<String>) -> BoxFuture<'static, GhResult> + Send + Sync + 'static {
            let me = self.clone();
            move |args| {
                me.calls.lock().unwrap().push(args);
                let r = me.results.lock().unwrap().pop().expect("an answer queued for every call");
                Box::pin(async move { r })
            }
        }
    }

    fn err(code: i32, stdout: &str, stderr: &str) -> GhResult {
        GhResult { exit_code: code, stdout: stdout.into(), stderr: stderr.into(), ..GhResult::default() }
    }

    #[test]
    fn a_search_page_parses_every_field_the_board_uses() {
        let page = parse_search(PAGE);
        assert!(page.has_data);
        assert_eq!(vec![101, 102], page.prs.iter().map(|p| p.number).collect::<Vec<_>>());
        let a = &page.prs[0];
        assert_eq!(
            ("PR_a1", "acme/web", "Add the widget", false, "main", "widget", "aaa111"),
            (a.id.as_str(), a.repo.as_str(), a.title.as_str(), a.is_draft, a.base_ref.as_str(), a.head_ref.as_str(), a.head_oid.as_str())
        );
        assert_eq!(
            ("MERGEABLE", "BLOCKED", "REVIEW_REQUIRED", 1, CiState::Failure),
            (a.mergeable.as_str(), a.merge_state.as_str(), a.review_decision.as_str(), a.open_threads, a.ci)
        );
        assert_eq!(Utc.with_ymd_and_hms(2026, 9, 20, 10, 0, 0).unwrap(), a.created_at);
        assert_eq!(Some(Utc.with_ymd_and_hms(2026, 9, 28, 9, 0, 0).unwrap()), a.last_commit_at);
        assert_eq!(
            vec![("build", "failure"), ("lint", "pending"), ("ci/external", "success")],
            a.checks.iter().map(|c| (c.name.as_str(), c.state.as_str())).collect::<Vec<_>>()
        );
        let b = &page.prs[1];
        assert_eq!(
            (true, "UNKNOWN", "", CiState::None, 0, 0),
            (b.is_draft, b.mergeable.as_str(), b.review_decision.as_str(), b.ci, b.checks.len(), b.open_threads)
        );
        assert_eq!(PrKey::of("ACME/web", 101), a.key());
        assert_eq!(
            (false, "acme/web", true, "me/web"),
            (a.is_cross_repository, a.head_repo.as_str(), b.is_cross_repository, b.head_repo.as_str())
        );
        assert!(QUERY.contains("isCrossRepository headRepository { nameWithOwner }"));
    }

    #[tokio::test]
    async fn partial_results_with_an_error_show_what_came_back_and_warn() {
        let partial = r#"
            {"data":{"search":{"pageInfo":{"hasNextPage":false,"endCursor":null},"nodes":[
             {"id":"PR_x","number":5,"title":"x","url":"u","isDraft":false,"createdAt":"2026-09-20T10:00:00Z","repository":{"nameWithOwner":"acme/api"},
              "baseRefName":"main","headRefName":"x","headRefOid":"o","mergeable":"MERGEABLE","mergeStateStatus":"CLEAN","reviewDecision":null,
              "reviewThreads":{"nodes":[]},"commits":{"nodes":[]}}]}},
             "errors":[{"message":"Resource protected by organization SAML enforcement."}]}
            "#;
        let gh = FakeGh::new(vec![err(1, partial, "gh: Resource protected by organization SAML enforcement.\n")]);
        let snap = fetch(&gh.runner(), now(), Duration::ZERO).await;
        assert_eq!((PrSourceStatus::Ok, 1), (snap.status, snap.prs.len()));
        assert!(snap.warnings.iter().any(|w| w.contains("SAML")));
    }

    #[tokio::test]
    async fn gh_missing_is_reported_as_such() {
        let gh = FakeGh::new(vec![GhResult::missing()]);
        assert_eq!(PrSourceStatus::GhMissing, fetch(&gh.runner(), now(), Duration::ZERO).await.status);
    }

    #[tokio::test]
    async fn signed_out_gh_is_reported_as_such() {
        let gh = FakeGh::new(vec![err(4, "", "To get started with GitHub CLI, please run:  gh auth login\n")]);
        assert_eq!(PrSourceStatus::NotAuthenticated, fetch(&gh.runner(), now(), Duration::ZERO).await.status);
    }

    #[tokio::test]
    async fn any_other_failure_carries_the_first_line_of_the_error() {
        let gh = FakeGh::new(vec![err(1, "", "error connecting to api.github.com\ncheck your internet connection\n")]);
        let snap = fetch(&gh.runner(), now(), Duration::ZERO).await;
        assert_eq!(
            (PrSourceStatus::Failed, "error connecting to api.github.com", now()),
            (snap.status, snap.error.as_str(), snap.fetched_at)
        );
    }

    #[tokio::test]
    async fn pages_are_followed_with_the_cursor() {
        let first = PAGE.replace("\"hasNextPage\":false,\"endCursor\":\"Y3Vyc29yOjM=\"", "\"hasNextPage\":true,\"endCursor\":\"c1\"");
        let second = r#"{"data":{"search":{"pageInfo":{"hasNextPage":false,"endCursor":null},"nodes":[]}}}"#;
        let gh = FakeGh::new(vec![GhResult::ok(first), GhResult::ok(second), GhResult::ok(r#"{"data":{}}"#)]);
        let snap = fetch(&gh.runner(), now(), Duration::ZERO).await;
        assert_eq!(2, snap.prs.len());
        let calls = gh.calls.lock().unwrap();
        assert!(calls[1].contains(&"cursor=c1".to_string()));
        assert!(!calls[0].iter().any(|a| a.starts_with("cursor=")));
    }

    #[tokio::test]
    async fn unknown_mergeability_is_read_again_once() {
        let gh = FakeGh::new(vec![
            GhResult::ok(PAGE),
            GhResult::ok(r#"{"data":{"n0":{"id":"PR_a2","mergeable":"CONFLICTING","mergeStateStatus":"DIRTY"}}}"#),
        ]);
        let snap = fetch(&gh.runner(), now(), Duration::ZERO).await;
        assert_eq!(("CONFLICTING", "DIRTY"), (snap.prs[1].mergeable.as_str(), snap.prs[1].merge_state.as_str()));
        let calls = gh.calls.lock().unwrap();
        assert_eq!(2, calls.len());
        assert!(calls[1].join(" ").contains("n0: node(id: \"PR_a2\")"));
    }

    #[test]
    fn times_are_written_as_system_text_json_writes_them() {
        assert_eq!("2026-09-20T10:00:00Z", json_time(Utc.with_ymd_and_hms(2026, 9, 20, 10, 0, 0).unwrap()));
        let t = DateTime::parse_from_rfc3339("2026-12-18T09:00:00.1234567Z").unwrap().with_timezone(&Utc);
        assert_eq!("2026-12-18T09:00:00.1234567Z", json_time(t));
        let t = DateTime::parse_from_rfc3339("2026-12-18T09:00:00.5Z").unwrap().with_timezone(&Utc);
        assert_eq!("2026-12-18T09:00:00.5Z", json_time(t));
        assert_eq!("0001-01-01T00:00:00", json_time(min_time()));
        assert_eq!(Some(Utc.with_ymd_and_hms(2026, 11, 28, 21, 4, 5).unwrap()), parse_utc("2026-11-28T21:04:05"));
        assert_eq!(None, parse_utc("not a time"));
    }
}
