use serde::{Deserialize, Serialize};

pub const SECTION_LIVE: &str = "Live";
pub const SECTION_DRAFT: &str = "Draft";
const SERIES_KEY_PREFIX: &str = "series:";

/// The pull requests column (`PrBoardBuilder.Build`). It is `snapshot.prs`, the `board` of a `prs`
/// event, and the `board` of the toggle responses.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Board {
    /// `loading`, `ok`, `gh-missing`, `gh-auth` or `failed`.
    pub status: String,
    pub error: String,
    pub warnings: Vec<String>,
    pub fetched_at: Option<String>,
    pub stale_after_seconds: i32,
    pub total: i32,
    pub sections: Vec<BoardSection>,
}

impl Default for Board {
    fn default() -> Self {
        Self {
            status: "loading".into(),
            error: String::new(),
            warnings: Vec::new(),
            fetched_at: None,
            stale_after_seconds: 150,
            total: 0,
            sections: Vec::new(),
        }
    }
}

/// `Live` or `Draft`. `count` counts a series as its member count.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct BoardSection {
    pub name: String,
    pub count: i32,
    pub rows: Vec<BoardRow>,
    pub collapsed: bool,
}

/// One row of a section: a pull request (stacked under its parent by `depth`), or a series of
/// same-titled pull requests whose `members` are rows of their own at depth 1.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct BoardRow {
    /// `owner/repo#123` (repo lowercased) for a pull request, `series:<repo>|<title>` for a series.
    pub key: String,
    pub depth: i32,
    /// `success`, `pending`, `failure` or `none`.
    pub ci: String,
    /// Every check not yet green.
    pub checks: Vec<BoardCheck>,
    pub repo: String,
    pub number: i32,
    pub title: String,
    pub url: String,
    pub action: String,
    pub action_tip: String,
    /// Urgency 1 (act now) to 4 (nothing to do).
    pub band: i32,
    pub agents: Vec<BoardAgent>,
    pub created_at: String,
    pub last_commit_at: Option<String>,
    pub local: String,
    pub local_tip: String,
    /// `draft` or `live` when a stacked row differs from its root, else empty.
    pub marker: String,
    pub series_count: i32,
    pub expanded: bool,
    pub members: Vec<BoardRow>,
}

impl Default for BoardRow {
    fn default() -> Self {
        Self {
            key: String::new(),
            depth: 0,
            ci: "none".into(),
            checks: Vec::new(),
            repo: String::new(),
            number: 0,
            title: String::new(),
            url: String::new(),
            action: String::new(),
            action_tip: String::new(),
            band: 0,
            agents: Vec::new(),
            created_at: String::new(),
            last_commit_at: None,
            local: String::new(),
            local_tip: String::new(),
            marker: String::new(),
            series_count: 0,
            expanded: false,
            members: Vec::new(),
        }
    }
}

impl BoardRow {
    pub fn is_series(&self) -> bool {
        self.key.starts_with(SERIES_KEY_PREFIX)
    }

    /// The key `POST /desktop/prs/toggle-series` takes: the row key without its `series:` prefix.
    pub fn series_key(&self) -> Option<&str> {
        self.key.strip_prefix(SERIES_KEY_PREFIX)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct BoardCheck {
    pub name: String,
    pub state: String,
    pub started_at: Option<String>,
}

/// A session attributed to a pull request. `clickable` is false for a headless thread with no
/// terminal; `tip` is the attribution evidence.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct BoardAgent {
    pub session_id: String,
    pub name: String,
    pub provider: String,
    pub state: String,
    pub via_codex: bool,
    pub clickable: bool,
    pub tip: String,
}

/// `POST /desktop/prs/toggle-section`: `Live` or `Draft`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ToggleSectionRequest {
    pub name: String,
}

/// `POST /desktop/prs/toggle-series`: a series key, `owner/repo|title` (see [`BoardRow::series_key`]).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ToggleSeriesRequest {
    pub key: String,
}

/// `200` from either toggle route.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct PrBoardResponse {
    pub board: Board,
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::test_util::round_trip;

    pub(crate) const BOARD_JSON: &str = r##"{
  "status": "ok",
  "error": "",
  "warnings": ["trainerroad/legacy: repository not found"],
  "fetchedAt": "2026-12-18T09:00:00.1234567Z",
  "staleAfterSeconds": 150,
  "total": 5,
  "sections": [
    {
      "name": "Live",
      "count": 4,
      "rows": [
        {
          "key": "jeremy/sessiondeck#101", "depth": 0, "ci": "failure",
          "checks": [{"name": "build", "state": "failure", "startedAt": "2026-12-18T08:50:00Z"}, {"name": "ui", "state": "pending", "startedAt": null}],
          "repo": "jeremy/SessionDeck", "number": 101, "title": "Phase 1 daemon", "url": "https://github.com/jeremy/SessionDeck/pull/101",
          "action": "CI failing: build", "actionTip": "CI failing: build\nCI running", "band": 1,
          "agents": [{"sessionId": "s1", "name": "p1-daemon", "provider": "Claude", "state": "Working", "viaCodex": false, "clickable": true, "tip": "12 tool calls in the worktree"}],
          "createdAt": "2026-12-10T10:00:00Z", "lastCommitAt": "2026-12-18T08:45:00Z",
          "local": "uncommitted changes, 2 unpushed commits", "localTip": "C:\\Data\\Repos\\.worktrees\\SessionDeck\\p1",
          "marker": "", "seriesCount": 0, "expanded": false, "members": []
        },
        {
          "key": "jeremy/sessiondeck#102", "depth": 1, "ci": "success", "checks": [],
          "repo": "jeremy/SessionDeck", "number": 102, "title": "Phase 2 protocol", "url": "https://github.com/jeremy/SessionDeck/pull/102",
          "action": "Waiting on #101", "actionTip": "Waiting on #101", "band": 3, "agents": [],
          "createdAt": "2026-12-11T10:00:00Z", "lastCommitAt": null, "local": "", "localTip": "",
          "marker": "draft", "seriesCount": 0, "expanded": false, "members": []
        },
        {
          "key": "series:trainerroad/trainerroadweb|Cleanup wave", "depth": 0, "ci": "pending", "checks": [],
          "repo": "trainerroad/TrainerRoadWeb", "number": 200, "title": "Cleanup wave", "url": "",
          "action": "CI running", "actionTip": "#200: CI running\n#201: Ready to merge", "band": 2,
          "agents": [{"sessionId": "s2", "name": "cleanup", "provider": "Codex", "state": "Idle", "viaCodex": true, "clickable": false, "tip": "gh pr 200"}],
          "createdAt": "2026-12-12T10:00:00Z", "lastCommitAt": "2026-12-12T11:00:00Z",
          "local": "1 with local changes", "localTip": "#201: uncommitted changes",
          "marker": "", "seriesCount": 2, "expanded": true,
          "members": [
            {"key": "trainerroad/trainerroadweb#200", "depth": 1, "ci": "pending", "checks": [{"name": "teamcity", "state": "pending", "startedAt": "2026-12-18T08:59:00Z"}], "repo": "trainerroad/TrainerRoadWeb", "number": 200, "title": "Cleanup wave", "url": "https://github.com/trainerroad/TrainerRoadWeb/pull/200", "action": "CI running", "actionTip": "CI running", "band": 2, "agents": [], "createdAt": "2026-12-12T10:00:00Z", "lastCommitAt": "2026-12-12T11:00:00Z", "local": "", "localTip": "", "marker": "", "seriesCount": 0, "expanded": false, "members": []},
            {"key": "trainerroad/trainerroadweb#201", "depth": 1, "ci": "success", "checks": [], "repo": "trainerroad/TrainerRoadWeb", "number": 201, "title": "Cleanup wave", "url": "https://github.com/trainerroad/TrainerRoadWeb/pull/201", "action": "Ready to merge", "actionTip": "Ready to merge", "band": 4, "agents": [], "createdAt": "2026-12-12T10:05:00Z", "lastCommitAt": null, "local": "uncommitted changes", "localTip": "C:\\Repos\\.worktrees\\TrainerRoadWeb\\c201", "marker": "", "seriesCount": 0, "expanded": false, "members": []}
          ]
        }
      ],
      "collapsed": false
    },
    {
      "name": "Draft",
      "count": 1,
      "rows": [
        {"key": "jeremy/sessiondeck#103", "depth": 0, "ci": "none", "checks": [], "repo": "jeremy/SessionDeck", "number": 103, "title": "Spike", "url": "https://github.com/jeremy/SessionDeck/pull/103", "action": "Draft, no checks", "actionTip": "Draft, no checks", "band": 4, "agents": [], "createdAt": "2026-12-13T10:00:00Z", "lastCommitAt": null, "local": "", "localTip": "", "marker": "", "seriesCount": 0, "expanded": false, "members": []}
      ],
      "collapsed": true
    }
  ]
}"##;

    #[test]
    fn board_with_stack_and_series_round_trips() {
        let b: Board = round_trip(BOARD_JSON);
        assert_eq!(b.status, "ok");
        assert_eq!(b.total, 5);
        let live = &b.sections[0];
        assert_eq!(live.name, SECTION_LIVE);
        assert_eq!(live.rows[0].checks[1].started_at, None);
        assert_eq!(live.rows[0].agents[0].tip, "12 tool calls in the worktree");
        assert_eq!(live.rows[1].depth, 1);
        assert_eq!(live.rows[1].marker, "draft");
        let series = &live.rows[2];
        assert!(series.is_series());
        assert_eq!(series.series_key(), Some("trainerroad/trainerroadweb|Cleanup wave"));
        assert_eq!(series.series_count, 2);
        assert!(series.expanded);
        assert_eq!(series.members.len(), 2);
        assert!(!series.members[0].is_series());
        assert!(series.agents[0].via_codex && !series.agents[0].clickable);
        assert!(b.sections[1].collapsed);
    }

    #[test]
    fn loading_board_matches_csharp_placeholder() {
        let b: Board = round_trip(
            r#"{"status":"loading","error":"","warnings":[],"fetchedAt":null,"staleAfterSeconds":150,"total":0,"sections":[]}"#,
        );
        assert_eq!(b, Board::default());
    }

    #[test]
    fn toggle_requests_and_response() {
        assert_eq!(serde_json::to_string(&ToggleSectionRequest { name: "Draft".into() }).unwrap(), r#"{"name":"Draft"}"#);
        assert_eq!(serde_json::to_string(&ToggleSeriesRequest { key: "a/b|t".into() }).unwrap(), r#"{"key":"a/b|t"}"#);
        let r: PrBoardResponse = round_trip(&format!(r#"{{"board":{BOARD_JSON}}}"#));
        assert_eq!(r.board.sections.len(), 2);
    }
}
