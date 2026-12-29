use serde::{Deserialize, Serialize};

/// One deck session as the loopback desktop client sees it: every phone `CatalogEntry` field plus
/// what a desktop needs to attach (`port`, `token`) and draw the row. `state` is a `SessionState`
/// name (`Working`, `Awaiting`, `Completed`, `Idle`, `Error`, `Scheduled`, ...).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct DesktopSessionEntry {
    pub host_id: String,
    pub session_id: String,
    pub provider: String,
    pub name: String,
    pub model_chip: String,
    pub effort: String,
    pub state: String,
    pub state_since_ms: i64,
    pub subagents: i32,
    pub group: String,
    pub group_order: i32,
    pub sort_priority: i32,
    pub cwd: String,
    pub host_exited: bool,
    pub mobile_ready: bool,
    pub read_at_ms: i64,
    /// `"chat"` for a conversation pane, otherwise a terminal.
    pub kind: String,
    pub chat_ready: bool,

    pub port: u16,
    pub token: String,
    pub protocol: i32,
    pub chat_revision: i32,
    pub pid: i32,
    pub version: String,
    pub raw_status: String,
    pub context_pct: i32,
    pub context_tokens: i64,
    pub context_window: i64,
    pub last_tool: String,
    pub api_error: bool,
    pub error_text: String,
    pub subagents_total: i32,
    pub background_tasks: i32,
    pub background_work: i32,
    pub background_shells: i32,
    pub is_background_agent: bool,
    pub is_unread: bool,
    pub update_pending: bool,
    pub installed_version: String,
    pub host_behind: bool,
    pub env_behind: bool,
    pub can_restart: bool,
    pub profile: String,
    pub transcript_path: String,
    pub title: String,
    pub row_tooltip: String,
    pub state_updated_at_ms: i64,
    pub state_tooltip: String,
    pub model_tooltip: String,
    pub subagent_tooltip: String,
    /// The host process and the agent process it runs; `pid` is the CLI's own as the scan found it.
    pub host_pid: i32,
    pub child_pid: i32,
    /// True while the chat process and host have been unloaded to save memory; wakes on demand.
    pub hibernated: bool,
}

impl DesktopSessionEntry {
    pub fn is_chat(&self) -> bool {
        self.kind == "chat"
    }
}

/// A live CLI session no deck host runs: offered for Adopt, never a row.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ExternalSessionEntry {
    pub session_id: String,
    pub provider: String,
    pub pid: i32,
    pub name: String,
    pub cwd: String,
    pub state: String,
    pub model_chip: String,
    pub kind: String,
    pub transcript_path: String,
}

/// `external_count` leaves out background agents (they have no terminal to adopt), so it can be
/// smaller than `external.len()`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct DesktopSessionsPayload {
    pub sessions: Vec<DesktopSessionEntry>,
    pub external: Vec<ExternalSessionEntry>,
    pub external_count: i32,
}

/// `POST /desktop/sessions`. `provider` is required (`Claude`, `Heretic`, `Codex`, `Agy`,
/// `OpenCode`, `Shell`); empty strings mean "not given".
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct DesktopStartRequest {
    pub provider: String,
    pub cwd: String,
    pub name: String,
    pub prompt: String,
    pub model: String,
    pub effort: String,
    pub chat: bool,
    pub profile: String,
}

/// `201` from `POST /desktop/sessions`, `/desktop/sessions/adopt` and `/desktop/sessions/mcp-auth`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct HostLaunchResult {
    pub host_id: String,
    pub port: u16,
    pub token: String,
    pub kind: String,
    pub provider: String,
}

/// `200` from `POST /desktop/sessions/{id}/restart` (no request body) and `/wake`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct HostRestartResult {
    pub old_host_id: String,
    pub new_host_id: String,
    pub port: u16,
    pub token: String,
    pub kind: String,
    pub provider: String,
}

/// Optional body for `POST /desktop/sessions/{id}/wake`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct WakeRequest {
    #[serde(skip_serializing_if = "String::is_empty")]
    pub prompt: String,
}

/// `200` from `POST /desktop/sessions/hibernate-idle`: how many idle chat sessions were hibernated.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct HibernateIdleResponse {
    pub count: i32,
}

/// `200` from `GET /desktop/sessions/{id}/transcript`: read-only cached chat stream for a hibernated session.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct HibernatedTranscript {
    pub session: String,
    pub title: String,
    pub lines: Vec<String>,
}

/// `POST /desktop/sessions/adopt`. The daemon reads only `sessionId` and `chat` and takes the pid,
/// provider and folder from its own last scan, so the rest are sent only when set.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct AdoptRequest {
    pub session_id: String,
    #[serde(skip_serializing_if = "is_zero")]
    pub pid: i32,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub provider: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub cwd: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub name: String,
    pub chat: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub profile: String,
}

fn is_zero(v: &i32) -> bool {
    *v == 0
}

/// `POST /desktop/sessions/mcp-auth`: open an Antigravity terminal on `/mcp` for `server`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct McpAuthRequest {
    pub host_id: String,
    pub server: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct OpenLinkRequest {
    pub uri: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct OpenLinkResult {
    pub action: String,
    pub target: String,
    pub opened: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ClaudeProfileDto {
    pub name: String,
    pub config_dir: String,
    pub label: String,
}

/// `GET /desktop/profiles` and `snapshot.profiles`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ProfilesResult {
    pub heretic_available: bool,
    pub accounts: Vec<ClaudeProfileDto>,
}

/// `POST /desktop/firewall`. With no port the daemon uses the configured gateway port.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct FirewallRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct FirewallResult {
    pub ok: bool,
    pub error: String,
}

/// `POST /desktop/read` (answered `204`).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ReadRequest {
    pub session_id: String,
}

/// `200` from `POST /desktop/read-all`: how many sessions were marked read.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ReadAllResponse {
    pub count: i32,
}

/// `POST /desktop/visibility` (answered `204`). An empty `active_host_id` means none.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct VisibilityRequest {
    pub visible: bool,
    pub focused: bool,
    pub active_host_id: String,
    pub has_pr_pane: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shown_host_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct FocusExternalRequest {
    pub session_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct FocusExternalResponse {
    pub focused: bool,
}

/// The body of every `4xx` a route answers with a reason (`DesktopResponse.Error`), and of a failed
/// MCP mutation.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ErrorResponse {
    pub error: String,
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::test_util::round_trip;
    use serde_json::json;

    pub(crate) const ENTRY_JSON: &str = r#"{"hostId":"a1b2c3d4","sessionId":"0b341f64-fa57-447d-9714-69ffdcf01e2d","provider":"Claude","name":"p2-protocol","modelChip":"Opus 5.5","effort":"high","state":"Working","stateSinceMs":1766048400000,"subagents":2,"group":"SessionDeck","groupOrder":1,"sortPriority":1,"cwd":"C:\\Data\\Repos\\.worktrees\\SessionDeck\\p2-protocol","hostExited":false,"mobileReady":false,"readAtMs":1766048300000,"kind":"chat","chatReady":true,"port":53111,"token":"0f1e2d3c4b5a69788796a5b4c3d2e1f0","protocol":2,"chatRevision":11,"pid":31544,"version":"2.1.330","rawStatus":"busy","contextPct":37,"contextTokens":74000,"contextWindow":200000,"lastTool":"Bash","apiError":false,"errorText":"","subagentsTotal":5,"backgroundTasks":1,"backgroundWork":1,"backgroundShells":0,"isBackgroundAgent":false,"isUnread":true,"updatePending":false,"installedVersion":"2.1.330","hostBehind":false,"envBehind":false,"canRestart":true,"profile":"","transcriptPath":"C:\\Users\\Jeremy\\.claude\\projects\\D--Data-Repos\\0b341f64.jsonl","title":"Implement sd-protocol","rowTooltip":"Working · Bash","stateUpdatedAtMs":1766048401234,"stateTooltip":"Working","modelTooltip":"Claude Code · claude-opus-5-5 · high effort","subagentTooltip":"2 subagents working · 5 this session","hostPid":30100,"childPid":31544,"hibernated":false}"#;

    #[test]
    fn desktop_session_entry_round_trip() {
        let e: DesktopSessionEntry = round_trip(ENTRY_JSON);
        assert_eq!(e.host_id, "a1b2c3d4");
        assert_eq!(e.port, 53111);
        assert_eq!(e.chat_revision, 11);
        assert!(e.is_chat());
        assert!(e.is_unread);
        assert_eq!(e.state_updated_at_ms, 1766048401234);
    }

    #[test]
    fn an_entry_from_a_daemon_without_part_tooltips_or_pids_reads_as_empty() {
        let mut old: serde_json::Value = serde_json::from_str(ENTRY_JSON).unwrap();
        let fields = old.as_object_mut().unwrap();
        for key in ["stateTooltip", "modelTooltip", "subagentTooltip", "hostPid", "childPid"] {
            assert!(fields.remove(key).is_some(), "the sample carries {key}");
        }
        let e: DesktopSessionEntry = serde_json::from_value(old).unwrap();
        assert_eq!((e.state_tooltip.as_str(), e.model_tooltip.as_str(), e.subagent_tooltip.as_str()), ("", "", ""));
        assert_eq!((e.host_pid, e.child_pid), (0, 0));
        let full: DesktopSessionEntry = serde_json::from_str(ENTRY_JSON).unwrap();
        assert_eq!((full.host_pid, full.child_pid, full.state_tooltip.as_str()), (30100, 31544, "Working"));
        assert_eq!(full.subagent_tooltip, "2 subagents working · 5 this session");
    }

    #[test]
    fn sessions_payload_round_trip() {
        let json = format!(
            r#"{{"sessions":[{ENTRY_JSON}],"external":[{{"sessionId":"019b-codex","provider":"Codex","pid":2200,"name":"codex thread","cwd":"C:\\Users\\Jeremy","state":"Idle","modelChip":"gpt-5.5","kind":"tui","transcriptPath":""}},{{"sessionId":"bg-1","provider":"Claude","pid":2300,"name":"bg","cwd":"C:\\","state":"Working","modelChip":"","kind":"bg","transcriptPath":""}}],"externalCount":1}}"#
        );
        let p: DesktopSessionsPayload = round_trip(&json);
        assert_eq!(p.sessions.len(), 1);
        assert_eq!(p.external.len(), 2);
        assert_eq!(p.external_count, 1);
        assert_eq!(p.external[0].pid, 2200);
    }

    #[test]
    fn requests_serialize_to_the_shapes_the_daemon_reads() {
        let start = DesktopStartRequest { provider: "Agy".into(), cwd: r"C:\Data".into(), chat: true, ..Default::default() };
        assert_eq!(
            serde_json::to_value(&start).unwrap(),
            json!({"provider":"Agy","cwd":"C:\\Data","name":"","prompt":"","model":"","effort":"","chat":true,"profile":""})
        );
        let partial: DesktopStartRequest = serde_json::from_str(r#"{"provider":"Codex"}"#).unwrap();
        assert_eq!(partial.provider, "Codex");
        assert!(!partial.chat);

        let adopt = AdoptRequest { session_id: "s1".into(), chat: true, ..Default::default() };
        assert_eq!(serde_json::to_value(&adopt).unwrap(), json!({"sessionId":"s1","chat":true}));
        let full: AdoptRequest = round_trip(
            r#"{"sessionId":"s1","pid":42,"provider":"Claude","cwd":"C:\\","name":"n","chat":false,"profile":"work"}"#,
        );
        assert_eq!(full.pid, 42);

        assert_eq!(
            serde_json::to_value(McpAuthRequest { host_id: "h1".into(), server: "github".into() }).unwrap(),
            json!({"hostId":"h1","server":"github"})
        );
        assert_eq!(serde_json::to_value(ReadRequest { session_id: "s".into() }).unwrap(), json!({"sessionId":"s"}));
        assert_eq!(
            serde_json::to_value(VisibilityRequest { visible: true, focused: false, active_host_id: "h1".into(), has_pr_pane: true, shown_host_ids: Vec::new() })
                .unwrap(),
            json!({"visible":true,"focused":false,"activeHostId":"h1","hasPrPane":true})
        );
        assert_eq!(
            serde_json::to_value(VisibilityRequest { visible: true, focused: true, active_host_id: "h1".into(), has_pr_pane: false, shown_host_ids: vec!["h1".into(), "h2".into()] })
                .unwrap(),
            json!({"visible":true,"focused":true,"activeHostId":"h1","hasPrPane":false,"shownHostIds":["h1","h2"]})
        );
        assert_eq!(serde_json::to_value(FocusExternalRequest { session_id: "s".into() }).unwrap(), json!({"sessionId":"s"}));
        assert_eq!(serde_json::to_value(OpenLinkRequest { uri: "file:///C:/x.png".into() }).unwrap(), json!({"uri":"file:///C:/x.png"}));
        assert_eq!(serde_json::to_value(FirewallRequest::default()).unwrap(), json!({}));
        assert_eq!(serde_json::to_value(FirewallRequest { port: Some(7421) }).unwrap(), json!({"port":7421}));
    }

    #[test]
    fn responses_round_trip() {
        let l: HostLaunchResult = round_trip(r#"{"hostId":"h1","port":50111,"token":"t","kind":"chat","provider":"Agy"}"#);
        assert_eq!(l.kind, "chat");
        let r: HostRestartResult =
            round_trip(r#"{"oldHostId":"h1","newHostId":"h2","port":50112,"token":"t2","kind":"terminal","provider":"Codex"}"#);
        assert_eq!(r.new_host_id, "h2");
        let o: OpenLinkResult = round_trip(r#"{"action":"reveal","target":"C:\\x\\run.ps1","opened":true}"#);
        assert_eq!(o.action, "reveal");
        let p: ProfilesResult = round_trip(
            r#"{"hereticAvailable":true,"accounts":[{"name":"work","configDir":"C:\\Users\\Jeremy\\.claude-accounts\\work","label":"work@example.com"}]}"#,
        );
        assert_eq!(p.accounts[0].config_dir, r"C:\Users\Jeremy\.claude-accounts\work");
        let f: FirewallResult = round_trip(r#"{"ok":false,"error":"The operation was canceled by the user."}"#);
        assert!(!f.ok);
        let ok: FirewallResult = round_trip(r#"{"ok":true,"error":""}"#);
        assert!(ok.ok);
        let c: ReadAllResponse = round_trip(r#"{"count":3}"#);
        assert_eq!(c.count, 3);
        let fe: FocusExternalResponse = round_trip(r#"{"focused":true}"#);
        assert!(fe.focused);
        let e: ErrorResponse = round_trip(r#"{"error":"provider is required"}"#);
        assert_eq!(e.error, "provider is required");
        let w: WakeRequest = round_trip(r#"{"prompt":"continue"}"#);
        assert_eq!(w.prompt, "continue");
        assert_eq!(serde_json::to_value(WakeRequest::default()).unwrap(), json!({}));
        let hi: HibernateIdleResponse = round_trip(r#"{"count":12}"#);
        assert_eq!(hi.count, 12);
        let tr: HibernatedTranscript = round_trip(r#"{"session":"s1","title":"T","lines":["{\"type\":\"user\"}"]}"#);
        assert_eq!((tr.session.as_str(), tr.title.as_str(), tr.lines.len()), ("s1", "T", 1));
    }
}
