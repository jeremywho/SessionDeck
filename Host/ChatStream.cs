using System.Buffers;
using System.IO;
using System.Text;
using System.Text.Json;

namespace SessionDeck.Host;

/// <summary>
/// A chat host runs <c>claude -p</c> on stream-json pipes: no terminal, one JSON object per line
/// each way. This reads the outbound lines for what the host record needs (status, the live
/// conversation, the model, the name the CLI gives the session) and decides which lines a viewer
/// attaching later must still get.
/// </summary>
internal sealed class ChatStream
{
    public const string Kind = "chat";

    /// <summary>
    /// What a chat host can do, written to its record and told to its viewers. A host below this is
    /// one an update left behind: it still works, and it restarts when idle to catch up.
    /// 3: earlier conversation paged from the transcript, settings carried through a restart, and
    /// scrollback kept free of what no viewer reads. Before 3 the record carries no revision.
    /// 4: lists the conversations in its folder and moves to the one picked (<see cref="ChatSessions"/>).
    /// 5: names the session when a viewer asks (<c>rename</c>), without a turn.
    /// 6: runs the CLI once. From the build that brought Codex chats, a Claude chat host also started a second
    /// copy of it in a console nobody saw; a host from before this is restarted when idle to be rid of it.
    /// 7: a viewer that attaches is given what is being said right now, and a turn that ends with something
    /// half said keeps it (<see cref="ChatLive"/>): every viewer shows the same whenever it attached. A host
    /// from before this can show a viewer that was watching more than one that was not; the pane says so.
    /// 8: PDF document attachments (<c>type: "document"</c>): stripped from scrollback like images, and saved
    /// to host disk for agents without native PDF blocks (ACP / Codex).
    /// 9: Codex goal tracker (<c>thread/goal/*</c>): goal row above the composer with Resume, Pause, and Clear.
    /// 10: Antigravity mid-turn steering (<c>session/prompt</c> sent immediately while a turn is running).
    /// 11: Full CLI parity wave — live step checklists, AGY native PDF/audio &amp; run_workflow tracking, Codex live
    /// tool output/diff/usage/rate-limits/plan-mode/Guardian/skills/review/compact/queue, Claude &amp; Codex live /mcp
    /// + elicitations + skill reload, turn fork/rewind, Claude background task controls &amp; /cd, and ephemeral /btw.
    /// </summary>
    public const int Revision = 11;

    /// <summary>Flags every chat launch carries; the session flags and the hook settings follow them.</summary>
    public const string ProtocolFlags = "-p --input-format stream-json --output-format stream-json --verbose --include-partial-messages --replay-user-messages --permission-prompt-tool stdio";

    /// <summary>The host's own requests to the CLI carry these ids, so their answers are told from a viewer's.</summary>
    public const string InitializeId = "sd-initialize";
    public const string SettingsId = "sd-settings";

    /// <summary>A viewer changing the model, the effort or the permission mode names its request with this prefix; the host then asks what is in force.</summary>
    public const string SetPrefix = "sd-set-";

    /// <summary>The host's requests to name the session carry this prefix: each is answered to the viewer that asked.</summary>
    public const string RenamePrefix = "sd-rename-";

    /// <summary>The host's requests to reload skills and plugins carry this prefix: each is answered to the viewer that asked.</summary>
    public const string ReloadPrefix = "sd-reload-";

    /// <summary>The host's live MCP control requests carry this prefix: each is answered to the viewer that asked.</summary>
    public const string McpPrefix = "sd-mcp-";

    /// <summary>The host's file rewind requests carry this prefix: each is answered to the viewer that asked.</summary>
    public const string RewindPrefix = "sd-rewind-";

    /// <summary>The host's background task controls (stop_task, background_tasks, get_task_output) carry this prefix.</summary>
    public const string TaskControlPrefix = "sd-task-";

    /// <summary>The host's working-directory change requests (set_cwd) carry this prefix.</summary>
    public const string CwdPrefix = "sd-cwd-";

    /// <summary>The host's ephemeral mid-turn side questions (/btw) carry this prefix.</summary>
    public const string BtwPrefix = "sd-btw-";

    public static string SideQuestionLine(string id, string question, IReadOnlyList<(string Question, string Response)>? history = null)
    {
        var req = new Dictionary<string, object> { ["subtype"] = "side_question", ["question"] = question, ["can_read"] = true };
        if (history is { Count: > 0 })
            req["history"] = history.Select(h => new { question = h.Question, response = h.Response }).ToArray();
        return JsonSerializer.Serialize(new { type = "control_request", request_id = id, request = req });
    }

    public static bool BtwAnswer(JsonElement line, out string id, out string error, out JsonElement answer) =>
        PrefixAnswer(line, BtwPrefix, "Side question failed.", out id, out error, out answer);

    public static string StopTaskLine(string id, string taskId) =>
        JsonSerializer.Serialize(new { type = "control_request", request_id = id, request = new { subtype = "stop_task", task_id = taskId } });

    public static string BackgroundTasksLine(string id, string toolUseId = "")
    {
        var req = new Dictionary<string, object> { ["subtype"] = "background_tasks" };
        if (toolUseId.Length > 0) req["tool_use_id"] = toolUseId;
        return JsonSerializer.Serialize(new { type = "control_request", request_id = id, request = req });
    }

    public static string GetTaskOutputLine(string id, string taskId) =>
        JsonSerializer.Serialize(new { type = "control_request", request_id = id, request = new { subtype = "get_task_output", task_id = taskId } });

    public static string SetCwdLine(string id, string path) =>
        JsonSerializer.Serialize(new { type = "control_request", request_id = id, request = new { subtype = "set_cwd", path, trust_accepted = true } });

    public static bool TaskControlAnswer(JsonElement line, out string id, out string error, out JsonElement answer) =>
        PrefixAnswer(line, TaskControlPrefix, "Task request failed.", out id, out error, out answer);

    public static bool CwdAnswer(JsonElement line, out string id, out string error, out JsonElement answer) =>
        PrefixAnswer(line, CwdPrefix, "Could not change directory.", out id, out error, out answer);

    static bool PrefixAnswer(JsonElement line, string prefix, string fallbackError, out string id, out string error, out JsonElement answer)
    {
        id = error = "";
        answer = default;
        if (Text(line, "type") != "control_response" || !line.TryGetProperty("response", out var response)) return false;
        id = Text(response, "request_id");
        if (!id.StartsWith(prefix, StringComparison.Ordinal)) return false;
        if (Text(response, "subtype") != "success")
            error = Text(response, "error") is { Length: > 0 } why ? why : fallbackError;
        else
            response.TryGetProperty("response", out answer);
        return true;
    }

    public static string RewindFilesLine(string id, string userMessageId, bool dryRun) =>
        JsonSerializer.Serialize(new { type = "control_request", request_id = id, request = new { subtype = "rewind_files", user_message_id = userMessageId, dry_run = dryRun } });

    public static bool RewindAnswer(JsonElement line, out string id, out string error, out JsonElement answer)
    {
        id = error = "";
        answer = default;
        if (Text(line, "type") != "control_response" || !line.TryGetProperty("response", out var response)) return false;
        id = Text(response, "request_id");
        if (!id.StartsWith(RewindPrefix, StringComparison.Ordinal)) return false;
        if (Text(response, "subtype") != "success")
            error = Text(response, "error") is { Length: > 0 } why ? why : "Could not rewind files.";
        else
            response.TryGetProperty("response", out answer);
        return true;
    }

    public static string McpStatusLine(string id) =>
        JsonSerializer.Serialize(new { type = "control_request", request_id = id, request = new { subtype = "mcp_status" } });

    public static string McpToggleLine(string id, string serverName, bool enabled) =>
        JsonSerializer.Serialize(new { type = "control_request", request_id = id, request = new { subtype = "mcp_toggle", serverName, enabled } });

    public static string McpReconnectLine(string id, string serverName) =>
        JsonSerializer.Serialize(new { type = "control_request", request_id = id, request = new { subtype = "mcp_reconnect", serverName } });

    public static bool McpAnswer(JsonElement line, out string id, out string error, out JsonElement answer)
    {
        id = error = "";
        answer = default;
        if (Text(line, "type") != "control_response" || !line.TryGetProperty("response", out var response)) return false;
        id = Text(response, "request_id");
        if (!id.StartsWith(McpPrefix, StringComparison.Ordinal)) return false;
        if (Text(response, "subtype") != "success")
            error = Text(response, "error") is { Length: > 0 } why ? why : "MCP request failed.";
        else
            response.TryGetProperty("response", out answer);
        return true;
    }

    public static byte[] ClaudeMcpFrame(string request, JsonElement answer)
    {
        var servers = new List<object>();
        JsonElement list = default;
        if (answer.ValueKind == JsonValueKind.Object)
        {
            if (answer.TryGetProperty("mcpServers", out var s1) && s1.ValueKind == JsonValueKind.Array) list = s1;
            else if (answer.TryGetProperty("servers", out var s2) && s2.ValueKind == JsonValueKind.Array) list = s2;
        }
        else if (answer.ValueKind == JsonValueKind.Array) list = answer;

        if (list.ValueKind == JsonValueKind.Array)
            foreach (var s in list.EnumerateArray())
            {
                string name = Text(s, "name");
                if (name.Length == 0) continue;
                string status = Text(s, "status");
                bool disabled = string.Equals(status, "disabled", StringComparison.OrdinalIgnoreCase);
                bool needsAuth = string.Equals(status, "needs-auth", StringComparison.OrdinalIgnoreCase) || string.Equals(status, "needs_auth", StringComparison.OrdinalIgnoreCase);
                bool connected = string.Equals(status, "connected", StringComparison.OrdinalIgnoreCase);
                string err = Text(s, "error");
                string transport = "stdio", url = "", command = "", scope = Text(s, "scope");
                if (scope.Length == 0) scope = "session";
                if (s.TryGetProperty("config", out var cfg) && cfg.ValueKind == JsonValueKind.Object)
                {
                    string t = Text(cfg, "type");
                    if (t.Length > 0) transport = t;
                    url = Text(cfg, "url");
                    command = Text(cfg, "command");
                    if (url.Length > 0 && t.Length == 0) transport = "http";
                }
                var tools = new List<object>();
                if (s.TryGetProperty("tools", out var ts) && ts.ValueKind == JsonValueKind.Array)
                    foreach (var t in ts.EnumerateArray())
                    {
                        string tn = t.ValueKind == JsonValueKind.String ? (t.GetString() ?? "") : Text(t, "name");
                        if (tn.Length > 0) tools.Add(new { name = tn, description = t.ValueKind == JsonValueKind.Object ? Text(t, "description") : "" });
                    }
                servers.Add(new
                {
                    name,
                    scope,
                    transport,
                    url,
                    command,
                    disabled,
                    needsAuth,
                    connected,
                    status,
                    error = err,
                    editable = false,
                    canToggle = true,
                    canReconnect = true,
                    tools,
                });
            }
        return Encoding.UTF8.GetBytes(JsonSerializer.Serialize(new
        {
            type = "mcp",
            request,
            ok = true,
            agent = "Claude",
            live = true,
            canToggle = true,
            canReconnect = true,
            servers,
        }));
    }

    public static string ReloadPluginsLine(string id) =>
        JsonSerializer.Serialize(new { type = "control_request", request_id = id, request = new { subtype = "reload_plugins" } });

    public static bool ReloadAnswer(JsonElement line, out string id, out string error, out JsonElement answer)
    {
        id = error = "";
        answer = default;
        if (Text(line, "type") != "control_response" || !line.TryGetProperty("response", out var response)) return false;
        id = Text(response, "request_id");
        if (!id.StartsWith(ReloadPrefix, StringComparison.Ordinal)) return false;
        if (Text(response, "subtype") != "success")
            error = Text(response, "error") is { Length: > 0 } why ? why : "The skills were not reloaded.";
        else
            response.TryGetProperty("response", out answer);
        return true;
    }

    /// <summary>
    /// The CLI's own request for naming a session from the application it runs in (measured, 2.1.x:
    /// it says <c>system session_title_changed</c> and then answers; it keeps no more than 200
    /// characters and refuses an empty name). Naming the session it is for makes the CLI refuse
    /// when it has since moved to another.
    /// </summary>
    public static string RenameLine(string id, string title, string session)
    {
        var request = new Dictionary<string, string> { ["subtype"] = "rename_session", ["title"] = title, ["source"] = "host" };
        if (session.Length > 0) request["session_id"] = session;
        return JsonSerializer.Serialize(new { type = "control_request", request_id = id, request });
    }

    /// <summary>Whether a line is the CLI's answer to one of the host's renames, and why it was refused when it was.</summary>
    public static bool RenameAnswer(JsonElement line, out string id, out string error)
    {
        id = error = "";
        if (Text(line, "type") != "control_response" || !line.TryGetProperty("response", out var response)) return false;
        id = Text(response, "request_id");
        if (!id.StartsWith(RenamePrefix, StringComparison.Ordinal)) return false;
        if (Text(response, "subtype") != "success") error = Text(response, "error") is { Length: > 0 } why ? why : "The session was not renamed.";
        return true;
    }

    readonly HashSet<string> _openRequests = new(StringComparer.Ordinal);
    /// <summary>Background agents the CLI says are still running: while there are any, a finished turn is not the end.</summary>
    int _agentsRunning;
    /// <summary>The kinds of background task that are an agent at work (measured, 2.1.325); a shell, a monitor or a memory job is not.</summary>
    static readonly HashSet<string> AgentTasks = new(StringComparer.Ordinal) { "local_agent", "remote_agent", "in_process_teammate", "local_workflow" };
    readonly List<(string Value, string Resolved, string Name, string Description, List<string> Efforts)> _models = new();
    readonly List<(string Name, string Description, string Hint)> _commands = new();
    bool _introduced;
    string _catalog = "";
    string _tasksFrame = "";
    string _mode = "", _model = "", _effort = "";
    string _modeOutsidePlan = "";

    /// <summary>The CLI was started again on another conversation: nothing it was asked before is still open. The settings stay, since the host puts them back.</summary>
    public void NewConversation() { _openRequests.Clear(); _tasksFrame = ""; }

    /// <summary>What <see cref="Apply"/> changed: the host record, the lists the CLI offers, the settings in force; and whether to ask the CLI for its settings again.</summary>
    public readonly record struct Change(bool Record, bool Catalog, bool Settings, bool Refresh, bool Tasks = false);

    /// <summary>
    /// Kept for a viewer that attaches later, or only passed to the viewers attached now. Token deltas
    /// and per-turn bookkeeping are the bulk of the stream and are worth nothing once the finished
    /// message has arrived, so they never take scrollback from the conversation itself. An answer to
    /// a control request is kept only when it settles a permission request: that is part of the
    /// conversation, where the answer to "which models are there" is not. Ask before <see cref="Apply"/>.
    /// </summary>
    public bool Durable(JsonElement line)
    {
        switch (Text(line, "type"))
        {
            case "stream_event":
            case "keep_alive":
                return false;
            case "system":
                return Text(line, "subtype") is not ("init" or "status" or "thinking_tokens" or "hook_started" or "hook_progress" or "hook_response" or "session_title_changed" or "commands_changed" or "background_tasks_changed" or "per_turn_effort_changed");
            case "control_response":
                return line.TryGetProperty("response", out var response) && _openRequests.Contains(Text(response, "request_id"));
            default:
                return true;
        }
    }

    /// <summary>Fold one outbound line into the record and into what this knows of the session's lists and settings.</summary>
    public Change Apply(JsonElement line, HostRecord record, DateTime now)
    {
        string before = Signature(record), catalog = _catalog, settings = SettingsFrame(), tasksBefore = _tasksFrame;
        bool refresh = false;
        switch (Text(line, "type"))
        {
            case "system":
                if (Text(line, "subtype") == "init")
                {
                    if (Text(line, "session_id") is { Length: > 0 } session) record.SessionId = session;
                    if (Text(line, "model") is { Length: > 0 } model) record.Model = _model = model;
                    if (Text(line, "permissionMode") is { Length: > 0 } mode) Mode(mode);
                    Status(record, "busy", now);
                }
                else if (Text(line, "subtype") == "session_title_changed" && Text(line, "title") is { Length: > 0 } named) record.Title = named;
                else if (Text(line, "subtype") == "commands_changed" && line.TryGetProperty("commands", out var pushedCommands) && pushedCommands.ValueKind == JsonValueKind.Array)
                    UpdateCommands(pushedCommands);
                else if (Text(line, "subtype") == "background_tasks_changed")
                {
                    // The whole set each time, not a change to it: what it lists is what runs.
                    _agentsRunning = 0;
                    var visible = new List<object>();
                    if (line.TryGetProperty("tasks", out var tasks) && tasks.ValueKind == JsonValueKind.Array)
                        foreach (var task in tasks.EnumerateArray())
                        {
                            if (task.TryGetProperty("ambient", out var ambient) && ambient.ValueKind == JsonValueKind.True) continue;
                            string taskType = Text(task, "task_type");
                            if (AgentTasks.Contains(taskType)) _agentsRunning++;
                            string tid = Text(task, "task_id");
                            if (tid.Length == 0) continue;
                            long startTime = task.TryGetProperty("start_time", out var st) && st.TryGetInt64(out long ms) ? ms : 0;
                            visible.Add(new
                            {
                                id = tid,
                                type = taskType,
                                subagent = Text(task, "subagent_type"),
                                description = Text(task, "description"),
                                startTime,
                                canOutput = taskType is "local_bash" or "monitor" or "shell",
                            });
                        }
                    _tasksFrame = JsonSerializer.Serialize(new { type = "bg_tasks", tasks = visible });
                    if (record.AgentStatus is "idle" or "scheduled") Status(record, TurnOver, now);
                }
                break;
            case "user":
                // The CLI replays what a local command printed ("Set model to …") as if it were typed; that starts no turn.
                if (line.TryGetProperty("isReplay", out var replay) && replay.ValueKind == JsonValueKind.True && !IsLocalCommandOutput(line))
                {
                    record.LastEvent = "UserPromptSubmit";
                    Status(record, "busy", now);
                }
                break;
            case "assistant":
                // A subagent's own lines are its work, not a turn of the conversation: they neither start one nor name its tool.
                if (line.TryGetProperty("parent_tool_use_id", out var parent) && parent.ValueKind == JsonValueKind.String) break;
                if (ToolName(line) is { Length: > 0 } tool) record.LastTool = tool;
                if (_openRequests.Count == 0) Status(record, "busy", now);
                break;
            case "control_request":
                if (line.TryGetProperty("request", out var request) && Text(request, "subtype") is "can_use_tool" or "elicitation")
                {
                    _openRequests.Add(Text(line, "request_id"));
                    string asked = Text(request, "subtype") == "elicitation"
                        ? (Text(request, "mcp_server_name") is { Length: > 0 } srv ? $"MCP:{srv}" : "MCP")
                        : Text(request, "tool_name");
                    if (asked.Length > 0) record.LastTool = asked;
                    record.LastEvent = "PermissionRequest";
                    Status(record, "waiting", now);
                }
                break;
            case "control_response":
                if (!line.TryGetProperty("response", out var response)) break;
                string id = Text(response, "request_id");
                if (_openRequests.Remove(id))
                {
                    // An answer can carry a mode to go on in (a plan approved "and accept edits"): the CLI is in it from here.
                    if (response.TryGetProperty("response", out var granted) && ModeIn(granted) is { Length: > 0 } next) Mode(next);
                    if (_openRequests.Count == 0) Status(record, "busy", now);
                    break;
                }
                if (Text(response, "subtype") != "success") break;
                response.TryGetProperty("response", out var answer);
                if (id == InitializeId) Introduced(answer);
                else if (id == SettingsId) InForce(answer, record);
                else if (id.StartsWith(SetPrefix, StringComparison.Ordinal))
                {
                    if (Text(answer, "mode") is { Length: > 0 } set) Mode(set);
                    refresh = true;
                }
                break;
            case "control_cancel_request":
                if (_openRequests.Remove(Text(line, "request_id")) && _openRequests.Count == 0) Status(record, "busy", now);
                break;
            case "result":
                _openRequests.Clear();
                record.LastEvent = "Stop";
                Status(record, TurnOver, now);
                // A typed /model or /effort changes them with no answer of its own; the end of a turn is when to look.
                refresh = true;
                break;
        }
        // The record carries what a restart has to put back: a session the person set to plan mode comes back planning.
        record.PermissionMode = _mode;
        record.Effort = _effort;
        return new Change(Signature(record) != before, _catalog != catalog, SettingsFrame() != settings, refresh, _tasksFrame != tasksBefore);
    }

    /// <summary>The CLI's answer to <c>initialize</c>: the models and commands it offers, cut to what a picker and a menu show.</summary>
    /// <summary>What a session whose turn is over is: scheduled while background agents run (their end brings it back), else idle.</summary>
    string TurnOver => _agentsRunning > 0 ? "scheduled" : "idle";

    void Introduced(JsonElement answer)
    {
        // A CLI that has just come up runs no background agents, and does not say so until something starts.
        _agentsRunning = 0;
        _tasksFrame = "";
        if (answer.ValueKind != JsonValueKind.Object) return;
        _introduced = true;
        if (Text(answer, "current_permission_mode") is { Length: > 0 } mode) Mode(mode);
        _models.Clear();
        if (answer.TryGetProperty("models", out var models) && models.ValueKind == JsonValueKind.Array)
            foreach (var m in models.EnumerateArray())
            {
                if (Text(m, "value").Length == 0) continue;
                var efforts = new List<string>();
                if (m.TryGetProperty("supportedEffortLevels", out var levels) && levels.ValueKind == JsonValueKind.Array)
                    foreach (var level in levels.EnumerateArray())
                        if (level.ValueKind == JsonValueKind.String && level.GetString() is { } lvl) efforts.Add(lvl);
                _models.Add((Text(m, "value"), Text(m, "resolvedModel"), Text(m, "displayName"), Text(m, "description"), efforts));
            }
        _commands.Clear();
        if (answer.TryGetProperty("commands", out var commands) && commands.ValueKind == JsonValueKind.Array)
            ParseCommands(commands);
        RebuildCatalog();
    }

    public Dictionary<string, string> CommandDescriptions()
    {
        var map = new Dictionary<string, string>(StringComparer.Ordinal);
        foreach (var c in _commands) map[c.Name] = c.Description;
        return map;
    }

    public bool UpdateCommands(JsonElement commands)
    {
        if (commands.ValueKind != JsonValueKind.Array) return false;
        string before = _catalog;
        _commands.Clear();
        ParseCommands(commands);
        if (_introduced) RebuildCatalog();
        return _catalog != before;
    }

    void ParseCommands(JsonElement commands)
    {
        foreach (var c in commands.EnumerateArray())
        {
            string name = Text(c, "name");
            if (name.Length == 0 || name.StartsWith("__", StringComparison.Ordinal)) continue;
            string description = Text(c, "description");
            if (description.Length > 240) description = description[..239] + "…";
            _commands.Add((name, description, Text(c, "argumentHint")));
        }
    }

    void RebuildCatalog()
    {
        var buffer = new ArrayBufferWriter<byte>();
        using (var w = new Utf8JsonWriter(buffer))
        {
            w.WriteStartObject();
            w.WriteString("type", "catalog");
            w.WriteBoolean("reload", true);
            w.WriteBoolean("mcp", true);
            w.WriteBoolean("rewind", true);
            w.WriteBoolean("bgTasks", true);
            w.WriteBoolean("cd", true);
            w.WriteBoolean("btw", true);
            w.WriteStartArray("models");
            foreach (var m in _models)
            {
                w.WriteStartObject();
                w.WriteString("value", m.Value);
                w.WriteString("resolved", m.Resolved);
                w.WriteString("name", m.Name);
                w.WriteString("description", m.Description);
                w.WriteStartArray("efforts");
                foreach (var level in m.Efforts) w.WriteStringValue(level);
                w.WriteEndArray();
                w.WriteEndObject();
            }
            w.WriteEndArray();
            w.WriteStartArray("commands");
            foreach (var c in _commands)
            {
                w.WriteStartObject();
                w.WriteString("name", c.Name);
                w.WriteString("description", c.Description);
                w.WriteString("hint", c.Hint);
                w.WriteEndObject();
            }
            w.WriteEndArray();
            w.WriteEndObject();
        }
        _catalog = Encoding.UTF8.GetString(buffer.WrittenSpan);
    }

    /// <summary>The CLI's answer to <c>get_settings</c>: the model and effort in force now.</summary>
    void InForce(JsonElement answer, HostRecord record)
    {
        if (answer.ValueKind != JsonValueKind.Object || !answer.TryGetProperty("applied", out var applied)) return;
        if (Text(applied, "model") is { Length: > 0 } model) record.Model = _model = model;
        _effort = Text(applied, "effort");
    }

    /// <summary>The frame that tells a viewer what the CLI offers; empty until the CLI has said.</summary>
    public string CatalogFrame() => _catalog;

    /// <summary>The frame listing active Claude background tasks; empty until reported.</summary>
    public string TasksFrame() => _tasksFrame;

    /// <summary>The frame that tells a viewer the permission mode, model and effort in force.</summary>
    /// <summary><c>resume</c> is the mode the session was in before it went into plan mode: what approving a plan goes back to by default.</summary>
    public string SettingsFrame() => JsonSerializer.Serialize(new { type = "settings", mode = _mode, model = _model, effort = _effort, resume = _modeOutsidePlan });

    void Mode(string mode)
    {
        _mode = mode;
        if (mode != "plan") _modeOutsidePlan = mode;
    }

    /// <summary>The mode an answer to a permission request switches the session to, if it names one.</summary>
    static string ModeIn(JsonElement answer)
    {
        if (answer.ValueKind != JsonValueKind.Object || !answer.TryGetProperty("updatedPermissions", out var updates) || updates.ValueKind != JsonValueKind.Array) return "";
        string mode = "";
        foreach (var update in updates.EnumerateArray())
            if (Text(update, "type") == "setMode" && Text(update, "mode") is { Length: > 0 } named) mode = named;
        return mode;
    }

    /// <summary>The CLI's answer to one of the host's own questions: tens of kilobytes no viewer reads; viewers get the frames made from it.</summary>
    public static bool AnswersTheHost(JsonElement line) =>
        Text(line, "type") == "control_response" && line.TryGetProperty("response", out var response)
        && Text(response, "request_id") is InitializeId or SettingsId;

    /// <summary>
    /// The CLI's answer to the host's <c>initialize</c>: the sign that it came up on the session it was
    /// started on. One that cannot (no such conversation) says a single
    /// <c>result error_during_execution</c> instead and exits, so its first word proves nothing
    /// (measured, Claude Code 2.1.323).
    /// </summary>
    public static bool Introduces(JsonElement line) =>
        Text(line, "type") == "control_response" && line.TryGetProperty("response", out var response)
        && Text(response, "request_id") == InitializeId && Text(response, "subtype") == "success";

    public static string InitializeLine() => ControlLine(InitializeId, "initialize");

    public static string SettingsLine() => ControlLine(SettingsId, "get_settings");

    static string ControlLine(string id, string subtype) =>
        JsonSerializer.Serialize(new { type = "control_request", request_id = id, request = new { subtype } });

    /// <summary>
    /// What puts a restarted session back in the mode and effort it had. Asked as a viewer's change
    /// would be, so the answers are read the same way. The model goes on the command line instead:
    /// set this way the CLI writes "Set model to" into the conversation at every restart.
    /// </summary>
    public static List<string> RestoreLines(string mode, string effort)
    {
        var lines = new List<string>();
        if (mode.Length > 0)
            lines.Add(JsonSerializer.Serialize(new { type = "control_request", request_id = SetPrefix + "restore-mode", request = new { subtype = "set_permission_mode", mode } }));
        if (effort.Length > 0)
            lines.Add(JsonSerializer.Serialize(new { type = "control_request", request_id = SetPrefix + "restore-effort", request = new { subtype = "apply_flag_settings", settings = new { effortLevel = effort } } }));
        return lines;
    }

    static bool IsLocalCommandOutput(JsonElement userLine) =>
        userLine.TryGetProperty("message", out var message) && message.TryGetProperty("content", out var content)
        && content.ValueKind == JsonValueKind.String && (content.GetString() ?? "").TrimStart().StartsWith("<local-command-", StringComparison.Ordinal);

    /// <summary>
    /// The line without the bytes of any image in it. A pasted screenshot is megabytes of base64, and
    /// one of them would push the conversation out of the scrollback; what stays says an image was there.
    /// </summary>
    public static byte[] WithoutImageData(byte[] line)
    {
        if (line.AsSpan().IndexOf("\"base64\""u8) < 0) return line;
        System.Text.Json.Nodes.JsonNode? root;
        try { root = System.Text.Json.Nodes.JsonNode.Parse(line); }
        catch (JsonException) { return line; }
        if (root == null || !Strip(root)) return line;
        return Encoding.UTF8.GetBytes(root.ToJsonString());
    }

    /// <summary>Longer than this, a subagent's tool input or result is cut in the scrollback: a viewer shows a line of it.</summary>
    const int SubagentTextKept = 1500;

    /// <summary>
    /// The line as the scrollback keeps it. Three things are megabytes a viewer never reads: an
    /// image's bytes, the structured copy of a tool result the CLI adds beside the readable one
    /// (for an edit, the whole file as it was), and what a subagent read and wrote along the way.
    /// The first two go; the third is cut to its beginning, since it is shown as progress.
    /// </summary>
    public static byte[] ForRing(byte[] line)
    {
        var span = line.AsSpan();
        bool sub = span.IndexOf("\"parent_tool_use_id\":\""u8) >= 0;
        if (!sub && span.IndexOf("\"base64\""u8) < 0 && span.IndexOf("\"tool_use_result\""u8) < 0 && span.IndexOf("\"tool_result_meta\""u8) < 0) return line;
        System.Text.Json.Nodes.JsonNode? root;
        try { root = System.Text.Json.Nodes.JsonNode.Parse(line); }
        catch (JsonException) { return line; }
        if (root is not System.Text.Json.Nodes.JsonObject top) return line;
        bool changed = top.Remove("tool_use_result") | top.Remove("tool_result_meta");
        changed |= Strip(top);
        if (top["parent_tool_use_id"] is System.Text.Json.Nodes.JsonValue parent && parent.TryGetValue<string>(out var of) && of.Length > 0
            && top["message"] is System.Text.Json.Nodes.JsonObject message && message["content"] is System.Text.Json.Nodes.JsonArray blocks)
            foreach (var block in blocks.OfType<System.Text.Json.Nodes.JsonObject>())
            {
                if (block["content"] is { } result && Cut(result) is { } shorter) { block["content"] = shorter; changed = true; }
                if (block["input"] is System.Text.Json.Nodes.JsonObject input)
                    foreach (var field in input.ToList())
                        if (field.Value is System.Text.Json.Nodes.JsonValue value && value.TryGetValue<string>(out var text) && text.Length > SubagentTextKept)
                        {
                            input[field.Key] = text[..SubagentTextKept] + "…";
                            changed = true;
                        }
            }
        return changed ? Encoding.UTF8.GetBytes(top.ToJsonString()) : line;
    }

    /// <summary>A tool result as its first stretch of text, or null when it is already short.</summary>
    static string? Cut(System.Text.Json.Nodes.JsonNode result)
    {
        string text;
        if (result is System.Text.Json.Nodes.JsonValue value && value.TryGetValue<string>(out var plain)) text = plain;
        else if (result is System.Text.Json.Nodes.JsonArray parts)
            text = string.Join("\n", parts.OfType<System.Text.Json.Nodes.JsonObject>()
                .Select(part => part["text"] is System.Text.Json.Nodes.JsonValue t && t.TryGetValue<string>(out var words) ? words : ""));
        else return null;
        if (result is System.Text.Json.Nodes.JsonValue && text.Length <= SubagentTextKept) return null;
        return text.Length <= SubagentTextKept ? text : text[..SubagentTextKept] + "…";
    }

    static bool Strip(System.Text.Json.Nodes.JsonNode node)
    {
        bool changed = false;
        if (node is System.Text.Json.Nodes.JsonArray array)
        {
            foreach (var item in array)
                if (item != null) changed |= Strip(item);
        }
        else if (node is System.Text.Json.Nodes.JsonObject obj)
        {
            if (obj["type"] is System.Text.Json.Nodes.JsonValue type && type.TryGetValue<string>(out var kind) && kind is "image" or "document"
                && obj["source"] is System.Text.Json.Nodes.JsonObject source
                && source["data"] is System.Text.Json.Nodes.JsonValue data && data.TryGetValue<string>(out var bytes) && bytes.Length > 0)
            {
                source["omitted"] = bytes.Length;
                source["data"] = "";
                return true;
            }
            foreach (var pair in obj.ToList())
                if (pair.Value != null) changed |= Strip(pair.Value);
        }
        return changed;
    }

    static void Status(HostRecord record, string status, DateTime now)
    {
        if (record.AgentStatus == status) return;
        record.AgentStatus = status;
        record.StatusAt = now;
    }

    internal static string Signature(HostRecord r) => $"{r.AgentStatus}|{r.StatusAt?.Ticks}|{r.SessionId}|{r.Model}|{r.Title}|{r.LastTool}|{r.LastEvent}|{r.PermissionMode}|{r.Effort}|{r.ContextTokens}|{r.ContextWindow}";

    /// <summary>
    /// The CLI asks its controller things over the same pipe. A viewer answers permission requests;
    /// anything else has nobody to answer it, and an unanswered request stalls the turn, so the host
    /// declines it here. Null when the line needs no answer from the host.
    /// </summary>
    public static string? Decline(JsonElement line)
    {
        if (Text(line, "type") != "control_request" || !line.TryGetProperty("request", out var request)) return null;
        string subtype = Text(request, "subtype");
        if (subtype is "can_use_tool" or "elicitation") return null;
        return JsonSerializer.Serialize(new
        {
            type = "control_response",
            response = new { subtype = "error", request_id = Text(line, "request_id"), error = $"Session Deck does not handle {subtype} requests" },
        });
    }

    /// <summary>One person's message, as the CLI reads it from its input.</summary>
    public static string UserLine(string text) =>
        JsonSerializer.Serialize(new { type = "user", message = new { role = "user", content = text }, parent_tool_use_id = (string?)null, session_id = "" });

    /// <summary>What a viewer sent, as whole lines the CLI can read: anything that is not a JSON object is dropped rather than left to break the stream.</summary>
    public static List<string> InputLines(string data)
    {
        var lines = new List<string>();
        foreach (var raw in data.Split('\n'))
        {
            string line = raw.Trim();
            if (line.Length == 0) continue;
            try
            {
                using var doc = JsonDocument.Parse(line);
                if (doc.RootElement.ValueKind == JsonValueKind.Object) lines.Add(line);
            }
            catch (JsonException) { }
        }
        return lines;
    }

    /// <summary>A live-only line wrapped as the text frame a viewer gets it in.</summary>
    public static byte[] LiveFrame(ReadOnlySpan<byte> line)
    {
        var head = "{\"type\":\"live\",\"line\":"u8;
        var frame = new byte[head.Length + line.Length + 1];
        head.CopyTo(frame);
        line.CopyTo(frame.AsSpan(head.Length));
        frame[^1] = (byte)'}';
        return frame;
    }

    /// <summary>A line the host itself adds to the conversation: something the CLI printed outside the protocol, or why it ended.</summary>
    public static byte[] HostLine(string subtype, string text)
    {
        var buffer = new ArrayBufferWriter<byte>();
        using (var w = new Utf8JsonWriter(buffer))
        {
            w.WriteStartObject();
            w.WriteString("type", "host");
            w.WriteString("subtype", subtype);
            w.WriteString("text", text);
            w.WriteEndObject();
        }
        return buffer.WrittenSpan.ToArray();
    }

    internal static byte[]? HistoryLine(string transcriptLine) => ChatTranscript.Line(Encoding.UTF8.GetBytes(transcriptLine), -1);

    /// <summary>
    /// A page of earlier conversation as the frame a viewer asked for: the lines, and where to ask
    /// before for the page ahead of it (null when the conversation starts here).
    /// </summary>
    public static byte[] HistoryFrame(ChatTranscript.Page page, string request)
    {
        var buffer = new ArrayBufferWriter<byte>();
        using (var w = new Utf8JsonWriter(buffer))
        {
            w.WriteStartObject();
            w.WriteString("type", "history");
            w.WriteString("request", request);
            if (page.Next >= 0) w.WriteNumber("next", page.Next); else w.WriteNull("next");
            w.WriteStartArray("lines");
            foreach (var line in page.Lines) w.WriteRawValue(line, skipInputValidation: true);
            w.WriteEndArray();
            w.WriteEndObject();
        }
        return buffer.WrittenSpan.ToArray();
    }

    static string? ToolName(JsonElement assistantLine)
    {
        if (!assistantLine.TryGetProperty("message", out var message) || !message.TryGetProperty("content", out var content) || content.ValueKind != JsonValueKind.Array) return null;
        string? name = null;
        foreach (var block in content.EnumerateArray())
            if (Text(block, "type") == "tool_use") name = Text(block, "name");
        return name;
    }

    static bool True(JsonElement root, string name) => root.TryGetProperty(name, out var v) && v.ValueKind == JsonValueKind.True;

    static string Text(JsonElement root, string name) =>
        root.ValueKind == JsonValueKind.Object && root.TryGetProperty(name, out var v) && v.ValueKind == JsonValueKind.String ? v.GetString() ?? "" : "";
}
