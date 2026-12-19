use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// `GET /sessions/{id}/mcp[?probe=0]` and the `200` of a successful `POST` (`AgyMcp.ReadSnapshotAsync`).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct McpSnapshot {
    pub cwd: String,
    pub workspace_root: String,
    pub global_config_path: String,
    pub has_global_config: bool,
    /// Where a workspace server would be written; empty when the session has no workspace folder.
    pub workspace_config_path: String,
    pub has_workspace_config: bool,
    pub probed: bool,
    /// Workspace, then global, then workspace plugins, then global plugins; a later name is `shadowed`.
    pub servers: Vec<McpServer>,
    /// Tool caches under `mcp/` for names no config lists.
    pub orphaned_caches: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct McpServer {
    pub name: String,
    /// `workspace`, `global` or `plugin`.
    pub scope: String,
    pub plugin: String,
    pub config_path: String,
    pub editable: bool,
    pub shadowed: bool,
    /// `http` or `stdio` (empty when the entry has neither a URL nor a command).
    pub transport: String,
    /// The URL, or the command line.
    pub target: String,
    pub url: String,
    pub command: String,
    pub args: Vec<String>,
    pub disabled: bool,
    pub timeout_seconds: Option<i32>,
    pub auth_provider_type: String,
    pub has_headers: bool,
    pub header_keys: Vec<String>,
    pub env_keys: Vec<String>,
    // C#'s camelCase policy lowercases only the first letter, so these keep "OAuth".
    #[serde(rename = "hasManualOAuth")]
    pub has_manual_oauth: bool,
    #[serde(rename = "hasOAuthToken")]
    pub has_oauth_token: bool,
    pub needs_auth: bool,
    pub status: McpServerStatus,
    pub status_detail: String,
    pub tools: Vec<McpTool>,
    pub tools_cached_at: Option<String>,
    pub enabled_tools: Vec<String>,
    pub disabled_tools: Vec<String>,
}

/// `AgyMcp.DeriveStatus`. A status this build does not know reads as `Unknown`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpServerStatus {
    Disabled,
    Shadowed,
    Error,
    Configured,
    Authenticated,
    NeedsAuth,
    Reachable,
    Unreachable,
    #[default]
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct McpTool {
    pub name: String,
    /// First line of the description, at most 160 characters.
    pub summary: String,
    pub description: String,
    pub disabled: bool,
    pub eager: bool,
    pub background: String,
}

/// `workspace` or `global` (plugin servers are read-only).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum McpScope {
    Global,
    Workspace,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum McpTransport {
    #[default]
    Http,
    Stdio,
}

/// `POST /sessions/{id}/mcp` (`AgyMcp.Mutate`). A failure answers `400 {error}`, a success the new
/// [`McpSnapshot`]. Leaving `scope` out is not the same as `global`: the daemon then also looks in the
/// workspace config for a server global does not have, so it is never sent as null.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum McpMutateRequest {
    Add {
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scope: Option<McpScope>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        transport: Option<McpTransport>,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        url: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        command: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        args: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout_seconds: Option<i32>,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        headers: BTreeMap<String, String>,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        env: BTreeMap<String, String>,
    },
    Remove {
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scope: Option<McpScope>,
    },
    Toggle {
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scope: Option<McpScope>,
        #[serde(default)]
        disabled: bool,
    },
    #[serde(alias = "toggletool")]
    ToggleTool {
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scope: Option<McpScope>,
        tool: String,
        #[serde(default)]
        enabled: bool,
    },
    #[serde(alias = "toggleeager")]
    ToggleEager {
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scope: Option<McpScope>,
        tool: String,
        #[serde(default)]
        eager: bool,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::round_trip;
    use serde_json::json;

    #[test]
    fn snapshot_round_trips() {
        let json = r#"{
  "cwd": "C:\\Data\\Repos\\SessionDeck",
  "workspaceRoot": "C:\\Data\\Repos\\SessionDeck",
  "globalConfigPath": "C:\\Users\\Jeremy\\.gemini\\antigravity-cli\\mcp_config.json",
  "hasGlobalConfig": true,
  "workspaceConfigPath": "C:\\Data\\Repos\\SessionDeck\\.agents\\mcp_config.json",
  "hasWorkspaceConfig": false,
  "probed": true,
  "servers": [
    {
      "name": "github", "scope": "global", "plugin": "", "configPath": "C:\\Users\\Jeremy\\.gemini\\antigravity-cli\\mcp_config.json",
      "editable": true, "shadowed": false, "transport": "http", "target": "https://api.githubcopilot.com/mcp/",
      "url": "https://api.githubcopilot.com/mcp/", "command": "", "args": [], "disabled": false, "timeoutSeconds": null,
      "authProviderType": "", "hasHeaders": false, "headerKeys": [], "envKeys": [], "hasManualOAuth": false, "hasOAuthToken": true,
      "needsAuth": false, "status": "authenticated", "statusDetail": "OAuth signed in · 2 cached tools",
      "tools": [
        {"name": "create_issue", "summary": "Create an issue", "description": "Create an issue in a repository.", "disabled": false, "eager": true, "background": ""},
        {"name": "delete_repo", "summary": "Delete a repo", "description": "Delete a repository.", "disabled": true, "eager": false, "background": "always"}
      ],
      "toolsCachedAt": "2026-12-18T08:00:00.0000000Z", "enabledTools": [], "disabledTools": ["delete_repo"]
    },
    {
      "name": "linear", "scope": "plugin", "plugin": "linear-plugin", "configPath": "C:\\x\\plugins\\linear-plugin\\mcp_config.json",
      "editable": false, "shadowed": false, "transport": "http", "target": "https://mcp.linear.app/sse",
      "url": "https://mcp.linear.app/sse", "command": "", "args": [], "disabled": false, "timeoutSeconds": 30,
      "authProviderType": "", "hasHeaders": false, "headerKeys": [], "envKeys": [], "hasManualOAuth": true, "hasOAuthToken": false,
      "needsAuth": true, "status": "needs_auth", "statusDetail": "OAuth sign-in required (HTTP 401)",
      "tools": [], "toolsCachedAt": null, "enabledTools": [], "disabledTools": []
    },
    {
      "name": "local", "scope": "workspace", "plugin": "", "configPath": "C:\\Data\\Repos\\SessionDeck\\.agents\\mcp_config.json",
      "editable": true, "shadowed": true, "transport": "stdio", "target": "node server.js --port 1",
      "url": "", "command": "node", "args": ["server.js", "--port", "1"], "disabled": false, "timeoutSeconds": null,
      "authProviderType": "", "hasHeaders": true, "headerKeys": ["Authorization"], "envKeys": ["API_KEY"], "hasManualOAuth": false, "hasOAuthToken": false,
      "needsAuth": false, "status": "shadowed", "statusDetail": "Overridden by a higher-priority config",
      "tools": [], "toolsCachedAt": null, "enabledTools": ["a"], "disabledTools": []
    }
  ],
  "orphanedCaches": ["old-server"]
}"#;
        let s: McpSnapshot = round_trip(json);
        assert_eq!(s.servers.len(), 3);
        let gh = &s.servers[0];
        assert_eq!(gh.status, McpServerStatus::Authenticated);
        assert!(gh.has_oauth_token && !gh.has_manual_oauth);
        assert!(gh.tools[0].eager);
        assert_eq!(gh.tools[1].background, "always");
        assert_eq!(s.servers[1].status, McpServerStatus::NeedsAuth);
        assert!(s.servers[1].needs_auth && s.servers[1].has_manual_oauth);
        assert_eq!(s.servers[1].timeout_seconds, Some(30));
        assert_eq!(s.servers[2].args, vec!["server.js", "--port", "1"]);
        assert_eq!(s.orphaned_caches, vec!["old-server"]);

        let written = serde_json::to_value(gh).unwrap();
        assert!(written.get("hasOAuthToken").is_some() && written.get("hasManualOAuth").is_some());
        assert!(written.get("hasOauthToken").is_none());
    }

    #[test]
    fn every_status_parses_and_unknown_falls_back() {
        for (text, status) in [
            ("disabled", McpServerStatus::Disabled),
            ("shadowed", McpServerStatus::Shadowed),
            ("error", McpServerStatus::Error),
            ("configured", McpServerStatus::Configured),
            ("authenticated", McpServerStatus::Authenticated),
            ("needs_auth", McpServerStatus::NeedsAuth),
            ("reachable", McpServerStatus::Reachable),
            ("unreachable", McpServerStatus::Unreachable),
        ] {
            assert_eq!(serde_json::from_value::<McpServerStatus>(json!(text)).unwrap(), status);
            assert_eq!(serde_json::to_value(status).unwrap(), json!(text));
        }
        assert_eq!(serde_json::from_value::<McpServerStatus>(json!("rate_limited")).unwrap(), McpServerStatus::Unknown);
    }

    #[test]
    fn mutations_serialize_to_the_shapes_mutate_reads() {
        let add_http = McpMutateRequest::Add {
            name: "github".into(),
            scope: Some(McpScope::Global),
            transport: Some(McpTransport::Http),
            url: "https://api.githubcopilot.com/mcp/".into(),
            command: String::new(),
            args: vec![],
            timeout_seconds: Some(60),
            headers: BTreeMap::from([("Authorization".into(), "Bearer x".into())]),
            env: BTreeMap::new(),
        };
        assert_eq!(
            serde_json::to_value(&add_http).unwrap(),
            json!({"action":"add","name":"github","scope":"global","transport":"http","url":"https://api.githubcopilot.com/mcp/","timeoutSeconds":60,"headers":{"Authorization":"Bearer x"}})
        );

        let add_stdio: McpMutateRequest = round_trip(
            r#"{"action":"add","name":"local","scope":"workspace","transport":"stdio","command":"node","args":["server.js"],"env":{"API_KEY":"k"}}"#,
        );
        assert!(matches!(add_stdio, McpMutateRequest::Add { ref command, .. } if command == "node"));

        let remove = McpMutateRequest::Remove { name: "github".into(), scope: None };
        assert_eq!(serde_json::to_value(&remove).unwrap(), json!({"action":"remove","name":"github"}));

        let _: McpMutateRequest = round_trip(r#"{"action":"toggle","name":"github","disabled":true}"#);
        let tool: McpMutateRequest =
            round_trip(r#"{"action":"toggleTool","name":"github","scope":"global","tool":"delete_repo","enabled":false}"#);
        assert!(matches!(tool, McpMutateRequest::ToggleTool { enabled: false, .. }));
        let eager: McpMutateRequest = round_trip(r#"{"action":"toggleEager","name":"github","tool":"create_issue","eager":true}"#);
        assert!(matches!(eager, McpMutateRequest::ToggleEager { eager: true, scope: None, .. }));

        let lower: McpMutateRequest =
            serde_json::from_str(r#"{"action":"toggletool","name":"g","tool":"t","enabled":true}"#).unwrap();
        assert!(matches!(lower, McpMutateRequest::ToggleTool { enabled: true, .. }));
    }
}
