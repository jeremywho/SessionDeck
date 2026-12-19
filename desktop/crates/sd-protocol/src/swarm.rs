use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// `GET /sessions/{id}/swarm[?etag=]` (`AgySwarmBoard.ReadBoard`). One type for its three shapes:
/// `{exists:false, etag:"none"}` (no swarm yet), `{exists:true, unchanged:true, etag}` (nothing
/// changed since `etag`), and the full board, where every other field is filled in.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SwarmBoardSnapshot {
    pub exists: bool,
    pub unchanged: bool,
    /// Pass back as `?etag=`. A trailing `:p` marks a pending tool failure that settles with time.
    pub etag: String,
    pub conversation: String,
    pub title: String,
    pub head: i64,
    pub total_posts: i32,
    pub omitted_posts: i32,
    pub channels: Vec<String>,
    pub plan: Option<SwarmPlan>,
    pub members: Vec<SwarmMember>,
    pub posts: Vec<SwarmPost>,
}

impl SwarmBoardSnapshot {
    /// A full board: the swarm exists and this response carries its content.
    pub fn has_content(&self) -> bool {
        self.exists && !self.unchanged
    }
}

/// `plan.json`. `tasks` maps a task name to its description; a thread's `tasks` lists task names.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SwarmPlan {
    pub goal: Option<SwarmGoal>,
    pub tasks: BTreeMap<String, String>,
    pub threads: Vec<SwarmThread>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SwarmGoal {
    pub title: String,
    pub line: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SwarmThread {
    pub id: String,
    pub title: String,
    pub goal: String,
    pub tasks: Vec<String>,
}

/// A roster entry, coordinator first. `state` is `working`, `waiting` or `killed`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SwarmMember {
    pub name: String,
    pub conversation: String,
    pub role: String,
    pub model: String,
    pub workspace_mode: String,
    pub wake_mode: String,
    pub state: String,
    pub activity: String,
    pub steps: i32,
    pub posts: i32,
    pub unread: i64,
    pub last_post_seq: i64,
    pub last_post_at: Option<String>,
    pub failed: bool,
    pub fail_kind: String,
    pub fail_text: String,
    pub done: bool,
    pub killed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SwarmPost {
    pub seq: i64,
    pub agent: String,
    /// `main` when the post named none.
    pub channel: String,
    pub kind: String,
    pub text: String,
    pub timestamp: Option<String>,
    /// Roster names the post `@`-mentions.
    pub mentions: Vec<String>,
    /// The post mentions `@all`.
    pub all: bool,
}

/// `GET /sessions/{id}/swarm/member?conversation=<uuid>[&etag=]` (`AgySwarmBoard.ReadMember`):
/// `{unchanged:true, etag}` or the member's newest transcript steps.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SwarmMemberTranscript {
    pub unchanged: bool,
    pub etag: String,
    pub member: Option<SwarmMemberInfo>,
    pub total_steps: i32,
    pub shown_steps: i32,
    pub items: Vec<SwarmMemberItem>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SwarmMemberInfo {
    pub name: String,
    pub conversation: String,
    pub role: String,
    pub model: String,
    pub workspace_mode: String,
    pub state: String,
    pub activity: String,
    pub steps: i32,
    pub failed: bool,
    pub fail_kind: String,
    pub fail_text: String,
    pub killed: bool,
}

/// One transcript step. A planner step's calls carry the outcome of the step that answered them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum SwarmMemberItem {
    User {
        index: i32,
        timestamp: Option<String>,
        text: String,
    },
    System {
        index: i32,
        timestamp: Option<String>,
        text: String,
    },
    Error {
        index: i32,
        timestamp: Option<String>,
        text: String,
    },
    Planner {
        index: i32,
        timestamp: Option<String>,
        thinking: String,
        gist: String,
        content: String,
        calls: Vec<SwarmMemberCall>,
    },
    /// A step kind this build does not know.
    #[serde(other)]
    Unknown,
}

/// `args` is a preview (`key: value` lines), not the call's arguments object.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SwarmMemberCall {
    pub name: String,
    pub brief: String,
    pub args: String,
    pub status: String,
    pub output: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::{round_trip, struct_round_trip};

    #[test]
    fn board_without_swarm() {
        let b: SwarmBoardSnapshot = struct_round_trip(r#"{"exists":false,"etag":"none"}"#);
        assert!(!b.exists && !b.unchanged && !b.has_content());
        assert_eq!(b.etag, "none");
        assert!(b.members.is_empty() && b.plan.is_none());
    }

    #[test]
    fn board_unchanged_since_etag() {
        let b: SwarmBoardSnapshot = struct_round_trip(
            r#"{"exists":true,"unchanged":true,"etag":"639012345678901234:812|639012345678901299:40211|0:0|coord=639012345678909999:120034:p"}"#,
        );
        assert!(b.exists && b.unchanged && !b.has_content());
        assert!(b.etag.ends_with(":p"));
        assert!(b.posts.is_empty());
    }

    #[test]
    fn full_board_round_trips() {
        let json = r#"{
  "exists": true,
  "unchanged": false,
  "etag": "1:2|3:4|5:6|coordinator=7:8|worker-1=9:10",
  "conversation": "0b341f64-fa57-447d-9714-69ffdcf01e2d",
  "title": "Native desktop",
  "head": 57,
  "totalPosts": 402,
  "omittedPosts": 2,
  "channels": ["main", "review"],
  "plan": {
    "goal": {"title": "Ship sd-protocol", "line": "Typed wire schemas"},
    "tasks": {"schemas": "Write the Rust types", "tests": "Golden JSON tests"},
    "threads": [{"id": "t1", "title": "Protocol", "goal": "All modules", "tasks": ["schemas", "tests"]}]
  },
  "members": [
    {"name": "coordinator", "conversation": "0b341f64-fa57-447d-9714-69ffdcf01e2d", "role": "coordinator", "model": "gemini-4-neon", "workspaceMode": "", "wakeMode": "anything", "state": "waiting", "activity": "", "steps": 120, "posts": 20, "unread": 0, "lastPostSeq": 57, "lastPostAt": "2026-12-18T09:00:00.0000000Z", "failed": false, "failKind": "", "failText": "", "done": false, "killed": false},
    {"name": "worker-1", "conversation": "6c1a9f1e-1111-4a4a-8888-0123456789ab", "role": "worker", "model": "", "workspaceMode": "worktree", "wakeMode": "mentions", "state": "working", "activity": "Run cargo test", "steps": 33, "posts": 4, "unread": 3, "lastPostSeq": 54, "lastPostAt": null, "failed": true, "failKind": "tool", "failText": "exit code 101", "done": false, "killed": false}
  ],
  "posts": [
    {"seq": 56, "agent": "worker-1", "channel": "main", "kind": "", "text": "@coordinator [done] schemas", "timestamp": "2026-12-18T08:59:00.0000000Z", "mentions": ["coordinator"], "all": false},
    {"seq": 57, "agent": "coordinator", "channel": "review", "kind": "brief", "text": "@all review please", "timestamp": null, "mentions": [], "all": true}
  ]
}"#;
        let b: SwarmBoardSnapshot = round_trip(json);
        assert!(b.has_content());
        assert_eq!(b.head, 57);
        assert_eq!(b.omitted_posts, 2);
        let plan = b.plan.as_ref().unwrap();
        assert_eq!(plan.goal.as_ref().unwrap().title, "Ship sd-protocol");
        assert_eq!(plan.tasks["tests"], "Golden JSON tests");
        assert_eq!(plan.threads[0].tasks, vec!["schemas", "tests"]);
        assert_eq!(b.members[1].unread, 3);
        assert!(b.members[1].last_post_at.is_none());
        assert_eq!(b.members[1].fail_kind, "tool");
        assert!(b.posts[1].all);
        assert!(b.posts[1].timestamp.is_none());
    }

    #[test]
    fn plan_without_goal() {
        let p: SwarmPlan = round_trip(r#"{"goal":null,"tasks":{},"threads":[{"id":"","title":"","goal":"","tasks":["a"]}]}"#);
        assert!(p.goal.is_none());
    }

    #[test]
    fn member_unchanged() {
        let m: SwarmMemberTranscript = struct_round_trip(r#"{"unchanged":true,"etag":"1:2|3:4"}"#);
        assert!(m.unchanged);
        assert!(m.member.is_none());
    }

    #[test]
    fn member_transcript_round_trips() {
        let json = r#"{
  "unchanged": false,
  "etag": "1:2|3:4:p",
  "member": {"name": "worker-1", "conversation": "6c1a9f1e-1111-4a4a-8888-0123456789ab", "role": "worker", "model": "", "workspaceMode": "worktree", "state": "working", "activity": "Run cargo test", "steps": 33, "failed": false, "failKind": "", "failText": "", "killed": false},
  "totalSteps": 412,
  "shownSteps": 4,
  "items": [
    {"kind": "user", "index": 0, "timestamp": "2026-12-18T08:00:00.0000000Z", "text": "Write the schemas"},
    {"kind": "planner", "index": 1, "timestamp": "2026-12-18T08:00:05.0000000Z", "thinking": "**Plan**\nRead the C#", "gist": "Plan", "content": "", "calls": [
      {"name": "run_command", "brief": "Run cargo test", "args": "CommandLine: cargo test\nCwd: C:\\x", "status": "error", "output": "exit code 101"},
      {"name": "view_file", "brief": "Read lib.rs", "args": "AbsolutePath: C:\\x\\lib.rs", "status": "", "output": ""}
    ]},
    {"kind": "system", "index": 2, "timestamp": null, "text": "Checkpoint"},
    {"kind": "error", "index": 3, "timestamp": "2026-12-18T08:01:00.0000000Z", "text": "Model error"}
  ]
}"#;
        let m: SwarmMemberTranscript = round_trip(json);
        assert_eq!(m.total_steps, 412);
        assert_eq!(m.member.as_ref().unwrap().workspace_mode, "worktree");
        match &m.items[1] {
            SwarmMemberItem::Planner { gist, calls, .. } => {
                assert_eq!(gist, "Plan");
                assert_eq!(calls[0].status, "error");
                assert!(calls[0].args.contains("cargo test"));
            }
            other => panic!("expected planner, got {other:?}"),
        }
        assert!(matches!(&m.items[2], SwarmMemberItem::System { timestamp: None, .. }));
        assert!(matches!(&m.items[3], SwarmMemberItem::Error { .. }));
    }

    #[test]
    fn unknown_member_item_kind_does_not_fail_the_transcript() {
        let m: SwarmMemberTranscript = serde_json::from_str(
            r#"{"unchanged":false,"etag":"e","items":[{"kind":"checkpoint","index":9,"whatever":1},{"kind":"user","index":1,"timestamp":null,"text":"hi"}]}"#,
        )
        .unwrap();
        assert_eq!(m.items[0], SwarmMemberItem::Unknown);
        assert!(matches!(&m.items[1], SwarmMemberItem::User { text, .. } if text == "hi"));
    }
}
