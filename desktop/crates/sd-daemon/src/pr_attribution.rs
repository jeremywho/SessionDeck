//! Which live session is working on which open pull request, read from the tool calls in its
//! transcript tail (`PrAttribution.cs`). A heuristic: three hits among the last hundred calls.

use std::collections::{HashMap, HashSet};
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::LazyLock;

use chrono::{DateTime, Utc};
use regex::Regex;
use serde_json::Value;

use crate::pr_source::{PrKey, PullRequest, min_time, parse_utc};
use crate::types::{PrSessionSource, SessionProvider};
use crate::worktree_index::Worktree;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolCall {
    pub text: String,
    pub at: DateTime<Utc>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentLink {
    pub pr: PrKey,
    pub session_id: String,
    pub count: i32,
    pub last_hit: DateTime<Utc>,
    pub via_codex: bool,
    pub evidence: String,
}

#[derive(Clone, Debug, Default)]
pub struct PrTargets {
    /// Normalized, drive-less worktree paths, longest first, with the PR and the folder's name.
    pub worktrees: Vec<(String, PrKey, String)>,
    pub open: HashSet<PrKey>,
    pub by_number: HashMap<i32, Vec<PrKey>>,
}

impl PrTargets {
    pub fn from(prs: &[PullRequest], worktrees: &[Worktree]) -> Self {
        let mut needles: Vec<(String, PrKey, String)> = Vec::new();
        for pr in prs {
            for w in worktrees.iter().filter(|w| w.matches(pr)) {
                for path in [&w.path, &w.canonical_path] {
                    let needle = without_drive(&normalize(path)).trim_end_matches('/').to_string();
                    let trimmed = path.trim_end_matches(['\\', '/']);
                    let folder = trimmed.rsplit(['\\', '/']).next().unwrap_or("").to_string();
                    let entry = (needle, pr.key(), folder);
                    if !needles.contains(&entry) {
                        needles.push(entry);
                    }
                }
            }
        }
        needles.sort_by_key(|n| std::cmp::Reverse(n.0.len()));
        let mut by_number: HashMap<i32, Vec<PrKey>> = HashMap::new();
        for p in prs {
            by_number.entry(p.number).or_default().push(p.key());
        }
        Self { worktrees: needles, open: prs.iter().map(PullRequest::key).collect(), by_number }
    }
}

pub const WINDOW: usize = 100;
pub const THRESHOLD: i32 = 3;
pub const SUBAGENT_WINDOW_HOURS: i64 = 2;

static PULL_LINK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"github\.com/([a-z0-9_.-]+)/([a-z0-9_.-]+)/pull/(\d+)").expect("valid regex"));
static API_PULL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"repos/([a-z0-9_.-]+)/([a-z0-9_.-]+)/(?:pulls|issues)/(\d+)").expect("valid regex"));
static GH_PR: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\bgh\s+pr\s+[a-z-]+\s+#?(\d+)\b").expect("valid regex"));
static REPO_FLAG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?:--repo|-r)[\s=]+([a-z0-9_.-]+/[a-z0-9_.-]+)").expect("valid regex"));
const COMMAND_SEPARATORS: [&str; 4] = ["&&", ";", "|", "\n"];

/// Lowercase, with every run of `\` and `/` folded to one `/`.
pub fn normalize(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut slash = false;
    for c in s.chars() {
        if c == '\\' || c == '/' {
            if !slash {
                out.push('/');
            }
            slash = true;
            continue;
        }
        slash = false;
        out.extend(c.to_lowercase());
    }
    out
}

pub fn without_drive(normalized: &str) -> &str {
    let mut chars = normalized.chars();
    match (chars.next(), chars.next()) {
        (Some(d), Some(':')) if d.is_alphabetic() => &normalized[d.len_utf8() + 1..],
        _ => normalized,
    }
}

pub fn tool_calls<'a>(lines: impl IntoIterator<Item = &'a str>) -> Vec<ToolCall> {
    let mut calls = Vec::new();
    for line in lines {
        if !line.contains("\"tool_use\"") && !line.contains("_call\"") {
            continue;
        }
        let Ok(r) = serde_json::from_str::<Value>(line) else { continue };
        if !r.is_object() {
            continue;
        }
        let at = parse_utc(&str_of(&r, "timestamp")).unwrap_or_else(min_time);
        match str_of(&r, "type").as_str() {
            "assistant" => {
                let Some(content) = r.get("message").filter(|m| m.is_object()).and_then(|m| m.get("content")).and_then(Value::as_array)
                else {
                    continue;
                };
                for item in content {
                    if item.is_object() && str_of(item, "type") == "tool_use"
                        && let Some(input) = item.get("input")
                    {
                        let mut text = String::new();
                        flatten(input, &mut text);
                        calls.push(ToolCall { text: normalize(&text), at });
                    }
                }
            }
            "response_item" => {
                let Some(p) = r.get("payload").filter(|p| p.is_object()) else { continue };
                let text = match str_of(p, "type").as_str() {
                    "custom_tool_call" => str_of(p, "input"),
                    "function_call" => str_of(p, "arguments"),
                    _ => String::new(),
                };
                if !text.is_empty() {
                    calls.push(ToolCall { text: normalize(&text), at });
                }
            }
            _ => {}
        }
    }
    calls
}

fn flatten(e: &Value, out: &mut String) {
    match e {
        Value::String(s) => {
            out.push_str(s);
            out.push('\n');
        }
        Value::Object(map) => map.values().for_each(|v| flatten(v, out)),
        Value::Array(items) => items.iter().for_each(|v| flatten(v, out)),
        _ => {}
    }
}

/// The open PRs one normalized tool call touches, each once, in the order first hit; the folder is
/// set when the hit was a worktree path.
pub fn hits_in(text: &str, t: &PrTargets) -> Vec<(PrKey, Option<String>)> {
    let mut hits: Vec<(PrKey, Option<String>)> = Vec::new();
    let mut covered: Vec<(usize, usize)> = Vec::new();
    for (needle, pr, folder) in &t.worktrees {
        if needle.is_empty() {
            continue;
        }
        let mut from = 0;
        while let Some(off) = text[from..].find(needle.as_str()) {
            let i = from + off;
            from = i + text[i..].chars().next().map_or(1, char::len_utf8);
            let end = i + needle.len();
            if !after_drive(text, i) || text[end..].chars().next().is_some_and(is_path_char) {
                continue;
            }
            if covered.iter().any(|&(s, e)| i >= s && end <= e) {
                continue;
            }
            covered.push((i, end));
            match hits.iter_mut().find(|h| h.0 == *pr) {
                Some(h) => h.1 = Some(folder.clone()),
                None => hits.push((pr.clone(), Some(folder.clone()))),
            }
        }
    }
    let add = |hits: &mut Vec<(PrKey, Option<String>)>, repo: &str, number: &str| {
        if let Ok(n) = number.parse::<i32>() {
            let key = PrKey::of(repo, n);
            if t.open.contains(&key) && !hits.iter().any(|h| h.0 == key) {
                hits.push((key, None));
            }
        }
    };
    for m in PULL_LINK.captures_iter(text) {
        add(&mut hits, &format!("{}/{}", &m[1], &m[2]), &m[3]);
    }
    for m in API_PULL.captures_iter(text) {
        add(&mut hits, &format!("{}/{}", &m[1], &m[2]), &m[3]);
    }
    for m in GH_PR.captures_iter(text) {
        let Ok(number) = m[1].parse::<i32>() else { continue };
        let start = m.get(0).map_or(0, |g| g.start());
        if let Some(flag) = REPO_FLAG.captures(segment(text, start)) {
            add(&mut hits, &flag[1], &m[1]);
        } else if let Some(keys) = t.by_number.get(&number)
            && keys.len() == 1
            && t.open.contains(&keys[0])
            && !hits.iter().any(|h| h.0 == keys[0])
        {
            hits.push((keys[0].clone(), None));
        }
    }
    hits
}

fn after_drive(text: &str, i: usize) -> bool {
    let mut before = text[..i].chars().rev();
    let (c1, c2, c3) = (before.next(), before.next(), before.next());
    let third_ok = c3.is_none_or(|c| !is_path_char(c));
    match (c1, c2) {
        (Some(':'), Some(d)) if d.is_alphabetic() && third_ok => true,
        (Some(d), Some('/')) if d.is_alphabetic() && third_ok => true,
        _ => false,
    }
}

fn is_path_char(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '.' | '_' | '-')
}

fn segment(text: &str, start: usize) -> &str {
    let mut end = text.len();
    for sep in COMMAND_SEPARATORS {
        if let Some(i) = text[start..].find(sep) {
            end = end.min(start + i);
        }
    }
    &text[start..end]
}

#[derive(Default)]
struct Acc {
    count: i32,
    own: i32,
    folders: i32,
    links: i32,
    last: Option<DateTime<Utc>>,
    folder: Option<String>,
}

type AccMap = Vec<(PrKey, Acc)>;

fn note(acc: &mut AccMap, pr: PrKey, folder: Option<String>, weight: i32, at: DateTime<Utc>, own: bool) {
    let idx = match acc.iter().position(|(k, _)| *k == pr) {
        Some(i) => i,
        None => {
            acc.push((pr, Acc::default()));
            acc.len() - 1
        }
    };
    let a = &mut acc[idx].1;
    a.count += weight;
    if own {
        a.own += weight;
    }
    if a.last.is_none_or(|l| at > l) {
        a.last = Some(at);
    }
    match folder {
        Some(f) => {
            a.folders += weight;
            a.folder = Some(f);
        }
        None => a.links += weight,
    }
}

fn take(acc: &mut AccMap, targets: &PrTargets, calls: &[ToolCall], own: bool) {
    for call in calls {
        for (pr, folder) in hits_in(&call.text, targets) {
            note(acc, pr, folder, 1, call.at, own);
        }
    }
}

fn take_cwd(acc: &mut AccMap, targets: &PrTargets, cwd: &str, at: Option<DateTime<Utc>>, own: bool) {
    if cwd.is_empty() {
        return;
    }
    for (pr, folder) in hits_in(&normalize(cwd), targets) {
        note(acc, pr, folder, THRESHOLD, at.unwrap_or_else(min_time), own);
    }
}

pub fn attribute(sessions: &[PrSessionSource], targets: &PrTargets, cache: &mut ToolCallCache, now_utc: DateTime<Utc>) -> Vec<AgentLink> {
    let mut links = Vec::new();
    for s in sessions {
        let mut acc: AccMap = Vec::new();
        take(&mut acc, targets, &cache.last_calls(&s.transcript_path), true);
        if s.provider == SessionProvider::Claude {
            for agent in recent_subagents(s, now_utc) {
                take(&mut acc, targets, &cache.last_calls(&agent), true);
            }
        }
        if s.provider == SessionProvider::Codex && s.kind == "exec" {
            take_cwd(&mut acc, targets, &s.cwd, s.updated_at, true);
        }
        for f in &s.folded {
            let own = f.provider == SessionProvider::Claude;
            take(&mut acc, targets, &cache.last_calls(&f.transcript_path), own);
            if f.provider == SessionProvider::Codex && f.kind == "exec" {
                take_cwd(&mut acc, targets, &f.cwd, f.updated_at, own);
            }
        }
        for (pr, a) in acc {
            if a.count >= THRESHOLD {
                links.push(AgentLink {
                    pr,
                    session_id: s.session_id.clone(),
                    count: a.count,
                    last_hit: a.last.unwrap_or_else(min_time),
                    via_codex: a.own == 0,
                    evidence: evidence(&a),
                });
            }
        }
    }
    cache.end_pass();
    links
}

fn evidence(a: &Acc) -> String {
    let place = match &a.folder {
        Some(f) if a.folders >= a.links => format!(" in {f}"),
        _ => " referencing this pull request".to_string(),
    };
    let codex = if a.own == 0 { ", all by its Codex threads" } else { "" };
    format!("{} tool calls{place}{codex}", a.count)
}

fn recent_subagents(s: &PrSessionSource, now_utc: DateTime<Utc>) -> Vec<String> {
    if s.transcript_path.is_empty() {
        return Vec::new();
    }
    let parent = Path::new(&s.transcript_path).parent().unwrap_or(Path::new(""));
    let dir = parent.join(&s.session_id).join("subagents");
    let Ok(entries) = std::fs::read_dir(&dir) else { return Vec::new() };
    let window = chrono::Duration::hours(SUBAGENT_WINDOW_HOURS);
    let mut found: Vec<String> = entries
        .filter_map(Result::ok)
        .filter(|e| {
            let name = e.file_name().to_string_lossy().to_lowercase();
            name.starts_with("agent-") && name.ends_with(".jsonl")
        })
        .filter(|e| {
            e.metadata()
                .and_then(|m| m.modified())
                .map(|t| now_utc - DateTime::<Utc>::from(t) <= window)
                .unwrap_or(false)
        })
        .map(|e| e.path().to_string_lossy().into_owned())
        .collect();
    found.sort();
    found
}

fn str_of(e: &Value, name: &str) -> String {
    e.get(name).and_then(Value::as_str).unwrap_or("").to_string()
}

/// Each transcript's last [`WINDOW`] tool calls, re-read only when its mtime or size changes.
#[derive(Default)]
pub struct ToolCallCache {
    entries: HashMap<String, (Option<std::time::SystemTime>, u64, Vec<ToolCall>)>,
    touched: HashSet<String>,
}

pub const START_BYTES: u64 = 256 * 1024;
pub const MAX_BYTES: u64 = 4 * 1024 * 1024;

impl ToolCallCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn last_calls(&mut self, path: &str) -> Vec<ToolCall> {
        if path.is_empty() {
            return Vec::new();
        }
        let Ok(meta) = std::fs::metadata(path) else { return Vec::new() };
        if !meta.is_file() {
            return Vec::new();
        }
        let key = path.to_lowercase();
        self.touched.insert(key.clone());
        let (mtime, size) = (meta.modified().ok(), meta.len());
        if let Some((t, s, calls)) = self.entries.get(&key)
            && *t == mtime
            && *s == size
        {
            return calls.clone();
        }
        let calls = read(path, START_BYTES, MAX_BYTES);
        self.entries.insert(key, (mtime, size, calls.clone()));
        calls
    }

    /// Forget transcripts no session read this pass.
    pub fn end_pass(&mut self) {
        let touched = std::mem::take(&mut self.touched);
        self.entries.retain(|k, _| touched.contains(k));
    }
}

pub fn read(path: &str, start: u64, max: u64) -> Vec<ToolCall> {
    let mut bytes = start.max(1);
    loop {
        let Some((text, whole)) = tail(path, bytes.min(max)) else { return Vec::new() };
        let calls = tool_calls(text.split('\n'));
        if calls.len() >= WINDOW || whole || bytes >= max {
            return if calls.len() > WINDOW { calls[calls.len() - WINDOW..].to_vec() } else { calls };
        }
        bytes *= 2;
    }
}

fn tail(path: &str, max_bytes: u64) -> Option<(String, bool)> {
    let mut f = open_shared(path).ok()?;
    let len = f.metadata().ok()?.len();
    let start = len.saturating_sub(max_bytes);
    f.seek(SeekFrom::Start(start)).ok()?;
    let mut buf = Vec::with_capacity((len - start) as usize);
    f.read_to_end(&mut buf).ok()?;
    Some((String::from_utf8_lossy(&buf).into_owned(), start == 0))
}

#[cfg(windows)]
fn open_shared(path: &str) -> std::io::Result<std::fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    std::fs::OpenOptions::new().read(true).share_mode(0x1 | 0x2 | 0x4).open(path)
}

#[cfg(not(windows))]
fn open_shared(path: &str) -> std::io::Result<std::fs::File> {
    std::fs::File::open(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::FoldedSource;
    use chrono::TimeZone;
    use serde_json::json;

    const IN_TREE: &str = r"git -C C:\Repos\.worktrees\web\feat-x status";

    fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 9, 29, 12, 0, 0).unwrap()
    }

    fn pr(repo: &str, n: i32, head: &str) -> PullRequest {
        PullRequest {
            repo: repo.into(),
            number: n,
            head_ref: head.into(),
            title: format!("t{n}"),
            url: format!("https://github.com/{repo}/pull/{n}"),
            ..PullRequest::default()
        }
    }

    fn open() -> Vec<PullRequest> {
        vec![
            pr("acme/web", 101, "feat-x"),
            pr("acme/web", 102, "sub-branch"),
            pr("acme/web", 103, "parent-branch"),
            pr("acme/web", 7, "seven"),
            pr("acme/api", 7, "api-seven"),
            pr("acme/api", 8, "api-eight"),
        ]
    }

    fn trees() -> Vec<Worktree> {
        vec![
            Worktree::new("acme/web", "feat-x", r"C:\Repos\.worktrees\web\feat-x", r"D:\Repos\.worktrees\web\feat-x"),
            Worktree::new("acme/web", "parent-branch", r"C:\Repos\.worktrees\web\feat", r"D:\Repos\.worktrees\web\feat"),
            Worktree::new("acme/web", "sub-branch", r"C:\Repos\.worktrees\web\feat\sub", r"D:\Repos\.worktrees\web\feat\sub"),
        ]
    }

    fn targets() -> PrTargets {
        PrTargets::from(&open(), &trees())
    }

    fn hits(raw: &str) -> Vec<PrKey> {
        hits_in(&normalize(raw), &targets()).into_iter().map(|h| h.0).collect()
    }

    fn claude(command: &str) -> String {
        json!({"type": "assistant", "timestamp": "2026-09-29T10:00:00Z", "message": {"content": [{"type": "tool_use", "name": "Bash", "input": {"command": command}}]}})
            .to_string()
    }

    fn codex_call(input: &str) -> String {
        json!({"timestamp": "2026-09-29T10:00:00Z", "type": "response_item", "payload": {"type": "custom_tool_call", "name": "exec", "input": input}})
            .to_string()
    }

    struct Dir(tempfile::TempDir);

    impl Dir {
        fn new() -> Self {
            Self(tempfile::tempdir().unwrap())
        }

        fn transcript(&self, relative: &str, lines: impl IntoIterator<Item = String>) -> String {
            let path = self.0.path().join(relative);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let body: Vec<String> = lines.into_iter().collect();
            std::fs::write(&path, body.join("\n") + "\n").unwrap();
            path.to_string_lossy().into_owned()
        }

        fn session(&self, id: &str, lines: impl IntoIterator<Item = String>, folded: Vec<FoldedSource>) -> PrSessionSource {
            PrSessionSource {
                session_id: id.into(),
                provider: SessionProvider::Claude,
                kind: "interactive".into(),
                cwd: r"C:\Users\x".into(),
                updated_at: Some(now()),
                transcript_path: self.transcript(&format!("proj/{id}.jsonl"), lines),
                folded,
            }
        }
    }

    fn attr(sessions: &[PrSessionSource]) -> Vec<AgentLink> {
        attribute(sessions, &targets(), &mut ToolCallCache::new(), now())
    }

    fn repeat(line: String, n: usize) -> Vec<String> {
        std::iter::repeat_n(line, n).collect()
    }

    #[test]
    fn every_spelling_of_a_worktree_path_is_a_hit() {
        for raw in [
            r"git -C C:\Repos\.worktrees\web\feat-x status",
            r"cd C:/Repos/.worktrees/web/feat-x && dotnet build",
            r"cd /c/Repos/.worktrees/web/feat-x",
            r"type D:\\Repos\\.worktrees\\WEB\\feat-x\\src\\a.cs",
            r"C://Repos//.worktrees//web//feat-x",
        ] {
            assert_eq!(vec![PrKey::of("acme/web", 101)], hits(raw), "{raw}");
        }
    }

    #[test]
    fn a_path_that_only_resembles_a_worktree_is_not_a_hit() {
        for raw in [r"cd C:\Repos\.worktrees\web\feat-x-old", r"cd C:\Data\Repos\.worktrees\web\feat-x", r"cd Repos\.worktrees\web\feat-x"] {
            assert!(hits(raw).is_empty(), "{raw}");
        }
    }

    #[test]
    fn the_longer_of_two_nested_worktree_paths_wins() {
        assert_eq!(vec![PrKey::of("acme/web", 102)], hits(r"code C:\Repos\.worktrees\web\feat\sub\file.cs"));
    }

    #[test]
    fn the_outer_worktree_still_matches_on_its_own() {
        assert_eq!(vec![PrKey::of("acme/web", 103)], hits(r"code C:\Repos\.worktrees\web\feat\other.cs"));
    }

    #[test]
    fn links_and_gh_commands_naming_an_open_pr_are_hits() {
        for (raw, repo, n) in [
            ("see https://github.com/acme/web/pull/101/files", "acme/web", 101),
            ("gh api repos/acme/web/pulls/101/comments", "acme/web", 101),
            ("gh api repos/acme/web/issues/101/comments", "acme/web", 101),
            ("gh pr view 101 --repo acme/web", "acme/web", 101),
            ("gh pr checks 7 -R acme/api", "acme/api", 7),
            ("gh pr view 8", "acme/api", 8),
        ] {
            assert_eq!(vec![PrKey::of(repo, n)], hits(raw), "{raw}");
        }
    }

    #[test]
    fn ambiguous_or_closed_prs_are_not_hits() {
        for raw in ["gh pr view 7", "https://github.com/acme/web/pull/999", "gh pr view 101 --repo other/web"] {
            assert!(hits(raw).is_empty(), "{raw}");
        }
    }

    #[test]
    fn two_hits_do_not_attribute_a_session_and_three_do() {
        let d = Dir::new();
        let links = attr(&[d.session("s2", repeat(claude(IN_TREE), 2), vec![]), d.session("s3", repeat(claude(IN_TREE), 3), vec![])]);
        assert_eq!(1, links.len());
        let link = &links[0];
        assert_eq!(("s3", PrKey::of("acme/web", 101), 3, false), (link.session_id.as_str(), link.pr.clone(), link.count, link.via_codex));
        assert!(link.evidence.contains("feat-x"));
    }

    #[test]
    fn a_session_touching_many_prs_once_or_twice_is_attributed_to_none() {
        let d = Dir::new();
        let lines = ["gh pr view 101 --repo acme/web", "gh pr view 8", "https://github.com/acme/web/pull/103", "gh pr view 101 --repo acme/web", "gh pr diff 8"]
            .map(claude);
        assert!(attr(&[d.session("review", lines, vec![])]).is_empty());
    }

    #[test]
    fn several_mentions_in_one_tool_call_count_once() {
        let d = Dir::new();
        let line = claude(&format!("{IN_TREE} && git -C C:/Repos/.worktrees/web/feat-x log && ls /c/Repos/.worktrees/web/feat-x"));
        assert!(attr(&[d.session("s", [line], vec![])]).is_empty());
    }

    #[test]
    fn only_the_last_hundred_tool_calls_count() {
        let d = Dir::new();
        let mut lines = repeat(claude(IN_TREE), 50);
        lines.extend(repeat(claude("ls"), 100));
        assert!(attr(&[d.session("s", lines, vec![])]).is_empty());
    }

    fn set_mtime(path: &str, at: DateTime<Utc>) {
        let f = std::fs::OpenOptions::new().write(true).open(path).unwrap();
        f.set_modified(std::time::SystemTime::from(at)).unwrap();
    }

    #[test]
    fn recent_subagent_work_counts_for_the_parent_and_old_subagent_work_does_not() {
        let d = Dir::new();
        let parent = d.session("p", [claude(IN_TREE)], vec![]);
        let fresh = d.transcript("proj/p/subagents/agent-new.jsonl", repeat(claude(IN_TREE), 2));
        let old = d.transcript("proj/p/subagents/agent-old.jsonl", repeat(claude(r"cd C:\Repos\.worktrees\web\feat\sub"), 5));
        set_mtime(&fresh, now() - chrono::Duration::minutes(5));
        set_mtime(&old, now() - chrono::Duration::hours(3));
        let links = attr(&[parent]);
        assert_eq!(1, links.len());
        assert_eq!((PrKey::of("acme/web", 101), 3, false), (links[0].pr.clone(), links[0].count, links[0].via_codex));
    }

    fn folded(path: &str, provider: SessionProvider, kind: &str, cwd: &str, at: DateTime<Utc>) -> FoldedSource {
        FoldedSource { transcript_path: path.into(), provider, kind: kind.into(), cwd: cwd.into(), updated_at: Some(at) }
    }

    #[test]
    fn folded_codex_threads_attribute_their_owner_marked_as_codex() {
        let d = Dir::new();
        let rollout = d.transcript(
            "rollout-1.jsonl",
            repeat(codex_call("tools.exec_command({cmd:\"git status\",\"workdir\":\"C:\\\\Repos\\\\.worktrees\\\\web\\\\feat-x\"})"), 3),
        );
        let s = d.session("o", [claude("ls")], vec![folded(&rollout, SessionProvider::Codex, "companion", r"C:\Users\x", now())]);
        let links = attr(&[s]);
        assert_eq!(1, links.len());
        assert_eq!((PrKey::of("acme/web", 101), true), (links[0].pr.clone(), links[0].via_codex));
    }

    #[test]
    fn a_codex_exec_thread_started_in_a_worktree_attributes_its_owner_on_its_own() {
        let d = Dir::new();
        let f = folded("", SessionProvider::Codex, "exec", r"D:\Repos\.worktrees\web\feat-x", now() - chrono::Duration::minutes(1));
        let links = attr(&[d.session("o", [claude("ls")], vec![f])]);
        assert_eq!(1, links.len());
        assert_eq!((PrKey::of("acme/web", 101), true), (links[0].pr.clone(), links[0].via_codex));
    }

    #[test]
    fn an_unowned_codex_exec_thread_in_a_worktree_is_an_agent_itself() {
        let exec = PrSessionSource {
            session_id: "x1".into(),
            provider: SessionProvider::Codex,
            kind: "exec".into(),
            cwd: r"D:\Repos\.worktrees\web\feat-x".into(),
            updated_at: Some(now()),
            transcript_path: String::new(),
            folded: vec![],
        };
        let links = attr(&[exec]);
        assert_eq!(1, links.len());
        assert_eq!(("x1", PrKey::of("acme/web", 101), false), (links[0].session_id.as_str(), links[0].pr.clone(), links[0].via_codex));
    }

    #[test]
    fn a_folded_claude_background_session_counts_as_the_owners_own_work() {
        let d = Dir::new();
        let bg = d.transcript("proj/bg.jsonl", repeat(claude(IN_TREE), 3));
        let links = attr(&[d.session("o", [claude("ls")], vec![folded(&bg, SessionProvider::Claude, "bg", "", now())])]);
        assert_eq!(1, links.len());
        assert!(!links[0].via_codex);
    }

    #[test]
    fn tool_results_and_codex_outputs_are_not_tool_calls() {
        let lines = [
            json!({"type": "user", "message": {"content": [{"type": "tool_result", "content": IN_TREE}]}}).to_string(),
            json!({"type": "response_item", "payload": {"type": "custom_tool_call_output", "output": IN_TREE}}).to_string(),
        ];
        assert!(tool_calls(lines.iter().map(String::as_str)).is_empty());
    }

    #[test]
    fn a_tail_that_starts_mid_line_and_a_missing_file_are_both_harmless() {
        let d = Dir::new();
        let path = d.transcript("t.jsonl", repeat(claude(IN_TREE), 5));
        let n = read(&path, 700, 700).len();
        assert!((1..=4).contains(&n), "{n}");
        let gone = d.0.path().join("gone.jsonl").to_string_lossy().into_owned();
        assert!(ToolCallCache::new().last_calls(&gone).is_empty());
    }

    #[test]
    fn the_tail_grows_until_it_holds_a_hundred_tool_calls() {
        let d = Dir::new();
        let path = d.transcript("big.jsonl", (0..150).map(|i| claude(&format!("echo n{i}x"))));
        let calls = read(&path, 1024, 4 * 1024 * 1024);
        assert_eq!(100, calls.len());
        assert!(calls[99].text.contains("echo n149x"));
        assert!(calls[0].text.contains("echo n50x"));
    }

    #[test]
    fn a_subagent_folder_that_never_existed_is_harmless() {
        let d = Dir::new();
        assert!(attr(&[d.session("nofolder", [claude(IN_TREE)], vec![])]).is_empty());
    }
}
