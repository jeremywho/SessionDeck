//! Antigravity's MCP server configuration, read and edited for the deck (`Host/AgyMcp.cs`).
//!
//! Reads the global `mcp_config.json`, the workspace one (`.agents/`, `.agent/`, `_agents/`,
//! `_agent/` up to the git root), and plugin configs; secrets (header and env values, OAuth tokens)
//! never leave this module, only their keys. HTTP servers are probed with an MCP `initialize` POST.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::OnceLock;
use std::time::Duration;

use chrono::{DateTime, Utc};
use regex::Regex;
use serde_json::{Map, Value, json};

use crate::agy_disk::{cmp_ignore_case, round_trip, text, utf16_len, utf16_prefix};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgyMcpPaths {
    pub global_config: PathBuf,
    pub global_plugins_dir: PathBuf,
    pub app_data_dir: PathBuf,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpProbeResult {
    pub status_code: Option<u16>,
    pub has_www_auth: bool,
    pub error: String,
}

pub type ProbeFuture = Pin<Box<dyn Future<Output = McpProbeResult> + Send>>;
pub type Probe<'a> = &'a (dyn Fn(String) -> ProbeFuture + Send + Sync);
pub type CommandCheck<'a> = &'a (dyn Fn(&str, &str) -> bool + Send + Sync);

const WORKSPACE_AGENT_DIRS: [&str; 4] = [".agents", ".agent", "_agents", "_agent"];
const MAX_TOOL_SCHEMA_BYTES: u64 = 512 * 1024;
const PROBE_PAYLOAD: &str = "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2025-03-26\",\"capabilities\":{},\"clientInfo\":{\"name\":\"session-deck\",\"version\":\"1\"}}}";

fn safe_name() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[A-Za-z0-9._-]{1,64}$").expect("valid regex"))
}

fn home_dir() -> PathBuf {
    std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME")).map(PathBuf::from).unwrap_or_default()
}

pub fn default_paths() -> AgyMcpPaths {
    let gemini = match std::env::var("SD_AGY_GEMINI_DIR") {
        Ok(g) if !g.is_empty() => PathBuf::from(g),
        _ => home_dir().join(".gemini"),
    };
    AgyMcpPaths {
        global_config: gemini.join("config").join("mcp_config.json"),
        global_plugins_dir: gemini.join("config").join("plugins"),
        app_data_dir: gemini.join("antigravity-cli"),
    }
}

fn has_git(dir: &Path) -> bool {
    dir.join(".git").exists()
}

/// `(existing workspace config, where a new one goes, the workspace root)`; empty paths when the
/// session has no folder that can be read.
pub fn find_workspace_config(cwd: &str) -> (Option<PathBuf>, PathBuf, PathBuf) {
    let none = (None, PathBuf::new(), PathBuf::new());
    if cwd.trim().is_empty() {
        return none;
    }
    let Ok(current) = std::path::absolute(cwd.trim()) else {
        return none;
    };
    if !current.is_dir() {
        return none;
    }
    let mut chain = Vec::new();
    let mut root = current.clone();
    let mut dir = Some(current.as_path());
    while let Some(d) = dir {
        chain.push(d.to_path_buf());
        if has_git(d) {
            root = d.to_path_buf();
            break;
        }
        dir = d.parent().filter(|p| !p.as_os_str().is_empty() && *p != d);
    }
    // Only walk up when inside a git repository; otherwise scope to cwd alone.
    if chain.len() > 1 && !has_git(&root) {
        chain = vec![current.clone()];
        root = current;
    }
    let existing = chain.iter().find_map(|candidate| {
        WORKSPACE_AGENT_DIRS.iter().map(|a| candidate.join(a).join("mcp_config.json")).find(|f| f.is_file())
    });
    let target = existing.clone().unwrap_or_else(|| root.join(".agents").join("mcp_config.json"));
    (existing, target, root)
}

struct ConfiguredServer {
    name: String,
    scope: String,
    plugin_name: String,
    config_path: String,
    editable: bool,
    transport: String,
    url: String,
    command: String,
    args: Vec<String>,
    disabled: bool,
    timeout_seconds: Option<i32>,
    auth_provider_type: String,
    header_keys: Vec<String>,
    env_keys: Vec<String>,
    has_manual_oauth: bool,
    enabled_tools: Vec<String>,
    disabled_tools: Vec<String>,
    tool_settings: HashMap<String, (bool, String)>,
    shadowed: bool,
}

pub async fn read_snapshot_async(
    paths: &AgyMcpPaths,
    cwd: &str,
    probe_remote: bool,
    probe: Option<Probe<'_>>,
    command_exists: Option<CommandCheck<'_>>,
) -> String {
    let (ws_existing, ws_target, ws_root) = find_workspace_config(cwd);
    let mut entries = Vec::new();
    if let Some(existing) = &ws_existing {
        entries.extend(read_config_file(existing, "workspace", "", true));
    }
    if paths.global_config.is_file() {
        entries.extend(read_config_file(&paths.global_config, "global", "", true));
    }
    // Plugins: workspace plugins first, then global plugins.
    if !ws_root.as_os_str().is_empty() {
        for agent_dir in WORKSPACE_AGENT_DIRS {
            entries.extend(read_plugin_configs(&ws_root.join(agent_dir).join("plugins")));
        }
    }
    entries.extend(read_plugin_configs(&paths.global_plugins_dir));

    let mut seen = HashSet::new();
    for s in &mut entries {
        if !seen.insert(upper(&s.name)) {
            s.shadowed = true;
        }
    }

    let token_keys = read_oauth_token_keys(&paths.app_data_dir);
    let default_check = |c: &str, w: &str| command_exists_on_path(c, w);
    let check: CommandCheck<'_> = command_exists.unwrap_or(&default_check);

    let mut probes: HashMap<usize, McpProbeResult> = HashMap::new();
    if probe_remote {
        let targets: Vec<(usize, String)> = entries
            .iter()
            .enumerate()
            .filter(|(_, s)| !s.disabled && !s.shadowed && s.transport == "http" && is_http_url(&s.url))
            .map(|(i, s)| (i, s.url.clone()))
            .collect();
        let futures = targets.iter().map(|(_, url)| match probe {
            Some(p) => p(url.clone()),
            None => probe_http(url.clone()),
        });
        let results = futures_util::future::join_all(futures).await;
        for ((i, _), result) in targets.into_iter().zip(results) {
            probes.insert(i, result);
        }
    }

    let mut server_dtos = Vec::with_capacity(entries.len());
    for (i, s) in entries.iter().enumerate() {
        let (tools, cached_at) = read_cached_tools(&paths.app_data_dir, s);
        let has_token = s.transport == "http" && has_matching_token(&token_keys, &s.name, &s.url);
        let (status, detail, needs_auth) = derive_status(s, has_token, tools.len(), probes.get(&i), check, cwd);
        let target = if s.transport == "http" {
            s.url.clone()
        } else if !s.args.is_empty() {
            format!("{} {}", s.command, s.args.join(" "))
        } else {
            s.command.clone()
        };
        server_dtos.push(json!({
            "name": s.name,
            "scope": s.scope,
            "plugin": s.plugin_name,
            "configPath": s.config_path,
            "editable": s.editable,
            "shadowed": s.shadowed,
            "transport": s.transport,
            "target": target,
            "url": s.url,
            "command": s.command,
            "args": s.args,
            "disabled": s.disabled,
            "timeoutSeconds": s.timeout_seconds,
            "authProviderType": s.auth_provider_type,
            "hasHeaders": !s.header_keys.is_empty(),
            "headerKeys": s.header_keys,
            "envKeys": s.env_keys,
            "hasManualOAuth": s.has_manual_oauth,
            "hasOAuthToken": has_token,
            "needsAuth": needs_auth,
            "status": status,
            "statusDetail": detail,
            "tools": tools,
            "toolsCachedAt": cached_at.map(round_trip),
            "enabledTools": s.enabled_tools,
            "disabledTools": s.disabled_tools,
        }));
    }

    let configured: HashSet<String> = entries.iter().map(|e| upper(&e.name)).collect();
    let orphaned = read_orphaned_caches(&paths.app_data_dir, &configured);

    json!({
        "cwd": cwd,
        "workspaceRoot": path_text(&ws_root),
        "globalConfigPath": path_text(&paths.global_config),
        "hasGlobalConfig": paths.global_config.is_file(),
        "workspaceConfigPath": path_text(&ws_target),
        "hasWorkspaceConfig": ws_existing.is_some(),
        "probed": probe_remote,
        "servers": server_dtos,
        "orphanedCaches": orphaned,
    })
    .to_string()
}

/// Applies one change a viewer asked for to the global or workspace config: `(ok, error, the file changed)`.
pub fn mutate(paths: &AgyMcpPaths, cwd: &str, body: &str) -> (bool, String, String) {
    let fail = |e: String| (false, e, String::new());
    let Ok(root) = serde_json::from_str::<Value>(body) else {
        return fail("Invalid JSON request body.".into());
    };
    if !root.is_object() {
        return fail("Request body must be a JSON object.".into());
    }
    let action = text(&root, "action").to_lowercase();
    let name = text(&root, "name").trim().to_string();
    let mut scope = text(&root, "scope").to_lowercase();
    if scope.is_empty() {
        scope = "global".into();
    }
    if !safe_name().is_match(&name) {
        return fail("Server name must be 1–64 characters using letters, digits, '.', '_' or '-'.".into());
    }
    if scope == "plugin" {
        return fail("Plugin MCP servers are read-only here; manage the plugin directly.".into());
    }
    let mut target = match scope.as_str() {
        "workspace" => {
            let (_, ws_target, _) = find_workspace_config(cwd);
            if ws_target.as_os_str().is_empty() {
                return fail("This session has no accessible workspace folder.".into());
            }
            ws_target
        }
        "global" => paths.global_config.clone(),
        _ => return fail(format!("Unknown scope '{scope}'. Use 'global' or 'workspace'.")),
    };

    // When a bare slash command didn't specify scope, check workspace if missing from global.
    let edits = matches!(action.as_str(), "toggle" | "remove" | "toggletool" | "toggleeager");
    let scope_given = root.get("scope").is_some();
    if edits && !scope_given && scope == "global" && (!target.is_file() || !has_server_in_file(&target, &name)) {
        let (ws_existing, _, _) = find_workspace_config(cwd);
        if let Some(ws) = ws_existing
            && has_server_in_file(&ws, &name)
        {
            target = ws;
        }
    }

    let mut config = match load_mutable_config(&target) {
        Ok(c) => c,
        Err(e) => return fail(e),
    };
    let servers = config.get_mut("mcpServers").and_then(Value::as_object_mut).expect("mcpServers is an object");
    let not_found = || format!("MCP server '{name}' was not found.");

    match action.as_str() {
        "toggle" => {
            let Some(Value::Object(entry)) = servers.get_mut(&name) else {
                return fail(not_found());
            };
            if root.get("disabled") == Some(&Value::Bool(true)) {
                entry.insert("disabled".into(), Value::Bool(true));
            } else {
                entry.shift_remove("disabled");
            }
        }
        "remove" => {
            if servers.shift_remove(&name).is_none() {
                return fail(not_found());
            }
        }
        "add" => {
            let mut transport = text(&root, "transport").to_lowercase();
            let url = text(&root, "url").trim().to_string();
            let command = text(&root, "command").trim().to_string();
            if transport.is_empty() {
                transport = if url.is_empty() { "stdio" } else { "http" }.into();
            }
            let mut entry = Map::new();
            match transport.as_str() {
                "http" => {
                    if !is_http_url(&url) {
                        return fail("HTTP MCP servers require a valid http:// or https:// URL.".into());
                    }
                    entry.insert("serverUrl".into(), Value::String(url));
                }
                "stdio" => {
                    if command.is_empty() {
                        return fail("Stdio MCP servers require a command.".into());
                    }
                    entry.insert("command".into(), Value::String(command));
                    let args: Vec<Value> = match root.get("args") {
                        Some(Value::Array(a)) => a.iter().filter(|v| v.is_string()).cloned().collect(),
                        _ => Vec::new(),
                    };
                    if !args.is_empty() {
                        entry.insert("args".into(), Value::Array(args));
                    }
                }
                _ => return fail("Transport must be 'http' or 'stdio'.".into()),
            }
            if let Some(secs) = root.get("timeoutSeconds").and_then(Value::as_i64).and_then(|n| i32::try_from(n).ok())
                && secs != 0
            {
                entry.insert("timeoutSeconds".into(), json!(secs));
            }
            for key in ["headers", "env"] {
                if let Some(Value::Object(given)) = root.get(key) {
                    let mut kept = Map::new();
                    for (k, v) in given {
                        if let Some(s) = v.as_str()
                            && !k.trim().is_empty()
                        {
                            kept.insert(k.trim().to_string(), Value::String(s.to_string()));
                        }
                    }
                    if !kept.is_empty() {
                        entry.insert(key.into(), Value::Object(kept));
                    }
                }
            }
            servers.insert(name.clone(), Value::Object(entry));
        }
        "toggletool" => {
            let Some(Value::Object(entry)) = servers.get_mut(&name) else {
                return fail(not_found());
            };
            let tool = text(&root, "tool").trim().to_string();
            if tool.is_empty() {
                return fail("Tool name is required.".into());
            }
            let enabled = root.get("enabled") == Some(&Value::Bool(true));
            let mut disabled_list = read_string_array(entry.get("disabledTools"));
            let mut enabled_list = read_string_array(entry.get("enabledTools"));
            if enabled {
                disabled_list.retain(|x| *x != tool);
                if !enabled_list.is_empty() && !enabled_list.contains(&tool) {
                    enabled_list.push(tool);
                }
            } else if !disabled_list.contains(&tool) {
                disabled_list.push(tool);
            }
            if !disabled_list.is_empty() {
                entry.insert("disabledTools".into(), json!(disabled_list));
            } else {
                entry.shift_remove("disabledTools");
            }
            if !enabled_list.is_empty() {
                entry.insert("enabledTools".into(), json!(enabled_list));
            }
        }
        "toggleeager" => {
            let Some(Value::Object(entry)) = servers.get_mut(&name) else {
                return fail(not_found());
            };
            let tool = text(&root, "tool").trim().to_string();
            if tool.is_empty() {
                return fail("Tool name is required.".into());
            }
            let eager = root.get("eager") == Some(&Value::Bool(true));
            let mut tools = match entry.get("tools") {
                Some(Value::Object(t)) => t.clone(),
                _ => Map::new(),
            };
            let mut tool_obj = match tools.get(&tool) {
                Some(Value::Object(t)) => t.clone(),
                _ => Map::new(),
            };
            if eager {
                tool_obj.insert("eager".into(), Value::Bool(true));
            } else {
                tool_obj.shift_remove("eager");
            }
            if !tool_obj.is_empty() {
                tools.insert(tool, Value::Object(tool_obj));
            } else {
                tools.shift_remove(&tool);
            }
            if !tools.is_empty() {
                entry.insert("tools".into(), Value::Object(tools));
            } else {
                entry.shift_remove("tools");
            }
        }
        _ => return fail(format!("Unknown MCP action '{action}'.")),
    }

    let pretty = serde_json::to_string_pretty(&config).unwrap_or_default().replace('\n', "\r\n") + "\r\n";
    match write_config_atomic(&target, &pretty) {
        Ok(()) => (true, String::new(), path_text(&target)),
        Err(e) => fail(format!("Could not save {}: {e}", file_label(&target))),
    }
}

fn has_server_in_file(path: &Path, name: &str) -> bool {
    path.is_file() && read_config_file(path, "global", "", true).iter().any(|s| s.name == name)
}

fn file_label(path: &Path) -> String {
    path.file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default()
}

fn path_text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn fresh_config() -> Value {
    json!({ "mcpServers": {} })
}

fn load_mutable_config(path: &Path) -> Result<Value, String> {
    if !path.is_file() {
        return Ok(fresh_config());
    }
    let raw = std::fs::read(path).map_err(|e| format!("Could not read {}: {e}", file_label(path)))?;
    let raw = String::from_utf8_lossy(raw.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(&raw)).into_owned();
    if raw.trim().is_empty() {
        return Ok(fresh_config());
    }
    let mut node: Value = serde_json::from_str(&raw).map_err(|e| format!("Could not read {}: {e}", file_label(path)))?;
    let Some(obj) = node.as_object_mut() else {
        return Err(format!("{} does not contain a JSON object.", file_label(path)));
    };
    if !matches!(obj.get("mcpServers"), Some(Value::Object(_))) {
        obj.insert("mcpServers".into(), Value::Object(Map::new()));
    }
    Ok(node)
}

/// Written without a `.bak` sidecar so workspace `.agents/mcp_config.json` edits don't dirty git status.
fn write_config_atomic(path: &Path, content: &str) -> std::io::Result<()> {
    use std::io::Write;
    let full = std::path::absolute(path)?;
    if let Some(parent) = full.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = PathBuf::from(format!("{}.tmp.{}", full.display(), uuid::Uuid::new_v4().simple()));
    let written = (|| {
        let mut file = std::fs::OpenOptions::new().write(true).create_new(true).open(&tmp)?;
        file.write_all(content.as_bytes())?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp, &full)
    })();
    if written.is_err() && tmp.exists() {
        let _ = std::fs::remove_file(&tmp);
    }
    written
}

fn read_plugin_configs(plugins_dir: &Path) -> Vec<ConfiguredServer> {
    let mut list = Vec::new();
    let Ok(entries) = std::fs::read_dir(plugins_dir) else {
        return list;
    };
    let mut dirs: Vec<PathBuf> = entries.flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect();
    dirs.sort();
    for dir in dirs {
        let file = dir.join("mcp_config.json");
        if file.is_file() {
            let plugin = file_label(&dir);
            list.extend(read_config_file(&file, "plugin", &plugin, false));
        }
    }
    list
}

fn read_config_file(path: &Path, scope: &str, plugin_name: &str, editable: bool) -> Vec<ConfiguredServer> {
    let mut list = Vec::new();
    let Ok(bytes) = std::fs::read(path) else {
        return list;
    };
    let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(&bytes);
    let Ok(root) = serde_json::from_slice::<Value>(bytes) else {
        return list;
    };
    let Some(Value::Object(servers)) = root.get("mcpServers") else {
        return list;
    };
    for (name, val) in servers {
        if !val.is_object() {
            continue;
        }
        let mut url = text(val, "serverUrl");
        if url.is_empty() {
            url = text(val, "url");
        }
        let command = text(val, "command");
        let transport = if !url.is_empty() {
            "http"
        } else if !command.is_empty() {
            "stdio"
        } else {
            "unknown"
        };
        let args = match val.get("args") {
            Some(Value::Array(a)) => a.iter().filter_map(Value::as_str).map(str::to_string).collect(),
            _ => Vec::new(),
        };
        let has_manual_oauth = val.get("oauth").is_some_and(|o| o.is_object() && !text(o, "clientId").is_empty());
        let timeout_seconds = val.get("timeoutSeconds").and_then(Value::as_i64).and_then(|n| i32::try_from(n).ok());
        let mut tool_settings = HashMap::new();
        if let Some(Value::Object(tools)) = val.get("tools") {
            for (tool, setting) in tools {
                if !setting.is_object() {
                    continue;
                }
                tool_settings.insert(tool.clone(), (setting.get("eager") == Some(&Value::Bool(true)), text(setting, "background").to_string()));
            }
        }
        list.push(ConfiguredServer {
            name: name.clone(),
            scope: scope.to_string(),
            plugin_name: plugin_name.to_string(),
            config_path: path_text(path),
            editable,
            transport: transport.to_string(),
            url: url.to_string(),
            command: command.to_string(),
            args,
            disabled: val.get("disabled") == Some(&Value::Bool(true)),
            timeout_seconds,
            auth_provider_type: text(val, "authProviderType").to_string(),
            header_keys: object_keys(val, "headers"),
            env_keys: object_keys(val, "env"),
            has_manual_oauth,
            enabled_tools: string_list(val, "enabledTools"),
            disabled_tools: string_list(val, "disabledTools"),
            tool_settings,
            shadowed: false,
        });
    }
    list
}

fn read_cached_tools(app_data_dir: &Path, server: &ConfiguredServer) -> (Vec<Value>, Option<DateTime<Utc>>) {
    let mut list = Vec::new();
    if !safe_name().is_match(&server.name) {
        return (list, None);
    }
    let dir = app_data_dir.join("mcp").join(&server.name);
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return (list, None);
    };
    let mut files: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_file() && p.extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("json")))
        .collect();
    files.sort_by(|a, b| cmp_ignore_case(&path_text(a), &path_text(b)));
    let enabled: HashSet<&str> = server.enabled_tools.iter().map(String::as_str).collect();
    let disabled: HashSet<&str> = server.disabled_tools.iter().map(String::as_str).collect();
    let mut newest: Option<DateTime<Utc>> = None;
    for file in files {
        let Ok(meta) = std::fs::metadata(&file) else {
            continue;
        };
        if meta.len() > MAX_TOOL_SCHEMA_BYTES {
            continue;
        }
        if let Ok(modified) = meta.modified() {
            let mtime: DateTime<Utc> = modified.into();
            if newest.is_none_or(|n| mtime > n) {
                newest = Some(mtime);
            }
        }
        let Ok(bytes) = std::fs::read(&file) else {
            continue;
        };
        let Ok(root) = serde_json::from_slice::<Value>(bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(&bytes)) else {
            continue;
        };
        if !root.is_object() {
            continue;
        }
        let mut tool_name = text(&root, "name").to_string();
        if tool_name.is_empty() {
            tool_name = file.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
        }
        let mut desc = text(&root, "description").trim().to_string();
        let summary = first_line(&desc, 160);
        if utf16_len(&desc) > 500 {
            desc = format!("{}…", utf16_prefix(&desc, 500));
        }
        let tool_disabled = disabled.contains(tool_name.as_str()) || (!enabled.is_empty() && !enabled.contains(tool_name.as_str()));
        let (eager, background) = server.tool_settings.get(&tool_name).cloned().unwrap_or((false, String::new()));
        list.push(json!({
            "name": tool_name,
            "summary": summary,
            "description": desc,
            "disabled": tool_disabled,
            "eager": eager,
            "background": background,
        }));
    }
    (list, newest)
}

fn read_orphaned_caches(app_data_dir: &Path, configured: &HashSet<String>) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(app_data_dir.join("mcp")) else {
        return Vec::new();
    };
    let mut result: Vec<String> = entries
        .flatten()
        .filter(|e| e.path().is_dir())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|name| !configured.contains(&upper(name)))
        .collect();
    result.sort_by(|a, b| cmp_ignore_case(a, b));
    result
}

fn read_oauth_token_keys(app_data_dir: &Path) -> HashSet<String> {
    let mut keys = HashSet::new();
    let Ok(bytes) = std::fs::read(app_data_dir.join("mcp_oauth_tokens.json")) else {
        return keys;
    };
    let Ok(Value::Object(root)) = serde_json::from_slice::<Value>(bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(&bytes)) else {
        return keys;
    };
    for (name, value) in &root {
        match value {
            Value::Null => continue,
            Value::Object(o) if o.is_empty() => continue,
            _ => {}
        }
        add_normalized_key(&mut keys, name);
        if value.is_object() {
            for field in ["serverUrl", "url", "serverName", "resource", "name"] {
                let v = text(value, field);
                if !v.is_empty() {
                    add_normalized_key(&mut keys, v);
                }
            }
        }
    }
    keys
}

fn add_normalized_key(keys: &mut HashSet<String>, value: &str) {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return;
    }
    keys.insert(upper(trimmed));
    keys.insert(upper(trimmed.trim_end_matches('/')));
}

fn has_matching_token(token_keys: &HashSet<String>, name: &str, url: &str) -> bool {
    if token_keys.is_empty() {
        return false;
    }
    token_keys.contains(&upper(name)) || (!url.is_empty() && (token_keys.contains(&upper(url)) || token_keys.contains(&upper(url.trim_end_matches('/')))))
}

fn probe_client() -> Option<&'static reqwest::Client> {
    static CLIENT: OnceLock<Option<reqwest::Client>> = OnceLock::new();
    CLIENT
        .get_or_init(|| reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).timeout(Duration::from_secs(4)).build().ok())
        .as_ref()
}

fn probe_http(url: String) -> ProbeFuture {
    Box::pin(async move {
        let Some(client) = probe_client() else {
            return McpProbeResult { status_code: None, has_www_auth: false, error: "No HTTP client".into() };
        };
        let sent = client
            .post(&url)
            .header("Content-Type", "application/json; charset=utf-8")
            .header("Accept", "application/json, text/event-stream")
            .body(PROBE_PAYLOAD)
            .send()
            .await;
        match sent {
            Ok(resp) => McpProbeResult {
                status_code: Some(resp.status().as_u16()),
                has_www_auth: resp.headers().contains_key("www-authenticate"),
                error: String::new(),
            },
            Err(e) if e.is_timeout() => McpProbeResult { status_code: None, has_www_auth: false, error: "Timed out".into() },
            Err(e) => McpProbeResult { status_code: None, has_www_auth: false, error: e.to_string() },
        }
    })
}

fn derive_status(
    s: &ConfiguredServer,
    has_token: bool,
    cached: usize,
    probe: Option<&McpProbeResult>,
    command_exists: CommandCheck<'_>,
    cwd: &str,
) -> (String, String, bool) {
    let out = |status: &str, detail: String, needs: bool| (status.to_string(), detail, needs);
    if s.disabled {
        return out("disabled", "Disabled in mcp_config.json".into(), false);
    }
    if s.shadowed {
        return out("shadowed", "Overridden by a higher-priority config".into(), false);
    }
    if s.transport == "stdio" {
        if !command_exists(&s.command, cwd) {
            return out("error", format!("Command not found on PATH: {}", s.command), false);
        }
        return out("configured", if cached > 0 { format!("{cached} cached tools") } else { "Configured (connects on next turn)".into() }, false);
    }
    if s.transport != "http" {
        return out("error", "Missing serverUrl or command".into(), false);
    }
    if !is_http_url(&s.url) {
        return out("error", "Invalid HTTP URL".into(), false);
    }
    let with_headers = || out("configured", if cached > 0 { format!("Custom headers · {cached} cached tools") } else { "Configured with custom headers".into() }, false);
    let signed_in = || out("authenticated", if cached > 0 { format!("OAuth signed in · {cached} cached tools") } else { "OAuth token stored".into() }, false);
    if let Some(p) = probe {
        let code = p.status_code;
        if code == Some(401) || (code == Some(403) && p.has_www_auth) {
            if !s.header_keys.is_empty() {
                return with_headers();
            }
            if s.auth_provider_type.eq_ignore_ascii_case("google_credentials") {
                return out("configured", "Uses Google ADC credentials".into(), false);
            }
            if has_token {
                return signed_in();
            }
            return out("needs_auth", format!("OAuth sign-in required (HTTP {})", code.unwrap_or_default()), true);
        }
        if let Some(c) = code {
            if (200..300).contains(&c) {
                return out("reachable", if cached > 0 { format!("Reachable · {cached} cached tools") } else { "Endpoint reachable".into() }, false);
            }
            if matches!(c, 400 | 405 | 406 | 415) {
                return out("reachable", if cached > 0 { format!("Online · {cached} cached tools") } else { format!("Endpoint online (HTTP {c})") }, false);
            }
            if c >= 500 {
                return out("unreachable", format!("Server error (HTTP {c})"), false);
            }
        }
        if !p.error.is_empty() {
            return out("unreachable", p.error.clone(), false);
        }
    }
    if has_token {
        return signed_in();
    }
    if !s.header_keys.is_empty() {
        return with_headers();
    }
    out("configured", if cached > 0 { format!("{cached} cached tools") } else { "Configured".into() }, false)
}

/// Whether a command can be found: a path is looked for as given (against `cwd` when relative),
/// a bare name on `PATH` with each `PATHEXT`. Only files are looked at; nothing is run.
pub fn command_exists_on_path(command: &str, cwd: &str) -> bool {
    let cmd = command.trim().trim_matches('"');
    if cmd.is_empty() {
        return false;
    }
    let rooted = Path::new(cmd).is_absolute() || cmd.as_bytes().get(1) == Some(&b':') || cmd.starts_with('\\') || cmd.starts_with('/');
    if rooted || cmd.contains('\\') || cmd.contains('/') {
        let full = if rooted || cwd.trim().is_empty() { PathBuf::from(cmd) } else { Path::new(cwd).join(cmd) };
        return full.is_file();
    }
    let pathext = std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".into());
    let exts: Vec<&str> = pathext.split(';').map(str::trim).filter(|e| !e.is_empty()).collect();
    let has_ext = Path::new(cmd).extension().is_some_and(|e| !e.is_empty());
    let path_env = std::env::var("PATH").unwrap_or_default();
    for dir in path_env.split(';').map(str::trim).filter(|d| !d.is_empty()) {
        let clean = dir.trim_matches('"');
        if clean.is_empty() {
            continue;
        }
        let base = Path::new(clean);
        if base.join(cmd).is_file() {
            return true;
        }
        if !has_ext && exts.iter().any(|ext| base.join(format!("{cmd}{ext}")).is_file()) {
            return true;
        }
    }
    false
}

fn is_http_url(url: &str) -> bool {
    url::Url::parse(url).is_ok_and(|u| matches!(u.scheme(), "http" | "https") && u.has_host())
}

fn upper(s: &str) -> String {
    s.chars().flat_map(char::to_uppercase).collect()
}

fn object_keys(e: &Value, name: &str) -> Vec<String> {
    let mut keys: Vec<String> = match e.get(name) {
        Some(Value::Object(o)) => o.keys().cloned().collect(),
        _ => Vec::new(),
    };
    keys.sort_by(|a, b| cmp_ignore_case(a, b));
    keys
}

fn string_list(e: &Value, name: &str) -> Vec<String> {
    match e.get(name) {
        Some(Value::Array(a)) => a.iter().filter_map(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string).collect(),
        _ => Vec::new(),
    }
}

fn read_string_array(node: Option<&Value>) -> Vec<String> {
    match node {
        Some(Value::Array(a)) => a.iter().filter_map(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string).collect(),
        _ => Vec::new(),
    }
}

fn first_line(text: &str, max: usize) -> String {
    if text.is_empty() {
        return String::new();
    }
    let line = match text.find(['\r', '\n']) {
        Some(nl) => text[..nl].trim(),
        None => text,
    };
    if utf16_len(line) > max { format!("{}…", utf16_prefix(line, max)) } else { line.to_string() }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture {
        dir: tempfile::TempDir,
        paths: AgyMcpPaths,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let gemini = dir.path().join("gemini");
            let paths = AgyMcpPaths {
                global_config: gemini.join("config").join("mcp_config.json"),
                global_plugins_dir: gemini.join("config").join("plugins"),
                app_data_dir: gemini.join("antigravity-cli"),
            };
            Self { dir, paths }
        }

        fn path(&self, parts: &[&str]) -> PathBuf {
            let mut p = self.dir.path().to_path_buf();
            for part in parts {
                p = p.join(part);
            }
            p
        }
    }

    fn write(path: &Path, content: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    fn parse(s: &str) -> Value {
        serde_json::from_str(s).unwrap()
    }

    fn strings(v: &Value) -> Vec<String> {
        v.as_array().unwrap().iter().map(|x| x.as_str().unwrap().to_string()).collect()
    }

    fn mutate_ok(f: &Fixture, repo: &Path, body: Value) -> bool {
        let (ok, error, _) = mutate(&f.paths, &repo.to_string_lossy(), &body.to_string());
        assert!(ok || !error.is_empty());
        ok
    }

    #[tokio::test]
    async fn reads_global_workspace_and_plugin_servers_with_secret_redaction_and_cached_tools() {
        let f = Fixture::new();
        let repo = f.path(&["repo"]);
        let sub = repo.join("src").join("app");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(&sub).unwrap();

        write(
            &f.paths.global_config,
            &json!({ "mcpServers": {
                "suno": { "serverUrl": "https://api.suno.com/mcp", "timeoutSeconds": 300 },
                "shared": { "serverUrl": "https://global.example.com/mcp", "headers": { "Authorization": "Bearer TOP_SECRET_TOKEN" } },
                "localfs": { "command": "npx", "args": ["-y", "@mcp/fs"], "env": { "API_KEY": "SUPER_SECRET_ENV" } },
            } })
            .to_string(),
        );
        write(&repo.join(".agents").join("mcp_config.json"), &json!({ "mcpServers": { "shared": { "serverUrl": "https://workspace.example.com/mcp" } } }).to_string());
        write(
            &f.paths.global_plugins_dir.join("demo-plugin").join("mcp_config.json"),
            &json!({ "mcpServers": { "plugsrv": { "command": "plugbin", "disabled": true } } }).to_string(),
        );
        write(
            &f.paths.app_data_dir.join("mcp").join("suno").join("audio-create.json"),
            &json!({ "name": "audio-create", "description": "Create audio\n\nLonger detail." }).to_string(),
        );
        write(&f.paths.app_data_dir.join("mcp").join("orphan_srv").join("foo.json"), &json!({ "name": "foo", "description": "Old cached tool" }).to_string());

        let probe = |url: String| -> ProbeFuture {
            Box::pin(async move {
                let code = match url.as_str() {
                    "https://api.suno.com/mcp" => 401,
                    "https://workspace.example.com/mcp" => 200,
                    _ => 500,
                };
                McpProbeResult { status_code: Some(code), has_www_auth: code == 401, error: String::new() }
            })
        };
        let exists = |cmd: &str, _: &str| cmd == "npx";
        let json = read_snapshot_async(&f.paths, &sub.to_string_lossy(), true, Some(&probe), Some(&exists)).await;

        assert!(!json.contains("TOP_SECRET_TOKEN"));
        assert!(!json.contains("SUPER_SECRET_ENV"));
        let root = parse(&json);
        assert_eq!(root["workspaceConfigPath"], json!(repo.join(".agents").join("mcp_config.json").to_string_lossy()));
        assert_eq!(root["hasWorkspaceConfig"], json!(true));

        let servers = root["servers"].as_array().unwrap();
        assert_eq!(servers.len(), 5);
        let find = |name: &str, scope: &str| servers.iter().find(|s| s["name"] == json!(name) && (scope.is_empty() || s["scope"] == json!(scope))).unwrap();

        let ws_shared = find("shared", "workspace");
        assert_eq!(ws_shared["shadowed"], json!(false));
        assert_eq!(ws_shared["status"], json!("reachable"));

        let global_shared = find("shared", "global");
        assert_eq!(global_shared["shadowed"], json!(true));
        assert_eq!(global_shared["status"], json!("shadowed"));
        assert_eq!(strings(&global_shared["headerKeys"]), vec!["Authorization"]);

        let suno = find("suno", "");
        assert_eq!(suno["status"], json!("needs_auth"));
        assert_eq!(suno["needsAuth"], json!(true));
        assert_eq!(suno["tools"][0]["name"], json!("audio-create"));
        assert_eq!(suno["tools"][0]["summary"], json!("Create audio"));

        let localfs = find("localfs", "");
        assert_eq!(localfs["status"], json!("configured"));
        assert_eq!(strings(&localfs["envKeys"]), vec!["API_KEY"]);

        let plug = find("plugsrv", "");
        assert_eq!(plug["scope"], json!("plugin"));
        assert_eq!(plug["plugin"], json!("demo-plugin"));
        assert_eq!(plug["editable"], json!(false));
        assert_eq!(plug["status"], json!("disabled"));

        assert_eq!(strings(&root["orphanedCaches"]), vec!["orphan_srv"]);
    }

    #[tokio::test]
    async fn oauth_token_presence_turns_401_probe_into_authenticated() {
        let f = Fixture::new();
        write(&f.paths.global_config, &json!({ "mcpServers": { "suno": { "serverUrl": "https://api.suno.com/mcp" } } }).to_string());
        write(&f.paths.app_data_dir.join("mcp_oauth_tokens.json"), &json!({ "https://api.suno.com/mcp/": { "accessToken": "DO_NOT_LEAK_OAUTH" } }).to_string());
        let probe = |_: String| -> ProbeFuture { Box::pin(async { McpProbeResult { status_code: Some(401), has_www_auth: true, error: String::new() } }) };
        let json = read_snapshot_async(&f.paths, "", true, Some(&probe), None).await;
        assert!(!json.contains("DO_NOT_LEAK_OAUTH"));
        let suno = &parse(&json)["servers"][0];
        assert_eq!(suno["hasOAuthToken"], json!(true));
        assert_eq!(suno["needsAuth"], json!(false));
        assert_eq!(suno["status"], json!("authenticated"));
    }

    #[tokio::test]
    async fn mutations_preserve_unrelated_fields_toggle_tools_and_leave_no_bak_in_workspace() {
        let f = Fixture::new();
        let repo = f.path(&["ws"]);
        std::fs::create_dir_all(repo.join(".git")).unwrap();

        assert!(mutate_ok(&f, &repo, json!({ "action": "add", "name": "suno", "scope": "global", "transport": "http", "url": "https://api.suno.com/mcp", "timeoutSeconds": 300 })));

        write(
            &f.paths.global_config,
            &json!({ "mcpServers": { "suno": { "serverUrl": "https://api.suno.com/mcp", "timeoutSeconds": 300, "headers": { "X_Custom": "keep-me" } } } }).to_string(),
        );

        assert!(mutate_ok(&f, &repo, json!({ "action": "toggle", "name": "suno", "disabled": true })));
        let after_disable = std::fs::read_to_string(&f.paths.global_config).unwrap();
        assert!(after_disable.contains("keep-me"));
        assert!(after_disable.contains("\"disabled\": true"));
        assert!(after_disable.ends_with("}\r\n"));

        assert!(mutate_ok(&f, &repo, json!({ "action": "toggle", "name": "suno", "disabled": false })));
        assert!(!std::fs::read_to_string(&f.paths.global_config).unwrap().contains("\"disabled\""));

        write(&f.paths.app_data_dir.join("mcp").join("suno").join("song.json"), &json!({ "name": "song", "description": "Make a song" }).to_string());
        assert!(mutate_ok(&f, &repo, json!({ "action": "toggleEager", "name": "suno", "tool": "song", "eager": true })));
        assert!(mutate_ok(&f, &repo, json!({ "action": "toggleTool", "name": "suno", "tool": "song", "enabled": false })));

        let snap = read_snapshot_async(&f.paths, &repo.to_string_lossy(), false, None, None).await;
        let tool = &parse(&snap)["servers"][0]["tools"][0];
        assert_eq!(tool["eager"], json!(true));
        assert_eq!(tool["disabled"], json!(true));

        assert!(mutate_ok(&f, &repo, json!({ "action": "add", "name": "local", "scope": "workspace", "transport": "stdio", "command": "node", "args": ["server.js"] })));
        assert!(mutate_ok(&f, &repo, json!({ "action": "toggle", "name": "local", "scope": "workspace", "disabled": true })));
        let baks = std::fs::read_dir(repo.join(".agents")).unwrap().flatten().filter(|e| e.path().extension().is_some_and(|x| x == "bak")).count();
        assert_eq!(baks, 0);

        assert!(!mutate_ok(&f, &repo, json!({ "action": "remove", "name": "suno", "scope": "plugin" })));
        assert!(mutate_ok(&f, &repo, json!({ "action": "remove", "name": "suno", "scope": "global" })));
        assert!(!mutate_ok(&f, &repo, json!({ "action": "remove", "name": "suno", "scope": "global" })));
    }

    #[test]
    fn a_change_keeps_the_order_of_what_it_did_not_touch() {
        let f = Fixture::new();
        write(&f.paths.global_config, "{\"mcpServers\":{\"a\":{\"command\":\"x\"},\"b\":{\"command\":\"y\"},\"c\":{\"command\":\"z\"}}}");
        let (ok, _, _) = mutate(&f.paths, "", &json!({ "action": "remove", "name": "a" }).to_string());
        assert!(ok);
        let after = parse(&std::fs::read_to_string(&f.paths.global_config).unwrap());
        assert_eq!(after["mcpServers"].as_object().unwrap().keys().cloned().collect::<Vec<_>>(), vec!["b", "c"]);
    }

    #[test]
    fn a_bad_request_is_refused_with_a_reason() {
        let f = Fixture::new();
        assert_eq!(mutate(&f.paths, "", "nope").1, "Invalid JSON request body.");
        assert_eq!(mutate(&f.paths, "", "[1]").1, "Request body must be a JSON object.");
        assert!(mutate(&f.paths, "", "{\"action\":\"add\",\"name\":\"bad name!\"}").1.starts_with("Server name must be"));
        assert_eq!(mutate(&f.paths, "", "{\"action\":\"add\",\"name\":\"x\",\"scope\":\"moon\"}").1, "Unknown scope 'moon'. Use 'global' or 'workspace'.");
        assert_eq!(mutate(&f.paths, "", "{\"action\":\"add\",\"name\":\"x\",\"transport\":\"ws\"}").1, "Transport must be 'http' or 'stdio'.");
        assert_eq!(mutate(&f.paths, "", "{\"action\":\"add\",\"name\":\"x\",\"url\":\"ftp://x\"}").1, "HTTP MCP servers require a valid http:// or https:// URL.");
        assert_eq!(mutate(&f.paths, "", "{\"action\":\"add\",\"name\":\"x\",\"transport\":\"http\",\"url\":\"ftp://x\"}").1, "HTTP MCP servers require a valid http:// or https:// URL.");
        assert_eq!(mutate(&f.paths, "", "{\"action\":\"fly\",\"name\":\"x\"}").1, "Unknown MCP action 'fly'.");
        assert_eq!(mutate(&f.paths, "", "{\"action\":\"add\",\"name\":\"x\",\"scope\":\"workspace\",\"command\":\"node\"}").1, "This session has no accessible workspace folder.");
    }
}
