//! The git worktrees of the repositories the open pull requests live in, and each pull request's
//! local state (`WorktreeIndex.cs`).

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;
use std::time::Duration;

use regex::Regex;

use crate::pr_source::PullRequest;

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Worktree {
    pub repo: String,
    pub branch: String,
    pub path: String,
    pub canonical_path: String,
}

impl Worktree {
    pub fn new(repo: &str, branch: &str, path: &str, canonical_path: &str) -> Self {
        Self { repo: repo.into(), branch: branch.into(), path: path.into(), canonical_path: canonical_path.into() }
    }

    pub fn matches(&self, pr: &PullRequest) -> bool {
        let head = head_repo_of(pr);
        !head.is_empty() && self.repo.eq_ignore_ascii_case(head) && self.branch == pr.head_ref
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LocalState {
    pub uncommitted: bool,
    pub unpushed: Option<i32>,
}

/// Local state by worktree canonical path, compared without regard to case.
pub type LocalMap = HashMap<String, LocalState>;

static GITHUB_REMOTE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)github\.com[:/]+([^/\s]+)/([^/\s]+?)(?:\.git)?/?$").expect("valid regex"));

pub fn repo_from_url(url: &str) -> Option<String> {
    GITHUB_REMOTE.captures(url.trim()).map(|m| format!("{}/{}", &m[1], &m[2]))
}

pub fn origin_url(git_config: &str) -> Option<String> {
    let mut in_origin = false;
    for raw in git_config.split('\n') {
        let line = raw.trim();
        if line.starts_with('[') {
            in_origin = line.replace(' ', "").eq_ignore_ascii_case("[remote\"origin\"]");
            continue;
        }
        if !in_origin || !line.get(..3).is_some_and(|p| p.eq_ignore_ascii_case("url")) {
            continue;
        }
        if let Some(eq) = line.find('=')
            && eq > 0
        {
            return Some(line[eq + 1..].trim().to_string());
        }
    }
    None
}

pub fn parse_porcelain(text: &str) -> Vec<(String, Option<String>)> {
    let mut list = Vec::new();
    let mut path: Option<String> = None;
    let mut branch: Option<String> = None;
    let mut skip = false;
    let joined = format!("{text}\n\n");
    for raw in joined.split('\n') {
        let line = raw.trim_end_matches('\r');
        if line.is_empty() {
            if let Some(p) = path.take()
                && !skip
            {
                list.push((p, branch.clone()));
            }
            branch = None;
            skip = false;
            continue;
        }
        if let Some(p) = line.strip_prefix("worktree ") {
            path = Some(p.to_string());
        } else if let Some(b) = line.strip_prefix("branch refs/heads/") {
            branch = Some(b.to_string());
        } else if line == "bare" || line.starts_with("prunable") {
            skip = true;
        }
    }
    list
}

pub fn find_clones(roots: &[String]) -> Vec<(String, String)> {
    let mut found = Vec::new();
    for root in roots {
        let Ok(entries) = std::fs::read_dir(root) else { continue };
        let mut dirs: Vec<std::path::PathBuf> =
            entries.filter_map(Result::ok).filter(|e| e.file_type().is_ok_and(|t| t.is_dir())).map(|e| e.path()).collect();
        dirs.sort();
        for dir in dirs {
            let config = dir.join(".git").join("config");
            if !config.is_file() {
                continue;
            }
            if let Ok(text) = std::fs::read_to_string(&config)
                && let Some(url) = origin_url(&text)
                && let Some(repo) = repo_from_url(&url)
            {
                found.push((dir.to_string_lossy().into_owned(), repo));
            }
        }
    }
    found
}

pub fn build(
    clones: &[(String, String)],
    repos: &HashSet<String>,
    list_porcelain: impl Fn(&str) -> Option<String>,
    canonical: impl Fn(&str) -> String,
) -> Vec<Worktree> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut result = Vec::new();
    for (clone, repo) in clones {
        if !repos.contains(&repo.to_lowercase()) {
            continue;
        }
        let Some(text) = list_porcelain(clone) else { continue };
        for (path, branch) in parse_porcelain(&text) {
            let Some(branch) = branch else { continue };
            let canon = canonical(&path);
            if seen.insert(canon.to_lowercase()) {
                result.push(Worktree::new(repo, &branch, &path.replace('/', "\\"), &canon));
            }
        }
    }
    result
}

/// The full path with junctions and links resolved, no trailing separator.
pub fn canonical(path: &str) -> String {
    let swapped = path.replace('/', "\\");
    let full = match std::path::absolute(&swapped) {
        Ok(p) => p,
        Err(_) => return path.to_string(),
    };
    let resolved = std::fs::canonicalize(&full).map(|p| strip_verbatim(&p.to_string_lossy())).unwrap_or_else(|_| full.to_string_lossy().into_owned());
    resolved.trim_end_matches('\\').to_string()
}

fn strip_verbatim(p: &str) -> String {
    if let Some(rest) = p.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = p.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        p.to_string()
    }
}

pub fn read_local_state(worktree: &str, head_oid: &str, git: impl Fn(&str, &[String]) -> Option<String>) -> LocalState {
    let dirty = git(worktree, &["status".into(), "--porcelain".into()]).is_some_and(|s| !s.trim().is_empty());
    let mut unpushed = None;
    if !head_oid.is_empty()
        && let Some(n) = git(worktree, &["rev-list".into(), "--count".into(), format!("{head_oid}..HEAD")]).and_then(|s| s.trim().parse::<i32>().ok())
    {
        unpushed = Some(n);
    }
    LocalState { uncommitted: dirty, unpushed }
}

/// The repository whose clone holds the PR's head branch: its own for a branch PR, the fork for a fork PR ("" when the fork is gone).
pub fn head_repo_of(pr: &PullRequest) -> &str {
    if pr.is_cross_repository { &pr.head_repo } else { &pr.repo }
}

/// Lowercased, so lookups are case-insensitive.
pub fn repos_of(prs: &[PullRequest]) -> HashSet<String> {
    prs.iter().map(head_repo_of).filter(|r| !r.is_empty()).map(str::to_lowercase).collect()
}

/// Worktrees of the repositories these PRs live in, and the local state of each PR's own worktree, keyed by canonical path.
pub fn scan(prs: &[PullRequest], roots: &[String]) -> (Vec<Worktree>, LocalMap) {
    let worktrees = build(
        &find_clones(roots),
        &repos_of(prs),
        |clone| git_run(clone, &["worktree".into(), "list".into(), "--porcelain".into()]),
        canonical,
    );
    let mut local = LocalMap::new();
    for pr in prs {
        if let Some(w) = worktrees.iter().find(|w| w.matches(pr))
            && !local.keys().any(|k| k.eq_ignore_ascii_case(&w.canonical_path))
        {
            local.insert(w.canonical_path.clone(), read_local_state(&w.canonical_path, &pr.head_oid, git_run));
        }
    }
    (worktrees, local)
}

const GIT_TIMEOUT: Duration = Duration::from_secs(10);

/// `git -C <dir> <args>`, hidden, stdout when it exits 0. A status refresh must never take
/// `index.lock` from under an agent working in the same worktree, hence `GIT_OPTIONAL_LOCKS=0`.
pub fn git_run(workdir: &str, args: &[String]) -> Option<String> {
    let mut all = vec!["-C".to_string(), workdir.to_string()];
    all.extend(args.iter().cloned());
    let r = crate::gh_cli::run_hidden("git", &all, None, &[("GIT_OPTIONAL_LOCKS", "0")], Some(GIT_TIMEOUT));
    (!r.not_found && !r.timed_out && r.exit_code == 0).then_some(r.stdout)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[test]
    fn the_repository_is_read_from_the_origin_url() {
        for (url, repo) in [
            ("https://github.com/acme/web.git", Some("acme/web")),
            ("https://github.com/acme/web", Some("acme/web")),
            ("git@github.com:acme/web.git", Some("acme/web")),
            ("ssh://git@github.com/acme/web.git", Some("acme/web")),
            ("https://gitlab.com/acme/web.git", None),
        ] {
            assert_eq!(repo.map(String::from), repo_from_url(url), "{url}");
        }
    }

    #[test]
    fn the_origin_url_comes_from_the_origin_section_only() {
        let config = "[core]\n\tbare = false\n[remote \"upstream\"]\n\turl = https://github.com/other/web.git\n[remote \"origin\"]\n\turl = https://github.com/acme/web.git\n\tfetch = +refs/heads/*:refs/remotes/origin/*\n";
        assert_eq!(Some("https://github.com/acme/web.git".to_string()), origin_url(config));
    }

    #[test]
    fn porcelain_lists_branches_and_skips_bare_detached_and_prunable_entries() {
        let text = "worktree C:/Repos/web\nHEAD abc\nbranch refs/heads/main\n\n".to_string()
            + "worktree C:/Repos/.worktrees/web/feat/x\nHEAD def\nbranch refs/heads/feat/x\n\n"
            + "worktree C:/Repos/.worktrees/web/rebasing\nHEAD 123\ndetached\n\n"
            + "worktree C:/Repos/.worktrees/web/gone\nHEAD 456\nbranch refs/heads/gone\nprunable gitdir file points to non-existent location\n\n"
            + "worktree C:/Repos/bare.git\nbare\n";
        assert_eq!(
            vec![
                ("C:/Repos/web".to_string(), Some("main".to_string())),
                ("C:/Repos/.worktrees/web/feat/x".to_string(), Some("feat/x".to_string())),
                ("C:/Repos/.worktrees/web/rebasing".to_string(), None),
            ],
            parse_porcelain(&text)
        );
    }

    #[test]
    fn a_second_clone_reporting_the_same_worktrees_adds_nothing_and_other_repos_are_not_asked() {
        let asked = RefCell::new(Vec::new());
        let clones = vec![
            (r"C:\Repos\web".to_string(), "acme/web".to_string()),
            (r"C:\Repos\web-review".to_string(), "acme/web".to_string()),
            (r"C:\Repos\other".to_string(), "acme/other".to_string()),
        ];
        let porcelain = "worktree C:/Repos/.worktrees/web/feat\nHEAD a\nbranch refs/heads/feat\n\n";
        let repos: HashSet<String> = ["ACME/web".to_lowercase()].into_iter().collect();
        let list = build(
            &clones,
            &repos,
            |c| {
                asked.borrow_mut().push(c.to_string());
                Some(porcelain.to_string())
            },
            |p| p.replace('/', "\\").replace(r"C:\Repos", r"D:\Repos"),
        );
        assert_eq!(1, list.len());
        let w = &list[0];
        assert_eq!(
            ("acme/web", "feat", r"C:\Repos\.worktrees\web\feat", r"D:\Repos\.worktrees\web\feat"),
            (w.repo.as_str(), w.branch.as_str(), w.path.as_str(), w.canonical_path.as_str())
        );
        assert_eq!(vec![r"C:\Repos\web".to_string(), r"C:\Repos\web-review".to_string()], *asked.borrow());
    }

    #[cfg(windows)]
    #[test]
    fn a_junction_resolves_to_its_target() {
        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("real");
        let link = root.path().join("link");
        std::fs::create_dir_all(&target).unwrap();
        let args = ["/d", "/c", "mklink", "/J", &link.to_string_lossy(), &target.to_string_lossy()].map(String::from);
        let r = crate::gh_cli::run_hidden("cmd.exe", &args, None, &[], Some(Duration::from_secs(20)));
        assert_eq!(0, r.exit_code, "{}", r.stderr);
        assert!(link.is_dir());
        let link_s = link.to_string_lossy().into_owned();
        assert!(canonical(&target.to_string_lossy()).eq_ignore_ascii_case(&canonical(&link_s)));
        assert!(!link_s.trim_end_matches('\\').eq_ignore_ascii_case(&canonical(&link_s)));
        let _ = std::fs::remove_dir(&link);
    }

    #[test]
    fn local_state_reports_uncommitted_and_unpushed_work() {
        let calls = RefCell::new(Vec::new());
        let git = |_: &str, args: &[String]| {
            calls.borrow_mut().push(args.join(" "));
            match args[0].as_str() {
                "status" => Some(" M file.cs\n".to_string()),
                "rev-list" => Some("2\n".to_string()),
                _ => None,
            }
        };
        assert_eq!(LocalState { uncommitted: true, unpushed: Some(2) }, read_local_state(r"C:\wt", "abc", git));
        assert!(calls.borrow().contains(&"rev-list --count abc..HEAD".to_string()));
        assert!(!calls.borrow().iter().any(|c| c.starts_with("cat-file")));
    }

    #[test]
    fn unpushed_is_unknown_when_the_pr_head_is_not_in_the_local_repository() {
        let git = |_: &str, a: &[String]| match a[0].as_str() {
            "status" => Some(String::new()),
            "rev-list" => None,
            _ => Some("5".to_string()),
        };
        assert_eq!(LocalState { uncommitted: false, unpushed: None }, read_local_state(r"C:\wt", "abc", git));
    }

    fn pr(repo: &str, head: &str) -> PullRequest {
        PullRequest { repo: repo.into(), head_ref: head.into(), ..PullRequest::default() }
    }

    #[test]
    fn a_fork_pull_request_matches_the_worktree_in_the_fork_clone() {
        let fork = PullRequest { is_cross_repository: true, head_repo: "me/web".into(), ..pr("acme/web", "feat") };
        assert!(Worktree::new("me/web", "feat", r"C:\wt", r"D:\wt").matches(&fork));
        assert!(!Worktree::new("acme/web", "feat", r"C:\wt2", r"D:\wt2").matches(&fork));
        let gone = PullRequest { head_repo: String::new(), ..fork };
        assert!(!Worktree::new("acme/web", "feat", r"C:\wt3", r"D:\wt3").matches(&gone));
    }

    #[test]
    fn the_repositories_to_look_in_are_the_base_for_branch_prs_and_the_fork_for_fork_prs() {
        let prs = vec![pr("acme/api", ""), PullRequest { is_cross_repository: true, head_repo: "me/web".into(), ..pr("acme/web", "") }];
        let mut repos: Vec<String> = repos_of(&prs).into_iter().collect();
        repos.sort();
        assert_eq!(vec!["acme/api".to_string(), "me/web".to_string()], repos);
    }

    #[test]
    fn a_worktree_matches_its_pr_by_repository_and_head_branch() {
        let w = Worktree::new("acme/web", "feat", r"C:\wt", r"D:\wt");
        assert!(w.matches(&pr("ACME/web", "feat")));
        assert!(!w.matches(&pr("acme/api", "feat")));
        assert!(!w.matches(&pr("acme/web", "Feat")));
    }
}
