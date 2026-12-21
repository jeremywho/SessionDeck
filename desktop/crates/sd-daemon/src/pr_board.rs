//! The pull requests column: Live and Draft sections, stacks nested under their root, same-titled
//! pull requests folded into a series, each row's next action and urgency (`PrBoard.cs`).

use std::collections::{HashMap, HashSet};

use sd_protocol::{Board, BoardAgent, BoardCheck, BoardRow, BoardSection};

use crate::pr_attribution::AgentLink;
use crate::pr_source::{CiState, PrKey, PrSnapshot, PrSourceStatus, PullRequest, json_time};
use crate::types::AgentView;
use crate::worktree_index::{LocalMap, Worktree};

/// Two and a half missed 60 s polls: the same rule the usage bar uses.
pub const STALE_AFTER_SECONDS: i32 = 150;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NextAction {
    Conflicts,
    CiFailing,
    ChangesRequested,
    OpenThreads,
    BehindBase,
    WaitingOnParent,
    CiRunning,
    MergeUnknown,
    Draft,
    NeedsReview,
    ReadyToMerge,
}

struct Item {
    draft: bool,
    band: i32,
    repo: String,
    number: i32,
    rows: Vec<BoardRow>,
}

struct SeriesGroup {
    repo: String,
    title: String,
    is_draft: bool,
    members: Vec<usize>,
}

pub type Describe<'a> = &'a dyn Fn(&str) -> Option<AgentView>;

#[allow(clippy::too_many_arguments)]
pub fn build(
    shown: Option<&PrSnapshot>,
    error: &str,
    worktrees: &[Worktree],
    local: &LocalMap,
    links: &[AgentLink],
    describe: Describe<'_>,
    expanded: &HashSet<String>,
    collapsed: Option<&HashSet<String>>,
) -> Board {
    let Some(shown) = shown else {
        return Board { status: "loading".into(), error: String::new(), warnings: Vec::new(), fetched_at: None, stale_after_seconds: STALE_AFTER_SECONDS, total: 0, sections: Vec::new() };
    };
    let status = match shown.status {
        PrSourceStatus::Ok => "ok",
        PrSourceStatus::GhMissing => "gh-missing",
        PrSourceStatus::NotAuthenticated => "gh-auth",
        PrSourceStatus::Failed => "failed",
    };
    let prs = &shown.prs;
    let parent_of = parents(prs);
    let children = children_of(prs, &parent_of, true);
    let mut agents_by_pr: HashMap<PrKey, Vec<&AgentLink>> = HashMap::new();
    for l in links {
        agents_by_pr.entry(l.pr.clone()).or_default().push(l);
    }
    for list in agents_by_pr.values_mut() {
        list.sort_by_key(|l| std::cmp::Reverse(l.last_hit));
    }
    let roots: Vec<usize> = (0..prs.len()).filter(|i| !parent_of.contains_key(i)).collect();
    let series = series_groups(prs, &roots, &children);
    let in_series: HashSet<usize> = series.iter().flat_map(|g| g.members.iter().copied()).collect();

    let agents_for = |key: &PrKey| -> Vec<BoardAgent> {
        agents_by_pr
            .get(key)
            .map(|list| {
                list.iter()
                    .filter_map(|l| {
                        describe(&l.session_id).map(|v| BoardAgent {
                            session_id: l.session_id.clone(),
                            name: v.name,
                            provider: v.provider,
                            state: v.state,
                            via_codex: l.via_codex,
                            clickable: v.clickable,
                            tip: l.evidence.clone(),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default()
    };
    let row_for = |p: &PullRequest, depth: i32, parent: Option<&PullRequest>, root_draft: bool| -> BoardRow {
        let actions = actions(p, parent.is_some());
        let mut local_text = String::new();
        let mut local_tip = String::new();
        if let Some(tree) = worktrees.iter().find(|w| w.matches(p))
            && let Some(state) = local.iter().find(|(k, _)| k.eq_ignore_ascii_case(&tree.canonical_path)).map(|(_, v)| v)
        {
            let mut parts = Vec::new();
            if state.uncommitted {
                parts.push("uncommitted changes".to_string());
            }
            if let Some(n) = state.unpushed
                && n > 0
            {
                parts.push(if n == 1 { "1 unpushed commit".to_string() } else { format!("{n} unpushed commits") });
            }
            local_text = parts.join(", ");
            if !local_text.is_empty() {
                local_tip = tree.path.clone();
            }
        }
        BoardRow {
            key: format!("{}#{}", p.repo.to_lowercase(), p.number),
            depth,
            ci: ci_token(p.ci).into(),
            checks: p
                .checks
                .iter()
                .filter(|c| c.state != "success")
                .map(|c| BoardCheck { name: c.name.clone(), state: c.state.clone(), started_at: c.started_at.map(json_time) })
                .collect(),
            repo: p.repo.clone(),
            number: p.number,
            title: p.title.clone(),
            url: p.url.clone(),
            action: label(actions[0], p, parent),
            action_tip: actions.iter().map(|a| label(*a, p, parent)).collect::<Vec<_>>().join("\n"),
            band: band(actions[0]),
            agents: agents_for(&p.key()),
            created_at: json_time(p.created_at),
            last_commit_at: p.last_commit_at.map(json_time),
            local: local_text,
            local_tip,
            marker: if depth > 0 && p.is_draft != root_draft {
                if p.is_draft { "draft".into() } else { "live".into() }
            } else {
                String::new()
            },
            ..BoardRow::default()
        }
    };

    let mut items: Vec<Item> = Vec::new();
    for &root in roots.iter().filter(|r| !in_series.contains(r)) {
        let mut rows = Vec::new();
        let root_draft = prs[root].is_draft;
        let mut stack: Vec<(usize, i32, Option<usize>)> = vec![(root, 0, None)];
        while let Some((p, depth, parent)) = stack.pop() {
            rows.push(row_for(&prs[p], depth, parent.map(|q| &prs[q]), root_draft));
            if let Some(kids) = children.get(&p) {
                for &kid in kids.iter().rev() {
                    stack.push((kid, depth + 1, Some(p)));
                }
            }
        }
        let band = rows.iter().map(|r| r.band).min().unwrap_or(4);
        items.push(Item { draft: root_draft, band, repo: prs[root].repo.to_lowercase(), number: prs[root].number, rows });
    }
    for g in &series {
        let mut members_idx = g.members.clone();
        members_idx.sort_by_key(|&i| prs[i].number);
        let members: Vec<BoardRow> = members_idx.iter().map(|&i| row_for(&prs[i], 1, None, g.is_draft)).collect();
        let row = series_row(&g.repo, &g.title, members, expanded);
        items.push(Item { draft: g.is_draft, band: row.band, repo: g.repo.clone(), number: row.number, rows: vec![row] });
    }

    let mut sections = Vec::new();
    for (name, draft) in [(sd_protocol::SECTION_LIVE, false), (sd_protocol::SECTION_DRAFT, true)] {
        let mut mine: Vec<&Item> = items.iter().filter(|i| i.draft == draft).collect();
        if mine.is_empty() {
            continue;
        }
        mine.sort_by(|a, b| a.band.cmp(&b.band).then_with(|| a.repo.cmp(&b.repo)).then_with(|| a.number.cmp(&b.number)));
        let count = mine.iter().map(|i| i.rows.iter().map(|r| r.series_count.max(1)).sum::<i32>()).sum();
        sections.push(BoardSection {
            name: name.into(),
            count,
            rows: mine.iter().flat_map(|i| i.rows.iter().cloned()).collect(),
            collapsed: collapsed.is_some_and(|c| c.contains(name)),
        });
    }
    Board {
        status: status.into(),
        error: if !error.is_empty() { error.into() } else { shown.error.clone() },
        warnings: shown.warnings.clone(),
        fetched_at: Some(json_time(shown.fetched_at)),
        stale_after_seconds: STALE_AFTER_SECONDS,
        total: prs.len() as i32,
        sections,
    }
}

pub fn series_keys(prs: &[PullRequest]) -> HashSet<String> {
    let parent_of = parents(prs);
    let children = children_of(prs, &parent_of, false);
    let roots: Vec<usize> = (0..prs.len()).filter(|i| !parent_of.contains_key(i)).collect();
    series_groups(prs, &roots, &children).iter().map(|g| series_key(&g.repo, &g.title)).collect()
}

fn children_of(prs: &[PullRequest], parent_of: &HashMap<usize, usize>, ordered: bool) -> HashMap<usize, Vec<usize>> {
    let mut children: HashMap<usize, Vec<usize>> = HashMap::new();
    for i in 0..prs.len() {
        if let Some(&p) = parent_of.get(&i) {
            children.entry(p).or_default().push(i);
        }
    }
    if ordered {
        for kids in children.values_mut() {
            kids.sort_by_key(|&k| prs[k].number);
        }
    }
    children
}

fn series_groups(prs: &[PullRequest], roots: &[usize], children: &HashMap<usize, Vec<usize>>) -> Vec<SeriesGroup> {
    let mut groups: Vec<SeriesGroup> = Vec::new();
    for &r in roots.iter().filter(|r| !children.contains_key(r)) {
        let p = &prs[r];
        let repo = p.repo.to_lowercase();
        match groups.iter_mut().find(|g| g.repo == repo && g.title == p.title && g.is_draft == p.is_draft) {
            Some(g) => g.members.push(r),
            None => groups.push(SeriesGroup { repo, title: p.title.clone(), is_draft: p.is_draft, members: vec![r] }),
        }
    }
    groups.retain(|g| g.members.len() >= 2);
    groups
}

fn series_key(repo: &str, title: &str) -> String {
    format!("{repo}|{title}")
}

fn series_row(repo: &str, title: &str, members: Vec<BoardRow>, expanded: &HashSet<String>) -> BoardRow {
    let key = series_key(repo, title);
    let worst_rank = members.iter().map(|m| ci_rank(&m.ci)).max().unwrap_or(0);
    let worst = members.iter().find(|m| ci_rank(&m.ci) == worst_rank).cloned().unwrap_or_default();
    let urgent = members.iter().min_by(|a, b| a.band.cmp(&b.band).then_with(|| a.number.cmp(&b.number))).cloned().unwrap_or_default();
    let with_local: Vec<&BoardRow> = members.iter().filter(|m| !m.local.is_empty()).collect();
    let mut agents: Vec<BoardAgent> = Vec::new();
    for a in members.iter().flat_map(|m| m.agents.iter()) {
        if !agents.iter().any(|x| x.session_id == a.session_id) {
            agents.push(a.clone());
        }
    }
    let first = members.first().cloned().unwrap_or_default();
    BoardRow {
        key: format!("series:{key}"),
        ci: worst.ci,
        repo: first.repo.clone(),
        number: first.number,
        title: title.into(),
        action: urgent.action.clone(),
        action_tip: members.iter().map(|m| format!("#{}: {}", m.number, m.action)).collect::<Vec<_>>().join("\n"),
        band: urgent.band,
        agents,
        created_at: first.created_at.clone(),
        last_commit_at: first.last_commit_at.clone(),
        local: match with_local.len() {
            0 => String::new(),
            1 => "1 with local changes".into(),
            n => format!("{n} with local changes"),
        },
        local_tip: with_local.iter().map(|m| format!("#{}: {}", m.number, m.local)).collect::<Vec<_>>().join("\n"),
        series_count: members.len() as i32,
        expanded: expanded.contains(&key),
        members,
        ..BoardRow::default()
    }
}

fn parents(prs: &[PullRequest]) -> HashMap<usize, usize> {
    let mut by_head: HashMap<(String, &str), usize> = HashMap::new();
    for (i, p) in prs.iter().enumerate().filter(|(_, p)| !p.is_cross_repository) {
        by_head.entry((p.repo.to_lowercase(), p.head_ref.as_str())).or_insert(i);
    }
    let mut raw: HashMap<usize, usize> = HashMap::new();
    for (i, p) in prs.iter().enumerate() {
        if let Some(&parent) = by_head.get(&(p.repo.to_lowercase(), p.base_ref.as_str()))
            && parent != i
        {
            raw.insert(i, parent);
        }
    }
    let mut result = HashMap::new();
    for (&child, &parent) in &raw {
        let mut seen: HashSet<usize> = HashSet::from([child]);
        let mut cycle = false;
        let mut q = Some(parent);
        while let Some(cur) = q {
            if !seen.insert(cur) {
                cycle = true;
                break;
            }
            q = raw.get(&cur).copied();
        }
        if !cycle {
            result.insert(child, parent);
        }
    }
    result
}

pub fn actions(pr: &PullRequest, stacked: bool) -> Vec<NextAction> {
    let mut a = Vec::new();
    if pr.mergeable == "CONFLICTING" || pr.merge_state == "DIRTY" {
        a.push(NextAction::Conflicts);
    }
    if pr.ci == CiState::Failure {
        a.push(NextAction::CiFailing);
    }
    if pr.review_decision == "CHANGES_REQUESTED" {
        a.push(NextAction::ChangesRequested);
    }
    if pr.open_threads > 0 {
        a.push(NextAction::OpenThreads);
    }
    if pr.merge_state == "BEHIND" {
        a.push(NextAction::BehindBase);
    }
    if stacked {
        a.push(NextAction::WaitingOnParent);
    }
    if pr.ci == CiState::Pending {
        a.push(NextAction::CiRunning);
    }
    if pr.mergeable == "UNKNOWN" {
        a.push(NextAction::MergeUnknown);
    }
    if a.is_empty() {
        a.push(if pr.is_draft {
            NextAction::Draft
        } else if pr.review_decision == "REVIEW_REQUIRED" || pr.merge_state == "BLOCKED" {
            NextAction::NeedsReview
        } else {
            NextAction::ReadyToMerge
        });
    }
    a
}

fn band(a: NextAction) -> i32 {
    match a {
        NextAction::Conflicts | NextAction::CiFailing | NextAction::ChangesRequested | NextAction::OpenThreads | NextAction::BehindBase => 1,
        NextAction::CiRunning => 2,
        NextAction::WaitingOnParent | NextAction::NeedsReview | NextAction::MergeUnknown => 3,
        _ => 4,
    }
}

fn label(a: NextAction, pr: &PullRequest, parent: Option<&PullRequest>) -> String {
    match a {
        NextAction::Conflicts => "Conflicts".into(),
        NextAction::CiFailing => match pr.checks.iter().find(|c| c.state == "failure") {
            Some(f) => format!("CI failing: {}", f.name),
            None => "CI failing".into(),
        },
        NextAction::ChangesRequested => "Changes requested".into(),
        NextAction::OpenThreads => {
            if pr.open_threads == 1 {
                "1 open thread".into()
            } else {
                format!("{} open threads", pr.open_threads)
            }
        }
        NextAction::BehindBase => "Behind base".into(),
        NextAction::WaitingOnParent => match parent {
            Some(p) => format!("Waiting on #{}", p.number),
            None => "Waiting on its base pull request".into(),
        },
        NextAction::CiRunning => "CI running".into(),
        NextAction::MergeUnknown => "Merge state unknown".into(),
        NextAction::Draft => {
            if pr.ci == CiState::Success {
                "Draft, all green".into()
            } else {
                "Draft, no checks".into()
            }
        }
        NextAction::NeedsReview => "Needs review".into(),
        NextAction::ReadyToMerge => "Ready to merge".into(),
    }
}

fn ci_token(ci: CiState) -> &'static str {
    match ci {
        CiState::Success => "success",
        CiState::Pending => "pending",
        CiState::Failure => "failure",
        CiState::None => "none",
    }
}

fn ci_rank(ci: &str) -> i32 {
    match ci {
        "failure" => 3,
        "pending" => 2,
        "none" => 1,
        _ => 0,
    }
}

/// What decides a full re-render: everything but when it was fetched and the last error.
pub fn signature(board: &Board) -> String {
    let mut b = board.clone();
    b.fetched_at = None;
    b.error = String::new();
    serde_json::to_string(&b).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pr_source::CheckInfo;
    use crate::worktree_index::LocalState;
    use chrono::{DateTime, Duration, TimeZone, Utc};

    fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 9, 29, 12, 0, 0).unwrap()
    }

    #[derive(Clone)]
    struct P {
        n: i32,
        repo: &'static str,
        title: Option<&'static str>,
        draft: bool,
        head: Option<&'static str>,
        base: &'static str,
        mergeable: &'static str,
        merge_state: &'static str,
        review: &'static str,
        threads: i32,
        ci: CiState,
        checks: Vec<CheckInfo>,
    }

    fn p(n: i32) -> P {
        P {
            n,
            repo: "acme/web",
            title: None,
            draft: false,
            head: None,
            base: "main",
            mergeable: "MERGEABLE",
            merge_state: "CLEAN",
            review: "APPROVED",
            threads: 0,
            ci: CiState::Success,
            checks: vec![],
        }
    }

    impl P {
        fn pr(self) -> PullRequest {
            PullRequest {
                id: format!("id{}", self.n),
                repo: self.repo.into(),
                number: self.n,
                title: self.title.map(String::from).unwrap_or_else(|| format!("PR {}", self.n)),
                url: format!("https://github.com/{}/pull/{}", self.repo, self.n),
                is_draft: self.draft,
                created_at: now() - Duration::days(3),
                last_commit_at: Some(now() - Duration::days(1)),
                base_ref: self.base.into(),
                head_ref: self.head.map(String::from).unwrap_or_else(|| format!("b{}", self.n)),
                head_oid: format!("oid{}", self.n),
                mergeable: self.mergeable.into(),
                merge_state: self.merge_state.into(),
                review_decision: self.review.into(),
                open_threads: self.threads,
                ci: self.ci,
                checks: self.checks,
                ..PullRequest::default()
            }
        }
    }

    fn snap(prs: Vec<PullRequest>) -> PrSnapshot {
        PrSnapshot { status: PrSourceStatus::Ok, prs, warnings: vec![], error: String::new(), fetched_at: now() }
    }

    fn none(_: &str) -> Option<AgentView> {
        None
    }

    fn build_with(
        prs: Vec<PullRequest>,
        trees: &[Worktree],
        local: &LocalMap,
        links: &[AgentLink],
        describe: Describe<'_>,
        expanded: &HashSet<String>,
        collapsed: &HashSet<String>,
    ) -> Board {
        build(Some(&snap(prs)), "", trees, local, links, describe, expanded, Some(collapsed))
    }

    fn b(prs: Vec<P>) -> Board {
        build_with(prs.into_iter().map(P::pr).collect(), &[], &LocalMap::new(), &[], &none, &HashSet::new(), &HashSet::new())
    }

    fn rows<'a>(board: &'a Board, section: &str) -> &'a Vec<BoardRow> {
        &board.sections.iter().find(|s| s.name == section).unwrap().rows
    }

    fn only(prs: Vec<P>) -> BoardRow {
        let board = b(prs);
        let all: Vec<&BoardRow> = board.sections.iter().flat_map(|s| s.rows.iter()).collect();
        assert_eq!(1, all.len());
        all[0].clone()
    }

    fn failing(name: &str) -> CheckInfo {
        CheckInfo::new(name, "failure", None, "")
    }

    #[test]
    fn a_collapsed_section_is_marked_and_keeps_its_count() {
        let collapsed: HashSet<String> = ["Draft".to_string()].into();
        let prs = vec![p(1).pr(), P { draft: true, ..p(2) }.pr(), P { draft: true, ..p(3) }.pr()];
        let board = build_with(prs, &[], &LocalMap::new(), &[], &none, &HashSet::new(), &collapsed);
        assert_eq!(
            vec![("Live", 1, false), ("Draft", 2, true)],
            board.sections.iter().map(|s| (s.name.as_str(), s.count, s.collapsed)).collect::<Vec<_>>()
        );
    }

    #[test]
    fn conflicts_come_first_and_the_tooltip_lists_every_reason() {
        let row = only(vec![P { mergeable: "CONFLICTING", merge_state: "DIRTY", ci: CiState::Failure, checks: vec![failing("build")], ..p(1) }]);
        assert_eq!(("Conflicts", 1, "Conflicts\nCI failing: build"), (row.action.as_str(), row.band, row.action_tip.as_str()));
    }

    #[test]
    fn open_threads_are_counted() {
        assert_eq!("1 open thread", only(vec![P { threads: 1, ..p(1) }]).action);
        assert_eq!("3 open threads", only(vec![P { threads: 3, ..p(1) }]).action);
    }

    #[test]
    fn a_failing_check_is_named() {
        let row = only(vec![P { ci: CiState::Failure, checks: vec![CheckInfo::new("build", "success", None, ""), failing("lint")], ..p(1) }]);
        assert_eq!("CI failing: lint", row.action);
    }

    #[test]
    fn a_live_pr_waits_on_review_or_is_ready() {
        for (review, state, action, band) in [
            ("REVIEW_REQUIRED", "CLEAN", "Needs review", 3),
            ("", "BLOCKED", "Needs review", 3),
            ("APPROVED", "CLEAN", "Ready to merge", 4),
            ("CHANGES_REQUESTED", "BLOCKED", "Changes requested", 1),
            ("APPROVED", "BEHIND", "Behind base", 1),
        ] {
            let row = only(vec![P { review, merge_state: state, ..p(1) }]);
            assert_eq!((action, band), (row.action.as_str(), row.band), "{review} {state}");
        }
    }

    #[test]
    fn a_draft_says_whether_it_is_green() {
        for (ci, action) in [(CiState::Success, "Draft, all green"), (CiState::None, "Draft, no checks"), (CiState::Pending, "CI running")] {
            assert_eq!(action, only(vec![P { draft: true, ci, ..p(1) }]).action);
        }
    }

    #[test]
    fn mergeability_still_unknown_after_the_retry_is_said_plainly() {
        let row = only(vec![P { mergeable: "UNKNOWN", merge_state: "UNKNOWN", ..p(1) }]);
        assert_eq!(("Merge state unknown", 3), (row.action.as_str(), row.band));
    }

    #[test]
    fn a_stack_nests_under_its_root_and_marks_a_child_whose_draft_state_differs() {
        let board = b(vec![
            P { head: Some("s3"), base: "s2", ..p(3) },
            P { head: Some("s1"), ..p(1) },
            P { head: Some("s2"), base: "s1", draft: true, ..p(2) },
        ]);
        let rows = rows(&board, "Live");
        assert_eq!(
            vec![(1, 0, ""), (2, 1, "draft"), (3, 2, "")],
            rows.iter().map(|r| (r.number, r.depth, r.marker.as_str())).collect::<Vec<_>>()
        );
        assert_eq!(vec!["Ready to merge", "Waiting on #1", "Waiting on #2"], rows.iter().map(|r| r.action.as_str()).collect::<Vec<_>>());
        assert_eq!(1, board.sections.len());
        assert_eq!(3, board.sections[0].count);
    }

    #[test]
    fn a_stack_sorts_by_its_most_urgent_member() {
        let board = b(vec![p(5), P { head: Some("s1"), ..p(1) }, P { head: Some("s2"), base: "s1", ci: CiState::Failure, ..p(2) }]);
        assert_eq!(vec![1, 2, 5], rows(&board, "Live").iter().map(|r| r.number).collect::<Vec<_>>());
    }

    #[test]
    fn a_base_branch_that_is_no_open_pr_makes_a_root() {
        let row = only(vec![P { base: "merged-parent", ..p(7) }]);
        assert_eq!((0, "Ready to merge"), (row.depth, row.action.as_str()));
    }

    #[test]
    fn the_same_branch_name_in_another_repository_is_not_a_parent() {
        let board = b(vec![P { repo: "acme/x", head: Some("feat"), ..p(1) }, P { repo: "acme/y", base: "feat", ..p(2) }]);
        assert!(board.sections[0].rows.iter().all(|r| r.depth == 0));
    }

    #[test]
    fn a_pull_request_from_a_fork_is_never_a_parent() {
        let fork = PullRequest { is_cross_repository: true, head_repo: "me/web".into(), ..P { head: Some("main"), ..p(1) }.pr() };
        let board = build_with(vec![fork, P { base: "main", ..p(2) }.pr()], &[], &LocalMap::new(), &[], &none, &HashSet::new(), &HashSet::new());
        let rows = rows(&board, "Live");
        assert!(rows.iter().all(|r| r.depth == 0));
        assert!(!rows.iter().any(|r| r.action.starts_with("Waiting on")));
    }

    #[test]
    fn identical_titles_collapse_into_one_series_row() {
        let prs = || vec![P { title: Some("Sweep"), ..p(10) }, P { title: Some("Sweep"), ci: CiState::Failure, checks: vec![failing("build")], ..p(11) }, P { title: Some("Other"), ..p(12) }];
        let board = b(prs());
        let rows = rows(&board, "Live");
        let series = &rows[0];
        assert_eq!(
            ("series:acme/web|Sweep", 2, "failure", "CI failing: build", false),
            (series.key.as_str(), series.series_count, series.ci.as_str(), series.action.as_str(), series.expanded)
        );
        assert_eq!(vec![10, 11], series.members.iter().map(|m| m.number).collect::<Vec<_>>());
        assert_eq!(12, rows[1].number);
        let expanded: HashSet<String> = ["acme/web|Sweep".to_string()].into();
        let board = build_with(prs().into_iter().map(P::pr).collect(), &[], &LocalMap::new(), &[], &none, &expanded, &HashSet::new());
        assert!(rows_of(&board)[0].expanded);
        assert_eq!(3, b(prs()).sections[0].count);
    }

    fn rows_of(board: &Board) -> &Vec<BoardRow> {
        rows(board, "Live")
    }

    #[test]
    fn stacked_prs_never_form_a_series() {
        let board = b(vec![P { title: Some("Same"), head: Some("s1"), ..p(1) }, P { title: Some("Same"), head: Some("s2"), base: "s1", ..p(2) }]);
        assert_eq!(vec![(1, 0, 0), (2, 1, 0)], rows(&board, "Live").iter().map(|r| (r.number, r.depth, r.series_count)).collect::<Vec<_>>());
    }

    #[test]
    fn order_inside_a_band_is_repository_then_number() {
        let board = b(vec![P { repo: "b/z", ..p(3) }, P { repo: "a/z", ..p(2) }, P { repo: "b/z", ..p(1) }]);
        assert_eq!(vec!["a/z#2", "b/z#1", "b/z#3"], rows(&board, "Live").iter().map(|r| r.key.as_str()).collect::<Vec<_>>());
    }

    #[test]
    fn local_work_is_shown_and_a_pr_without_a_worktree_shows_nothing() {
        let tree = Worktree::new("acme/web", "b1", r"C:\Repos\.worktrees\web\b1", r"D:\Repos\.worktrees\web\b1");
        let mut local = LocalMap::new();
        local.insert(tree.canonical_path.clone(), LocalState { uncommitted: true, unpushed: Some(2) });
        let board = build_with(vec![p(1).pr(), p(2).pr()], &[tree], &local, &[], &none, &HashSet::new(), &HashSet::new());
        let rows = rows(&board, "Live");
        assert_eq!(("uncommitted changes, 2 unpushed commits", r"C:\Repos\.worktrees\web\b1"), (rows[0].local.as_str(), rows[0].local_tip.as_str()));
        assert_eq!(("", ""), (rows[1].local.as_str(), rows[1].local_tip.as_str()));
    }

    #[test]
    fn agents_are_newest_first_and_sessions_no_longer_live_are_dropped() {
        let key = PrKey::of("acme/web", 1);
        let link = |id: &str, count, at, codex| AgentLink { pr: key.clone(), session_id: id.into(), count, last_hit: at, via_codex: codex, evidence: format!("{count} tool calls") };
        let links = vec![
            link("a", 3, now() - Duration::minutes(10), false),
            link("b", 5, now() - Duration::minutes(1), true),
            link("gone", 9, now(), false),
        ];
        let describe = |id: &str| -> Option<AgentView> {
            (id != "gone").then(|| AgentView { name: format!("name-{id}"), provider: "Claude".into(), state: "working".into(), clickable: id != "b" })
        };
        let board = build_with(vec![p(1).pr()], &[], &LocalMap::new(), &links, &describe, &HashSet::new(), &HashSet::new());
        let agents = &rows(&board, "Live")[0].agents;
        assert_eq!(
            vec![("b", true, false), ("a", false, true)],
            agents.iter().map(|a| (a.session_id.as_str(), a.via_codex, a.clickable)).collect::<Vec<_>>()
        );
    }

    #[test]
    fn a_row_carries_when_it_opened_and_when_it_last_changed() {
        let row = only(vec![p(1)]);
        assert_eq!((json_time(now() - Duration::days(3)), Some(json_time(now() - Duration::days(1)))), (row.created_at, row.last_commit_at));
    }

    #[test]
    fn a_row_carries_its_failing_and_running_checks_for_the_tooltip() {
        let started = now() - Duration::minutes(3);
        let row = only(vec![P {
            ci: CiState::Failure,
            checks: vec![failing("build"), CheckInfo::new("lint", "pending", Some(started), ""), CheckInfo::new("ok", "success", None, "")],
            ..p(1)
        }]);
        assert_eq!(
            vec![("build", "failure", None), ("lint", "pending", Some(json_time(started)))],
            row.checks.iter().map(|c| (c.name.as_str(), c.state.as_str(), c.started_at.clone())).collect::<Vec<_>>()
        );
    }

    #[test]
    fn no_snapshot_yet_is_loading_and_a_failure_keeps_its_status() {
        let local = LocalMap::new();
        assert_eq!("loading", build(None, "", &[], &local, &[], &none, &HashSet::new(), None).status);
        let failed = PrSnapshot { status: PrSourceStatus::NotAuthenticated, prs: vec![], warnings: vec![], error: "run gh auth login".into(), fetched_at: now() };
        let board = build(Some(&failed), "", &[], &local, &[], &none, &HashSet::new(), None);
        assert_eq!(("gh-auth", "run gh auth login", 0), (board.status.as_str(), board.error.as_str(), board.total));
        assert_eq!(Board::default(), build(None, "", &[], &local, &[], &none, &HashSet::new(), None));
    }

    #[test]
    fn the_same_data_fetched_minutes_later_gives_the_same_board() {
        let pr = PullRequest {
            last_commit_at: Some(now() - Duration::minutes(20)),
            ..P { ci: CiState::Pending, checks: vec![CheckInfo::new("build", "pending", Some(now() - Duration::minutes(3)), "")], ..p(1) }.pr()
        };
        let at = |fetched: DateTime<Utc>| {
            let s = PrSnapshot { status: PrSourceStatus::Ok, prs: vec![pr.clone()], warnings: vec![], error: String::new(), fetched_at: fetched };
            build(Some(&s), "", &[], &LocalMap::new(), &[], &none, &HashSet::new(), None)
        };
        assert_eq!(signature(&at(now())), signature(&at(now() + Duration::minutes(7))));
    }

    #[test]
    fn series_keys_name_only_current_series() {
        let prs: Vec<PullRequest> = vec![P { title: Some("Sweep"), ..p(10) }, P { title: Some("Sweep"), ..p(11) }, P { title: Some("Other"), ..p(12) }]
            .into_iter()
            .map(P::pr)
            .collect();
        assert_eq!(HashSet::from(["acme/web|Sweep".to_string()]), series_keys(&prs));
    }
}
