using System.IO;
using System.Text;
using System.Text.Json;
using Effect = SessionDeck.Host.ChatEffect;
using Kind = SessionDeck.Host.ChatEffectKind;
using Seed = SessionDeck.Host.ChatSeed;

namespace SessionDeck.Host;

/// <summary>
/// A Codex chat: <c>codex app-server</c> on plain pipes, spoken to in JSON-RPC (one object per line).
/// Codex has no stream-json mode, so this turns what the app server says into the lines a chat
/// viewer already reads from Claude (a user line, an assistant line, a tool call and its result, a
/// permission request, a result at the end of a turn), and what a viewer sends into the app
/// server's requests. The pane is then one pane for both. Measured against codex-cli 0.167.2.
/// <para>Unlike Claude on pipes, one app server can start, resume and list conversations
/// ("threads") itself, so moving to another conversation and reading earlier turns are requests
/// here and never a restart.</para>
/// </summary>
internal sealed class CodexChat : IChatAgent
{
    /// <summary>The modes a Codex chat runs in: asking before each command and file change, full access, or plan mode.</summary>
    public const string Ask = "default", Full = "bypassPermissions", Plan = "plan";

    const string RequestPrefix = "cx-";
    const int SeedTurns = 30, PageTurns = 30;

    sealed record Pending(string What, string Request = "", string Tag = "", string Uuid = "", string Session = "", string Name = "", string ViewerId = "", Dictionary<string, string>? Before = null);
    sealed record GoalState(string Objective, string Status, long? TokenBudget, long TokensUsed, long TimeUsedSeconds, long CreatedAt, long UpdatedAt);

    static readonly HashSet<string> GoalStatuses = new(StringComparer.Ordinal) { "active", "paused", "blocked", "usageLimited", "budgetLimited", "complete" };

    readonly string _cwd;
    readonly string? _attachmentsDir;
    readonly int _budget;
    readonly Dictionary<long, Pending> _pending = new();
    /// <summary>Requests for approval or elicitation the app server is waiting on, by the id a viewer answers with.</summary>
    readonly Dictionary<string, (JsonElement Id, bool File, bool Elicit)> _open = new(StringComparer.Ordinal);
    readonly HashSet<string> _toolsShown = new(StringComparer.Ordinal);
    /// <summary>For the first message of a page already given out: the cursor of the page before it (null when there is none).</summary>
    readonly Dictionary<string, string?> _pageBefore = new(StringComparer.Ordinal);
    readonly List<JsonElement> _waiting = new();
    readonly List<object> _models = new();
    readonly Dictionary<string, string> _skills = new(StringComparer.Ordinal);
    long _next = 1;
    string _thread = "", _resume, _turn = "", _model, _effort, _mode, _catalog = "", _goalFrame = "", _usageFrame = "", _rateLimitsFrame = "", _diffFrame = "", _queueFrame = "";
    GoalState? _goal;
    bool _turnStarting, _titled, _skillsRequested;
    string _initialTitle = "";

    /// <param name="session">The thread to resume, or empty to start one.</param>
    /// <param name="budget">How many bytes of earlier conversation the scrollback is started with.</param>
    public CodexChat(string cwd, string session, string model, string effort, string mode, int budget = 2 * 1024 * 1024, string? attachmentsDir = null, string initialTitle = "")
    {
        _cwd = cwd;
        _attachmentsDir = attachmentsDir;
        _resume = session;
        _model = model;
        _effort = effort;
        _mode = mode is Ask or Plan ? mode : Full;
        _budget = budget;
        if (session.Length == 0 && initialTitle.Length > 0) _initialTitle = ChatNames.Clean(initialTitle);
    }

    public string Thread => _thread;

    public string CatalogFrame() => _catalog;

    public string SettingsFrame() => JsonSerializer.Serialize(new { type = "settings", mode = _mode, model = _model, effort = _effort, resume = "" });

    public string GoalFrame() => _goalFrame;

    public IReadOnlyList<string> StateFrames()
    {
        var list = new List<string>(4);
        if (_usageFrame.Length > 0) list.Add(_usageFrame);
        if (_rateLimitsFrame.Length > 0) list.Add(_rateLimitsFrame);
        if (_diffFrame.Length > 0) list.Add(_diffFrame);
        if (_queueFrame.Length > 0) list.Add(_queueFrame);
        return list;
    }

    // ---- to the app server ----

    Effect Call(string method, object @params, Pending pending)
    {
        long id = _next++;
        _pending[id] = pending;
        return new Effect(Kind.ToCli, JsonSerializer.SerializeToUtf8Bytes(new { id, method, @params }));
    }

    static Effect Notify(string method) => new(Kind.ToCli, JsonSerializer.SerializeToUtf8Bytes(new { method, @params = new { } }));

    static Effect Durable(object line) => new(Kind.Durable, JsonSerializer.SerializeToUtf8Bytes(line));
    static Effect Live(object line) => new(Kind.Live, JsonSerializer.SerializeToUtf8Bytes(line));
    static Effect Frame(string json) => new(Kind.Frame, Encoding.UTF8.GetBytes(json));

    string ApprovalPolicy => _mode is Ask or Plan ? "untrusted" : "never";

    /// <summary>The first thing said to the app server. The rest follows its answer.</summary>
    public List<Effect> Start() => new()
    {
        Call("initialize", new { clientInfo = new { name = "session-deck", title = "Session Deck", version = "1" }, capabilities = (object?)null }, new Pending("initialize")),
    };

    Effect OpenThread()
    {
        // The sandbox is off in both modes: on Windows the restricted-token sandbox refuses to run commands at all
        // ("cannot enforce split writable root sets"), so asking first is the only protection there is to offer.
        if (_resume.Length > 0)
            return Call("thread/resume", Clean(new Dictionary<string, object?> { ["threadId"] = _resume, ["excludeTurns"] = true, ["approvalPolicy"] = ApprovalPolicy, ["sandbox"] = "danger-full-access", ["model"] = Blank(_model) }), new Pending("thread", Session: _resume));
        return Call("thread/start", Clean(new Dictionary<string, object?> { ["cwd"] = _cwd, ["approvalPolicy"] = ApprovalPolicy, ["sandbox"] = "danger-full-access", ["model"] = Blank(_model) }), new Pending("thread"));
    }

    static string? Blank(string s) => s.Length > 0 ? s : null;

    static Dictionary<string, object?> Clean(Dictionary<string, object?> d)
    {
        foreach (var key in d.Where(kv => kv.Value == null).Select(kv => kv.Key).ToList()) d.Remove(key);
        return d;
    }

    Effect StartTurn(JsonElement input)
    {
        _turnStarting = true;
        object? collaborationMode = _mode == Plan
            ? new
            {
                mode = "plan",
                settings = Clean(new Dictionary<string, object?> { ["model"] = Blank(_model), ["reasoning_effort"] = Blank(_effort) }),
            }
            : null;
        return Call("turn/start", Clean(new Dictionary<string, object?>
        {
            ["threadId"] = _thread, ["input"] = input, ["approvalPolicy"] = ApprovalPolicy, ["sandboxPolicy"] = new { type = "dangerFullAccess" },
            ["model"] = Blank(_model), ["effort"] = Blank(_effort), ["collaborationMode"] = collaborationMode,
        }), new Pending("turn"));
    }

    Effect Steer(JsonElement input) => Call("turn/steer", new { threadId = _thread, expectedTurnId = _turn, input }, new Pending("steer"));

    // ---- from a viewer ----

    /// <summary>One line a viewer typed or clicked: a message, an answer to a request for approval, or a change of setting.</summary>
    public List<Effect> FromViewer(JsonElement line, HostRecord record, DateTime now)
    {
        var effects = new List<Effect>();
        switch (Text(line, "type"))
        {
            case "user":
                if (!Get(line, "message", out var message) || !Get(message, "content", out var content)) break;
                if (TrySlashCommand(content, record, now, effects)) break;
                var input = Input(content);
                if (input.GetArrayLength() == 0) break;
                record.LastEvent = "UserPromptSubmit";
                Status(record, "busy", now);
                // Before the thread is open, or between asking for a turn and learning its id, there is nothing to address the message to yet.
                if (_thread.Length == 0 || _turnStarting) _waiting.Add(input);
                else effects.Add(_turn.Length > 0 ? Steer(input) : StartTurn(input));
                break;
            case "control_response":
                if (!Get(line, "response", out var response)) break;
                string key = Text(response, "request_id");
                if (!_open.Remove(key, out var asked)) break;
                bool allow = false, always = false;
                JsonElement answer = default;
                if (Get(response, "response", out var ans) && ans.ValueKind == JsonValueKind.Object)
                {
                    answer = ans;
                    allow = Text(answer, "behavior") == "allow" || Text(answer, "action") == "accept";
                    always = Get(answer, "updatedPermissions", out var kept) && kept.ValueKind == JsonValueKind.Array && kept.GetArrayLength() > 0;
                }
                object cliResult = asked.Elicit
                    ? (allow ? (object)new { action = "accept", content = ExtractElicitContent(answer) } : new { action = "decline" })
                    : new { decision = allow ? always ? "acceptForSession" : "accept" : "decline" };
                effects.Add(new Effect(Kind.ToCli, JsonSerializer.SerializeToUtf8Bytes(new { id = asked.Id, result = cliResult })));
                effects.Add(new Effect(Kind.Durable, Encoding.UTF8.GetBytes(line.GetRawText())));
                if (_open.Count == 0) Status(record, "busy", now);
                break;
            case "control_request":
                string id = Text(line, "request_id");
                if (!Get(line, "request", out var request)) break;
                string subtype = Text(request, "subtype");
                if (subtype == "set_goal")
                {
                    string status = Text(request, "status");
                    string objective = Text(request, "objective") is { Length: > 0 } given ? given : (_goal?.Objective ?? "");
                    long? budget = Get(request, "tokenBudget", out var tb) && tb.ValueKind == JsonValueKind.Number && tb.TryGetInt64(out long parsedBudget)
                        ? parsedBudget : _goal?.TokenBudget;
                    if (_thread.Length == 0 || objective.Length == 0 || !GoalStatuses.Contains(status))
                    {
                        effects.Add(Live(new { type = "control_response", response = new { subtype = "error", request_id = id, error = "There is no goal to update." } }));
                        break;
                    }
                    effects.Add(Call("thread/goal/set", Clean(new Dictionary<string, object?>
                    {
                        ["threadId"] = _thread, ["objective"] = objective, ["status"] = status, ["tokenBudget"] = budget, ["origin"] = "user",
                    }), new Pending("goal_set", ViewerId: id)));
                    break;
                }
                if (subtype == "clear_goal")
                {
                    if (_thread.Length == 0)
                    {
                        effects.Add(Live(new { type = "control_response", response = new { subtype = "error", request_id = id, error = "There is no goal to clear." } }));
                        break;
                    }
                    effects.Add(Call("thread/goal/clear", new { threadId = _thread, origin = "user" }, new Pending("goal_clear", ViewerId: id)));
                    break;
                }
                if (subtype == "approve_guardian")
                {
                    string reviewId = Text(request, "reviewId");
                    if (_thread.Length == 0 || reviewId.Length == 0)
                    {
                        effects.Add(Live(new { type = "control_response", response = new { subtype = "error", request_id = id, error = "There is no Guardian review to approve." } }));
                        break;
                    }
                    effects.Add(Call("thread/approveGuardianDeniedAction", new { threadId = _thread, reviewId }, new Pending("guardian_approve", ViewerId: id, Name: reviewId)));
                    break;
                }
                bool done = true;
                if (subtype == "interrupt") { if (_turn.Length > 0) effects.Add(Call("turn/interrupt", new { threadId = _thread, turnId = _turn }, new Pending("interrupt"))); }
                else if (subtype == "set_model" && Text(request, "model") is { Length: > 0 } model) record.Model = _model = model;
                else if (subtype == "set_permission_mode" && Text(request, "mode") is Ask or Full or Plan) record.PermissionMode = _mode = Text(request, "mode");
                else if (subtype == "apply_flag_settings" && Get(request, "settings", out var settings) && Text(settings, "effortLevel") is { Length: > 0 } effort) record.Effort = _effort = effort;
                else done = false;
                // The model, the effort and the mode are sent with each turn, so a change is in force from the next one.
                effects.Add(Live(done
                    ? new { type = "control_response", response = (object)new { subtype = "success", request_id = id, response = new { mode = _mode } } }
                    : new { type = "control_response", response = (object)new { subtype = "error", request_id = id, error = $"Codex has no {subtype} setting" } }));
                if (done && subtype != "interrupt") effects.Add(Frame(SettingsFrame()));
                break;
        }
        return effects;
    }

    /// <summary>A viewer's message as the app server takes it: text, images as data URLs, and PDFs saved to disk.</summary>
    JsonElement Input(JsonElement content)
    {
        var parts = new List<object>();
        if (content.ValueKind == JsonValueKind.String) { if (content.GetString() is { Length: > 0 } text) parts.Add(new { type = "text", text, text_elements = Array.Empty<object>() }); }
        else if (content.ValueKind == JsonValueKind.Array)
            foreach (var block in content.EnumerateArray())
            {
                string type = Text(block, "type");
                if (type == "text" && Text(block, "text") is { Length: > 0 } said) parts.Add(new { type = "text", text = said, text_elements = Array.Empty<object>() });
                else if (type == "image" && Get(block, "source", out var source) && Text(source, "data") is { Length: > 0 } data)
                    parts.Add(new { type = "image", url = $"data:{Text(source, "media_type")};base64,{data}" });
                else if (type == "document" && Get(block, "source", out var docSource) && Text(docSource, "data") is { Length: > 0 } docData)
                {
                    if (ChatAttachments.SavePdf(Text(block, "title"), docData, _attachmentsDir) is { } saved)
                        parts.Add(new { type = "text", text = ChatAttachments.FormatReference(saved.Name, saved.Path), text_elements = Array.Empty<object>() });
                }
            }
        return JsonSerializer.SerializeToElement(parts);
    }

    /// <summary>The conversations in this folder, for the viewer that asked.</summary>
    public List<Effect> Sessions(string request, string tag) => new()
    {
        Call("thread/list", new { cwd = _cwd, limit = 100, sortKey = "updated_at", useStateDbOnly = true }, new Pending("sessions", request, tag)),
    };

    /// <summary>Name the thread: <c>thread/name/set</c>, which Codex keeps with the thread (measured, 0.167: answered <c>{}</c>, then <c>thread/name/updated</c>).</summary>
    /// <summary>Codex says when each thing it says is whole: nothing here waits on a pause.</summary>
    public List<Effect> Tick(HostRecord record, DateTime now) => new();

    /// <summary>Reload Codex skills from disk via <c>skills/list</c> with <c>forceReload: true</c>.</summary>
    public List<Effect> Commands(string request, string tag) => new()
    {
        Call("skills/list", new { cwds = new[] { _cwd }, forceReload = true }, new Pending("skills_reload", request, tag, Before: new Dictionary<string, string>(_skills, StringComparer.Ordinal))),
    };

    public List<Effect> Mcp(string request, JsonElement ask, string tag)
    {
        string action = Text(ask, "action");
        if (action is "reconnect" or "reload")
            return new() { Call("config/mcpServer/reload", new { }, new Pending("mcp_reload", request, tag)) };
        if (action is "" or "status" or "list")
            return new() { Call("mcpServerStatus/list", new { }, new Pending("mcp_status", request, tag)) };
        return new()
        {
            new Effect(Kind.Reply, Encoding.UTF8.GetBytes(JsonSerializer.Serialize(new { type = "mcp", request, ok = false, error = $"Codex MCP supports status and reload (not {action})." })), tag),
        };
    }

    public List<Effect> Fork(string request, string messageId, string turnId, string tag)
    {
        string refusal = _thread.Length == 0 ? "There is no conversation to fork yet."
            : _turn.Length > 0 || _turnStarting ? "Stop the current turn first."
            : _pending.Values.Any(p => p.What is "switch" or "seed" or "fork" or "revert") ? "The session is already changing." : "";
        if (refusal.Length > 0)
            return new() { new Effect(Kind.Reply, Encoding.UTF8.GetBytes(JsonSerializer.Serialize(new { type = "forked", request, ok = false, error = refusal })), tag) };
        var args = Clean(new Dictionary<string, object?>
        {
            ["threadId"] = _thread,
            ["excludeTurns"] = true,
            ["approvalPolicy"] = ApprovalPolicy,
            ["sandbox"] = "danger-full-access",
            ["lastTurnId"] = Blank(turnId),
        });
        return new() { Call("thread/fork", args, new Pending("fork", request, tag, Session: _thread)) };
    }

    public List<Effect> Rewind(string request, string messageId, string turnId, bool dryRun, string tag)
    {
        string refusal = _thread.Length == 0 ? "There is no conversation to rewind yet."
            : turnId.Length == 0 ? "No turn id to rewind to."
            : _turn.Length > 0 || _turnStarting ? "Stop the current turn first."
            : _pending.Values.Any(p => p.What is "switch" or "seed" or "fork" or "revert") ? "The session is already changing." : "";
        if (refusal.Length > 0)
            return new() { new Effect(Kind.Reply, Encoding.UTF8.GetBytes(JsonSerializer.Serialize(new { type = "rewound", request, ok = false, dryRun, error = refusal })), tag) };
        if (dryRun)
            return new() { new Effect(Kind.Reply, Encoding.UTF8.GetBytes(JsonSerializer.Serialize(new { type = "rewound", request, ok = true, dryRun = true, canRewind = true })), tag) };
        return new() { Call("thread/revert", new { threadId = _thread, beforeTurnId = turnId }, new Pending("revert", request, tag, Session: _thread)) };
    }

    bool TrySlashCommand(JsonElement content, HostRecord record, DateTime now, List<Effect> effects)
    {
        if (content.ValueKind != JsonValueKind.String) return false;
        string raw = (content.GetString() ?? "").Trim();
        if (!raw.StartsWith('/')) return false;
        int sp = raw.IndexOfAny(new[] { ' ', '\t', '\r', '\n' });
        string cmd = (sp < 0 ? raw[1..] : raw[1..sp]).ToLowerInvariant();
        string rest = sp < 0 ? "" : raw[(sp + 1)..].Trim();
        if (cmd == "compact")
        {
            if (_thread.Length == 0 || _turn.Length > 0 || _turnStarting)
            {
                effects.Add(Durable(new { type = "host", subtype = "stderr", text = "Stop the current turn before compacting." }));
                return true;
            }
            Status(record, "busy", now);
            effects.Add(Call("thread/compact/start", new { threadId = _thread }, new Pending("compact")));
            return true;
        }
        if (cmd == "review")
        {
            if (_thread.Length == 0 || _turn.Length > 0 || _turnStarting)
            {
                effects.Add(Durable(new { type = "host", subtype = "stderr", text = "Stop the current turn before starting a review." }));
                return true;
            }
            object target = ParseReviewTarget(rest);
            _turnStarting = true;
            Status(record, "busy", now);
            effects.Add(Call("review/start", new { threadId = _thread, target }, new Pending("review")));
            return true;
        }
        return false;
    }

    static object ParseReviewTarget(string rest)
    {
        if (rest.Length == 0) return new { type = "uncommittedChanges" };
        if (rest.StartsWith("base ", StringComparison.OrdinalIgnoreCase) && rest[5..].Trim() is { Length: > 0 } branch)
            return new { type = "baseBranch", branch };
        if (rest.StartsWith("commit ", StringComparison.OrdinalIgnoreCase) && rest[7..].Trim() is { Length: > 0 } commitArg)
        {
            int sp = commitArg.IndexOf(' ');
            string sha = sp < 0 ? commitArg : commitArg[..sp];
            string title = sp < 0 ? "" : commitArg[(sp + 1)..].Trim();
            return title.Length > 0 ? (object)new { type = "commit", sha, title } : new { type = "commit", sha };
        }
        return new { type = "custom", instructions = rest };
    }

    public List<Effect> Rename(string request, string name, string tag, HostRecord record)
    {
        if (_thread.Length == 0) return new() { new Effect(Kind.Reply, ChatSessions.NotRenamedFrame(request, "There is no conversation to name yet."), tag) };
        return new() { Call("thread/name/set", new { threadId = _thread, name }, new Pending("rename", request, tag, Session: _thread, Name: name)) };
    }

    /// <summary>Move to another conversation. Refused, to the asking viewer, when it is not one or a turn is running.</summary>
    public List<Effect> Resume(string request, string session, string tag)
    {
        string refusal = !ChatSessions.IsSessionId(session) ? "That conversation is not in this folder."
            : string.Equals(session, _thread, StringComparison.OrdinalIgnoreCase) ? "That conversation is the one open here."
            : _turn.Length > 0 || _turnStarting ? "Stop the current turn first."
            : _pending.Values.Any(p => p.What is "switch" or "seed") ? "The session is already changing." : "";
        if (refusal.Length > 0) return new() { new Effect(Kind.Reply, ChatSessions.RefusedFrame(request, refusal), tag) };
        return new()
        {
            Call("thread/resume", new { threadId = session, excludeTurns = true, approvalPolicy = ApprovalPolicy, sandbox = "danger-full-access" }, new Pending("switch", request, tag, Session: session)),
        };
    }

    /// <summary>
    /// The conversation before the message a viewer names as its oldest. The app server pages turns
    /// newest first behind an opaque cursor; the cursor that follows a page already given out is
    /// kept by that page's first message, and a message not known that way is looked for from the
    /// newest turn back.
    /// </summary>
    public List<Effect> History(string request, string uuid, string tag)
    {
        if (_thread.Length == 0 || uuid.Length == 0) return new() { new Effect(Kind.Reply, HistoryFrame(new List<byte[]>(), false, request), tag) };
        if (_pageBefore.TryGetValue(uuid, out var cursor))
        {
            if (cursor == null) return new() { new Effect(Kind.Reply, HistoryFrame(new List<byte[]>(), false, request), tag) };
            return new() { Turns(cursor, new Pending("history", request, tag)) };
        }
        return new() { Turns(null, new Pending("walk", request, tag, uuid)) };
    }

    Effect Turns(string? cursor, Pending pending) =>
        Call("thread/turns/list", Clean(new Dictionary<string, object?> { ["threadId"] = _thread, ["limit"] = pending.What == "seed" ? SeedTurns : PageTurns, ["sortDirection"] = "desc", ["itemsView"] = "full", ["cursor"] = cursor }), pending);

    static byte[] HistoryFrame(List<byte[]> lines, bool more, string request) => ChatStream.HistoryFrame(new ChatTranscript.Page(lines, more ? 1 : -1), request);

    // ---- from the app server ----

    /// <summary>One line the app server said: an answer to something asked, a request of its own, or a notification.</summary>
    public List<Effect> FromCli(JsonElement msg, HostRecord record, DateTime now)
    {
        var effects = new List<Effect>();
        if (msg.ValueKind != JsonValueKind.Object) return effects;
        bool hasId = Get(msg, "id", out var id) && id.ValueKind is JsonValueKind.Number or JsonValueKind.String;
        string method = Text(msg, "method");
        if (!Get(msg, "params", out var p)) p = default;
        if (method.Length == 0)
        {
            if (hasId && id.ValueKind == JsonValueKind.Number && id.TryGetInt64(out long answered) && _pending.Remove(answered, out var pending)) Answered(pending, msg, record, now, effects);
            return effects;
        }
        if (hasId) { Asked(id, method, p, record, now, effects); return effects; }
        // Another thread's news is not this conversation's (the one moved away from can still be finishing something).
        if (Text(p, "threadId") is { Length: > 0 } about && !string.Equals(about, _thread, StringComparison.OrdinalIgnoreCase)) return effects;
        switch (method)
        {
            case "turn/started":
                if (Get(p, "turn", out var started)) _turn = Text(started, "id");
                _turnStarting = false;
                if (_diffFrame.Length > 0)
                {
                    _diffFrame = "";
                    effects.Add(Frame(JsonSerializer.Serialize(new { type = "turn_diff", diff = "" })));
                }
                effects.Add(Live(new { type = "system", subtype = "init", session_id = _thread, model = _model, permissionMode = _mode }));
                Status(record, "busy", now);
                Flush(effects);
                break;
            case "item/started":
                if (Get(p, "item", out var began)) ItemStarted(began, record, effects);
                break;
            case "item/agentMessage/delta":
            case "item/plan/delta":
                effects.Add(Live(new { type = "stream_event", @event = new { type = "content_block_delta", delta = new { type = "text_delta", text = Text(p, "delta") } }, parent_tool_use_id = (string?)null }));
                break;
            case "item/reasoning/summaryTextDelta":
            case "item/reasoning/textDelta":
                effects.Add(Live(new { type = "stream_event", @event = new { type = "content_block_delta", delta = new { type = "thinking_delta", thinking = Text(p, "delta") } }, parent_tool_use_id = (string?)null }));
                break;
            case "item/commandExecution/outputDelta":
            case "item/fileChange/outputDelta":
            {
                string itemId = Text(p, "itemId"), delta = Text(p, "delta");
                if (itemId.Length > 0 && delta.Length > 0)
                    effects.Add(Live(new { type = "system", subtype = "tool_output_delta", tool_use_id = itemId, delta }));
                break;
            }
            case "item/mcpToolCall/progress":
            {
                string itemId = Text(p, "itemId"), message = Text(p, "message");
                if (itemId.Length > 0 && message.Length > 0)
                    effects.Add(Live(new { type = "system", subtype = "tool_progress", tool_use_id = itemId, message }));
                break;
            }
            case "turn/diff/updated":
            {
                string diff = Text(p, "diff");
                _diffFrame = diff.Length > 0 ? JsonSerializer.Serialize(new { type = "turn_diff", diff }) : "";
                effects.Add(Frame(_diffFrame.Length > 0 ? _diffFrame : JsonSerializer.Serialize(new { type = "turn_diff", diff = "" })));
                break;
            }
            case "thread/tokenUsage/updated":
                if (Get(p, "tokenUsage", out var tokenUsage)) UpdateUsage(tokenUsage, record, effects);
                break;
            case "account/rateLimits/updated":
                if (Get(p, "rateLimits", out var rateLimits)) SetRateLimits(rateLimits, effects);
                break;
            case "item/completed":
                if (Get(p, "item", out var ended))
                {
                    string itemTurn = Text(p, "turnId") is { Length: > 0 } tid ? tid : _turn;
                    foreach (var line in Lines(ended, history: false, _toolsShown.Remove(Text(ended, "id")), itemTurn)) effects.Add(new Effect(Kind.Durable, line));
                    // A conversation is called by its name, and until it has one by what was first said in it.
                    if (!_titled && Text(ended, "type") == "userMessage" && FirstText(ended) is { Length: > 0 } first) { _titled = true; Title(Short(first), record, effects); }
                }
                break;
            case "turn/completed":
                string status = Get(p, "turn", out var turn) ? Text(turn, "status") : "";
                string why = turn.ValueKind == JsonValueKind.Object && Get(turn, "error", out var error) ? Text(error, "message") : "";
                _turn = "";
                _turnStarting = false;
                foreach (string key in _open.Keys.ToList()) effects.Add(Durable(new { type = "control_cancel_request", request_id = key }));
                _open.Clear();
                if (status == "interrupted") effects.Add(Durable(new { type = "user", message = new { role = "user", content = "[Request interrupted by user]" }, parent_tool_use_id = (string?)null }));
                effects.Add(Durable(new { type = "result", subtype = status == "failed" ? "error" : status == "interrupted" ? "error_during_execution" : "success", is_error = status == "failed", result = why }));
                record.LastEvent = "Stop";
                Status(record, "idle", now);
                Flush(effects);
                break;
            case "serverRequest/resolved":
                // Settled without a viewer's answer (the turn was stopped, or another client answered).
                string settled = RequestPrefix + (Get(p, "requestId", out var rid) ? rid.GetRawText().Trim('"') : "");
                if (_open.Remove(settled))
                {
                    effects.Add(Durable(new { type = "control_cancel_request", request_id = settled }));
                    if (_open.Count == 0 && _turn.Length > 0) Status(record, "busy", now);
                }
                break;
            case "thread/name/updated":
                if (Text(p, "threadName") is { Length: > 0 } named) { _titled = true; Title(named, record, effects); }
                break;
            case "thread/goal/updated":
                if (Get(p, "goal", out var updatedGoal)) SetGoal(ParseGoal(updatedGoal), effects);
                break;
            case "thread/goal/cleared":
                SetGoal(null, effects);
                break;
            case "turn/plan/updated":
                EmitPlanSteps(p, effects);
                break;
            case "thread/compacted":
                effects.Add(Durable(new { type = "system", subtype = "compact_boundary" }));
                break;
            case "skills/changed":
                effects.Add(Call("skills/list", new { cwds = new[] { _cwd }, forceReload = true }, new Pending("skills")));
                break;
            case "mcpServer/startupStatus/updated":
            {
                string srv = Text(p, "name"), st = Text(p, "status");
                string err = Text(p, "error") is { Length: > 0 } e1 ? e1 : Text(p, "failureReason");
                if (srv.Length > 0 && st is "failed" or "errored" && err.Length > 0)
                    effects.Add(Durable(new { type = "host", subtype = "stderr", text = $"MCP server {srv} failed: {err}" }));
                break;
            }
            case "item/autoApprovalReview/started":
            {
                string targetId = Text(p, "targetItemId");
                if (targetId.Length > 0)
                    effects.Add(Live(new { type = "system", subtype = "tool_progress", tool_use_id = targetId, message = "Guardian reviewing…" }));
                break;
            }
            case "item/autoApprovalReview/completed":
            {
                string targetId = Text(p, "targetItemId"), reviewId = Text(p, "reviewId");
                string reviewStatus = Get(p, "review", out var rev) ? Text(rev, "status") : "";
                string risk = rev.ValueKind == JsonValueKind.Object ? Text(rev, "riskLevel") : "";
                string rationale = rev.ValueKind == JsonValueKind.Object ? Text(rev, "rationale") : "";
                if (reviewStatus == "approved" && targetId.Length > 0)
                    effects.Add(Live(new { type = "system", subtype = "tool_progress", tool_use_id = targetId, message = "Guardian approved" }));
                else if (reviewStatus is "denied" or "aborted" && targetId.Length > 0)
                    effects.Add(Durable(new { type = "system", subtype = "guardian_denied", tool_use_id = targetId, review_id = reviewId, status = reviewStatus, risk_level = risk, rationale }));
                break;
            }
            case "thread/queue/changed":
            {
                int count = 0;
                foreach (string prop in new[] { "queuedSubmissions", "items", "queue" })
                    if (Get(p, prop, out var arr) && arr.ValueKind == JsonValueKind.Array) { count = arr.GetArrayLength(); break; }
                _queueFrame = count > 0 ? JsonSerializer.Serialize(new { type = "queue", count }) : "";
                effects.Add(Frame(_queueFrame.Length > 0 ? _queueFrame : JsonSerializer.Serialize(new { type = "queue", count = 0 })));
                break;
            }
            case "error":
                if (Get(p, "error", out var failed)) effects.Add(Durable(new { type = "system", subtype = "api_error", error = new { message = Text(failed, "message") } }));
                break;
        }
        return effects;
    }

    /// <summary>What was first said, as short as a tab's name.</summary>
    static string Short(string text)
    {
        string line = ChatSessions.OneLine(text);
        return line.Length > 60 ? line[..59].TrimEnd() + "…" : line;
    }

    void Title(string title, HostRecord record, List<Effect> effects)
    {
        if (title.Length == 0 || record.Title == title) return;
        record.Title = title;
        effects.Add(Frame(JsonSerializer.Serialize(new { type = "title", title })));
    }

    void SetGoal(GoalState? goal, List<Effect> effects)
    {
        _goal = goal;
        _goalFrame = goal == null
            ? JsonSerializer.Serialize(new { type = "goal", goal = (object?)null })
            : JsonSerializer.Serialize(new
            {
                type = "goal",
                goal = new
                {
                    objective = goal.Objective,
                    status = goal.Status,
                    tokenBudget = goal.TokenBudget,
                    tokensUsed = goal.TokensUsed,
                    timeUsedSeconds = goal.TimeUsedSeconds,
                    createdAt = goal.CreatedAt,
                    updatedAt = goal.UpdatedAt,
                },
            });
        effects.Add(Frame(_goalFrame));
    }

    static GoalState? ParseGoal(JsonElement el)
    {
        if (el.ValueKind != JsonValueKind.Object) return null;
        string objective = Text(el, "objective");
        string status = Text(el, "status");
        if (objective.Length == 0 && status.Length == 0) return null;
        long? tokenBudget = Get(el, "tokenBudget", out var tb) && tb.ValueKind == JsonValueKind.Number && tb.TryGetInt64(out long b) ? b : null;
        long tokensUsed = Get(el, "tokensUsed", out var tu) && tu.ValueKind == JsonValueKind.Number && tu.TryGetInt64(out long u) ? u : 0;
        long timeUsedSeconds = Get(el, "timeUsedSeconds", out var ts) && ts.ValueKind == JsonValueKind.Number && ts.TryGetInt64(out long s) ? s : 0;
        long createdAt = Get(el, "createdAt", out var ca) && ca.ValueKind == JsonValueKind.Number && ca.TryGetInt64(out long c) ? c : 0;
        long updatedAt = Get(el, "updatedAt", out var ua) && ua.ValueKind == JsonValueKind.Number && ua.TryGetInt64(out long up) ? up : 0;
        return new GoalState(objective, status, tokenBudget, tokensUsed, timeUsedSeconds, createdAt, updatedAt);
    }

    static void EmitPlanSteps(JsonElement p, List<Effect> effects)
    {
        string explanation = Text(p, "explanation");
        var steps = new List<object>();
        if (Get(p, "plan", out var plan) && plan.ValueKind == JsonValueKind.Array)
        {
            foreach (var entry in plan.EnumerateArray())
            {
                string title = Text(entry, "step");
                if (title.Length == 0) continue;
                string status = Text(entry, "status") switch
                {
                    "inProgress" or "in_progress" => "in_progress",
                    "completed" or "done" => "done",
                    "failed" => "failed",
                    "skipped" => "skipped",
                    _ => "pending",
                };
                steps.Add(new { title, status });
            }
        }
        effects.Add(Durable(new { type = "system", subtype = "plan_steps", explanation, steps }));
    }

    void UpdateUsage(JsonElement tokenUsage, HostRecord record, List<Effect> effects)
    {
        if (tokenUsage.ValueKind != JsonValueKind.Object) return;
        JsonElement last = Get(tokenUsage, "last", out var l) && l.ValueKind == JsonValueKind.Object ? l : default;
        JsonElement total = Get(tokenUsage, "total", out var t) && t.ValueKind == JsonValueKind.Object ? t : default;
        long input = Num(last, "inputTokens");
        long cached = Num(last, "cachedInputTokens");
        long output = Num(last, "outputTokens");
        long reasoning = Num(last, "reasoningOutputTokens");
        long lastTotal = Num(last, "totalTokens");
        long threadTotal = Num(total, "totalTokens");
        long ctx = input > 0 ? input : lastTotal;
        long window = Num(tokenUsage, "modelContextWindow");
        if (ctx > 0) record.ContextTokens = ctx;
        if (window > 0) record.ContextWindow = window;
        long effectiveWindow = window > 0 ? window : record.ContextWindow;
        if (ctx <= 0 && effectiveWindow <= 0 && threadTotal <= 0) return;
        _usageFrame = JsonSerializer.Serialize(new
        {
            type = "usage",
            contextTokens = ctx > 0 ? ctx : record.ContextTokens,
            contextWindow = effectiveWindow,
            totalTokens = threadTotal > 0 ? threadTotal : lastTotal,
            inputTokens = input,
            cachedInputTokens = cached,
            outputTokens = output,
            reasoningOutputTokens = reasoning,
        });
        effects.Add(Frame(_usageFrame));
    }

    void SetRateLimits(JsonElement rl, List<Effect> effects)
    {
        if (rl.ValueKind != JsonValueKind.Object) return;
        static object? Window(JsonElement parent, string name)
        {
            if (!Get(parent, name, out var w) || w.ValueKind != JsonValueKind.Object) return null;
            double? used = Get(w, "usedPercent", out var up) && up.ValueKind == JsonValueKind.Number && up.TryGetDouble(out double d) ? d : null;
            long? mins = Get(w, "windowDurationMins", out var wd) && wd.ValueKind == JsonValueKind.Number && wd.TryGetInt64(out long m) ? m : null;
            long? resets = Get(w, "resetsAt", out var ra) && ra.ValueKind == JsonValueKind.Number && ra.TryGetInt64(out long r) ? r : null;
            if (used == null && mins == null && resets == null) return null;
            return new { usedPercent = used ?? 0, windowDurationMins = mins ?? 0, resetsAt = resets ?? 0 };
        }
        var primary = Window(rl, "primary");
        var secondary = Window(rl, "secondary");
        object? credits = null;
        if (Get(rl, "credits", out var c) && c.ValueKind == JsonValueKind.Object)
        {
            bool has = Get(c, "hasCredits", out var hc) && hc.ValueKind == JsonValueKind.True;
            bool unlimited = Get(c, "unlimited", out var un) && un.ValueKind == JsonValueKind.True;
            string balance = Text(c, "balance");
            credits = new { hasCredits = has, unlimited, balance };
        }
        if (primary == null && secondary == null && credits == null) return;
        _rateLimitsFrame = JsonSerializer.Serialize(new
        {
            type = "rate_limits",
            limitId = Text(rl, "limitId"),
            limitName = Text(rl, "limitName"),
            primary,
            secondary,
            credits,
        });
        effects.Add(Frame(_rateLimitsFrame));
    }

    static long Num(JsonElement e, string name) =>
        Get(e, name, out var v) && v.ValueKind == JsonValueKind.Number && v.TryGetInt64(out long n) ? n : 0;

    /// <summary>Messages typed while there was no turn to add them to: the first starts one, and the rest wait for its id.</summary>
    void Flush(List<Effect> effects)
    {
        if (_thread.Length == 0 || _turnStarting || _waiting.Count == 0) return;
        if (_turn.Length > 0) { foreach (var input in _waiting) effects.Add(Steer(input)); _waiting.Clear(); return; }
        effects.Add(StartTurn(_waiting[0]));
        _waiting.RemoveAt(0);
    }

    /// <summary>The app server asks something of its client. Approvals and MCP elicitations go to viewers; anything else is declined, because an unanswered request holds the turn for good.</summary>
    void Asked(JsonElement id, string method, JsonElement p, HostRecord record, DateTime now, List<Effect> effects)
    {
        if (method == "mcpServer/elicitation/request")
        {
            Elicited(id, p, record, now, effects);
            return;
        }
        bool file = method == "item/fileChange/requestApproval";
        if (!file && method != "item/commandExecution/requestApproval")
        {
            effects.Add(new Effect(Kind.ToCli, JsonSerializer.SerializeToUtf8Bytes(new { id, error = new { code = -32601, message = $"Session Deck does not handle {method}" } })));
            return;
        }
        string key = RequestPrefix + id.GetRawText().Trim('"');
        string item = Text(p, "itemId"), command = Command(p);
        _open[key] = (id.Clone(), file, false);
        // What "always" means is Codex's own: the same command again, or any file change, for the rest of the session.
        object remember = file
            ? new[] { (object)new { type = "setMode", mode = "acceptEdits", destination = "session" } }
            : new[] { (object)new { type = "addRules", rules = new[] { new { toolName = "Shell", ruleContent = command } }, behavior = "allow", destination = "session" } };
        effects.Add(Durable(new
        {
            type = "control_request", request_id = key,
            request = new { subtype = "can_use_tool", tool_name = file ? "Edit" : "Shell", tool_use_id = item, description = Text(p, "reason"), input = file ? (object)new { } : new { command }, permission_suggestions = remember },
        }));
        record.LastTool = file ? "Edit" : "Shell";
        record.LastEvent = "PermissionRequest";
        Status(record, "waiting", now);
    }

    void Elicited(JsonElement id, JsonElement p, HostRecord record, DateTime now, List<Effect> effects)
    {
        string key = RequestPrefix + "e-" + id.GetRawText().Trim('"');
        string server = Text(p, "serverName");
        string message = Text(p, "message");
        string url = Text(p, "url");
        var questions = new List<object>();
        if (Get(p, "requestedSchema", out var schema) && schema.ValueKind == JsonValueKind.Object && Get(schema, "properties", out var props) && props.ValueKind == JsonValueKind.Object)
        {
            foreach (var prop in props.EnumerateObject())
            {
                if (prop.Value.ValueKind != JsonValueKind.Object) continue;
                string label = Text(prop.Value, "title") is { Length: > 0 } t ? t : Text(prop.Value, "description") is { Length: > 0 } d ? d : prop.Name;
                var options = new List<object>();
                if (Get(prop.Value, "enum", out var en) && en.ValueKind == JsonValueKind.Array)
                    foreach (var v in en.EnumerateArray())
                        if (v.ValueKind == JsonValueKind.String && v.GetString() is { Length: > 0 } s) options.Add(new { id = s, label = s });
                if (options.Count == 0 && Text(prop.Value, "type") == "boolean")
                {
                    options.Add(new { id = "true", label = "Yes" });
                    options.Add(new { id = "false", label = "No" });
                }
                questions.Add(new { key = prop.Name, header = server.Length > 0 ? $"MCP: {server}" : "MCP", question = label, options, multiSelect = false });
            }
        }
        if (questions.Count == 0)
        {
            string prompt = message.Length > 0 ? message : $"MCP server {server} requests confirmation.";
            if (url.Length > 0) prompt += $"\n{url}";
            questions.Add(new { key = "confirm", header = server.Length > 0 ? $"MCP: {server}" : "MCP", question = prompt, options = new[] { new { id = "accept", label = "Accept" } }, multiSelect = false });
        }
        _open[key] = (id.Clone(), false, true);
        var input = new { questions };
        effects.Add(Durable(new
        {
            type = "control_request",
            request_id = key,
            request = new { subtype = "can_use_tool", tool_name = "AskUserQuestion", tool_use_id = key, description = message, input, permission_suggestions = Array.Empty<object>() },
        }));
        record.LastTool = "AskUserQuestion";
        record.LastEvent = "PermissionRequest";
        Status(record, "waiting", now);
    }

    static Dictionary<string, object?> ExtractElicitContent(JsonElement answer)
    {
        var content = new Dictionary<string, object?>(StringComparer.Ordinal);
        if (answer.ValueKind != JsonValueKind.Object) return content;
        if (Get(answer, "content", out var direct) && direct.ValueKind == JsonValueKind.Object)
        {
            foreach (var prop in direct.EnumerateObject()) content[prop.Name] = prop.Value.Clone();
            return content;
        }
        if (Get(answer, "updatedInput", out var updated) && updated.ValueKind == JsonValueKind.Object)
        {
            if (Get(updated, "elicit", out var elicit) && elicit.ValueKind == JsonValueKind.Object)
            {
                foreach (var prop in elicit.EnumerateObject()) content[prop.Name] = prop.Value.Clone();
                return content;
            }
            if (Get(updated, "answers", out var answers) && answers.ValueKind == JsonValueKind.Object)
                foreach (var prop in answers.EnumerateObject()) content[prop.Name] = prop.Value.Clone();
        }
        return content;
    }

    void Answered(Pending pending, JsonElement msg, HostRecord record, DateTime now, List<Effect> effects)
    {
        bool ok = Get(msg, "result", out var result) && result.ValueKind == JsonValueKind.Object;
        string why = Get(msg, "error", out var error) ? Text(error, "message") : "";
        switch (pending.What)
        {
            case "initialize":
                effects.Add(Notify("initialized"));
                effects.Add(Call("model/list", new { }, new Pending("models")));
                effects.Add(OpenThread());
                break;
            case "models":
                if (ok) { LoadModels(result); _catalog = BuildCatalog(); effects.Add(Frame(_catalog)); }
                break;
            case "skills":
                if (ok) { LoadSkills(result); _catalog = BuildCatalog(); effects.Add(Frame(_catalog)); }
                break;
            case "skills_reload":
                if (!ok)
                {
                    effects.Add(new Effect(Kind.Reply, ChatSessions.NoCommandsFrame(pending.Request, why.Length > 0 ? why : "Codex did not reload skills."), pending.Tag));
                    break;
                }
                LoadSkills(result);
                _catalog = BuildCatalog();
                effects.Add(Frame(_catalog));
                {
                    var before = pending.Before ?? new Dictionary<string, string>(StringComparer.Ordinal);
                    effects.Add(new Effect(Kind.Reply, ChatSessions.CommandsFrame(pending.Request, _skills.Count,
                        _skills.Keys.Where(k => !before.ContainsKey(k)).OrderBy(k => k, StringComparer.Ordinal),
                        before.Keys.Where(k => !_skills.ContainsKey(k)).OrderBy(k => k, StringComparer.Ordinal),
                        _skills.Where(kv => before.TryGetValue(kv.Key, out var prev) && prev != kv.Value).Select(kv => kv.Key).OrderBy(k => k, StringComparer.Ordinal)), pending.Tag));
                }
                break;
            case "compact":
                if (!ok)
                {
                    effects.Add(Durable(new { type = "host", subtype = "stderr", text = "Codex could not compact the conversation" + (why.Length > 0 ? ": " + why : ".") }));
                    Status(record, "idle", now);
                }
                break;
            case "review":
                if (ok && Get(result, "turn", out var revTurn)) _turn = Text(revTurn, "id");
                _turnStarting = false;
                if (!ok)
                {
                    effects.Add(Durable(new { type = "result", subtype = "error", is_error = true, result = why.Length > 0 ? why : "Codex did not start the review" }));
                    record.LastEvent = "Stop";
                    Status(record, "idle", now);
                }
                break;
            case "guardian_approve":
                if (ok)
                {
                    effects.Add(Durable(new { type = "system", subtype = "guardian_approved", review_id = pending.Name }));
                    if (pending.ViewerId.Length > 0)
                        effects.Add(Live(new { type = "control_response", response = new { subtype = "success", request_id = pending.ViewerId, response = new { } } }));
                }
                else if (pending.ViewerId.Length > 0)
                    effects.Add(Live(new { type = "control_response", response = new { subtype = "error", request_id = pending.ViewerId, error = why.Length > 0 ? why : "Codex did not approve the Guardian-denied action." } }));
                break;
            case "rate_limits":
                if (ok && Get(result, "rateLimits", out var rl)) SetRateLimits(rl, effects);
                break;
            case "mcp_reload":
                if (!ok)
                {
                    effects.Add(new Effect(Kind.Reply, Encoding.UTF8.GetBytes(JsonSerializer.Serialize(new { type = "mcp", request = pending.Request, ok = false, error = why.Length > 0 ? why : "Codex did not reload MCP servers." })), pending.Tag));
                    break;
                }
                effects.Add(Call("mcpServerStatus/list", new { }, new Pending("mcp_status", pending.Request, pending.Tag)));
                break;
            case "mcp_status":
                if (!ok)
                {
                    effects.Add(new Effect(Kind.Reply, Encoding.UTF8.GetBytes(JsonSerializer.Serialize(new { type = "mcp", request = pending.Request, ok = false, error = why.Length > 0 ? why : "Codex did not list MCP servers." })), pending.Tag));
                    break;
                }
                effects.Add(new Effect(Kind.Reply, CodexMcpFrame(pending.Request, result), pending.Tag));
                break;
            case "revert":
                if (!ok)
                {
                    effects.Add(new Effect(Kind.Reply, Encoding.UTF8.GetBytes(JsonSerializer.Serialize(new { type = "rewound", request = pending.Request, ok = false, dryRun = false, error = why.Length > 0 ? why : "Codex did not rewind that turn." })), pending.Tag));
                    break;
                }
                _toolsShown.Clear();
                _pageBefore.Clear();
                effects.Add(new Effect(Kind.Reply, Encoding.UTF8.GetBytes(JsonSerializer.Serialize(new { type = "rewound", request = pending.Request, ok = true, dryRun = false, canRewind = true })), pending.Tag));
                effects.Add(Turns(null, new Pending("seed", Session: record.Title + "\n" + record.TranscriptPath)));
                break;
            case "thread":
            case "switch":
            case "fork":
                if (!ok)
                {
                    if (pending.What == "fork") { effects.Add(new Effect(Kind.Reply, Encoding.UTF8.GetBytes(JsonSerializer.Serialize(new { type = "forked", request = pending.Request, ok = false, error = why.Length > 0 ? why : "Could not fork that conversation." })), pending.Tag)); break; }
                    if (pending.What == "switch") { effects.Add(new Effect(Kind.Reply, ChatSessions.RefusedFrame(pending.Request, "Could not resume that conversation" + (why.Length > 0 ? ": " + why : ".")), pending.Tag)); break; }
                    // The conversation this session was started on is gone: a new one, and a line that says so.
                    if (_resume.Length == 0) { effects.Add(Durable(new { type = "host", subtype = "stderr", text = "Codex could not start a conversation" + (why.Length > 0 ? ": " + why : ".") })); break; }
                    effects.Add(Durable(new { type = "host", subtype = "stderr", text = "Could not resume that conversation" + (why.Length > 0 ? ": " + why : ".") + " A new one was started." }));
                    _resume = "";
                    effects.Add(OpenThread());
                    break;
                }
                if (!Get(result, "thread", out var thread)) break;
                bool resumed = pending.Session.Length > 0;
                _thread = Text(thread, "id");
                if (pending.What == "fork")
                    effects.Add(new Effect(Kind.Reply, Encoding.UTF8.GetBytes(JsonSerializer.Serialize(new { type = "forked", request = pending.Request, ok = true, session = _thread })), pending.Tag));
                _turn = "";
                _toolsShown.Clear();
                _pageBefore.Clear();
                if (_goal != null || _goalFrame.Length > 0) SetGoal(null, effects);
                if (_usageFrame.Length > 0) { _usageFrame = ""; effects.Add(Frame(JsonSerializer.Serialize(new { type = "usage", contextTokens = 0, contextWindow = 0 }))); }
                if (_diffFrame.Length > 0) { _diffFrame = ""; effects.Add(Frame(JsonSerializer.Serialize(new { type = "turn_diff", diff = "" }))); }
                if (_queueFrame.Length > 0) { _queueFrame = ""; effects.Add(Frame(JsonSerializer.Serialize(new { type = "queue", count = 0 }))); }
                // A session keeps the model and effort someone picked; otherwise it runs on what the conversation was on.
                if (_model.Length == 0 || pending.What == "switch") _model = Text(result, "model") is { Length: > 0 } m ? m : _model;
                if (_effort.Length == 0 || pending.What == "switch") _effort = Text(result, "reasoningEffort") is { Length: > 0 } e ? e : _effort;
                string name = Text(thread, "name");
                _titled = name.Length > 0;
                string title = _titled ? name : Short(Text(thread, "preview"));
                _titled |= title.Length > 0;
                record.Model = _model;
                record.Effort = _effort;
                record.PermissionMode = _mode;
                effects.Add(Frame(SettingsFrame()));
                effects.Add(Call("thread/goal/get", new { threadId = _thread }, new Pending("goal")));
                if (_rateLimitsFrame.Length == 0) effects.Add(Call("account/rateLimits/read", new { }, new Pending("rate_limits")));
                if (!_skillsRequested) { _skillsRequested = true; effects.Add(Call("skills/list", new { cwds = new[] { _cwd }, forceReload = false }, new Pending("skills"))); }
                if (resumed) effects.Add(Turns(null, new Pending("seed", pending.Request, pending.Tag, Session: title + "\n" + Text(thread, "path"))));
                else
                {
                    record.SessionId = _thread;
                    record.TranscriptPath = Text(thread, "path");
                    if (_thread.Length > 0 && _initialTitle.Length > 0)
                    {
                        string initial = _initialTitle;
                        _initialTitle = "";
                        _titled = true;
                        Title(initial, record, effects);
                        effects.Add(Call("thread/name/set", new { threadId = _thread, name = initial }, new Pending("initial_name", Session: _thread, Name: initial)));
                    }
                    Flush(effects);
                }
                break;
            case "seed":
            {
                string[] named = pending.Session.Split('\n', 2);
                string? next = null;
                var lines = ok ? Chronological(result, out next) : new List<byte[]>();
                bool earlier = next != null;
                int size = lines.Sum(l => l.Length + 1), drop = 0;
                while (drop < lines.Count - 1 && size > _budget) size -= lines[drop++].Length + 1;
                if (drop > 0) { lines.RemoveRange(0, drop); earlier = true; }
                else if (FirstUuid(lines) is { Length: > 0 } first) _pageBefore[first] = next;
                record.SessionId = _thread;
                record.TranscriptPath = named.Length > 1 ? named[1] : "";
                record.Title = named[0];
                record.LastTool = "";
                record.LastEvent = "";
                Status(record, "idle", now);
                effects.Add(new Effect(Kind.Reset, Array.Empty<byte>(), Seed: new Seed(_thread, named[0], record.TranscriptPath, lines, earlier)));
                Flush(effects);
                break;
            }
            case "history":
            case "walk":
            {
                if (!ok) { effects.Add(new Effect(Kind.Reply, HistoryFrame(new List<byte[]>(), false, pending.Request), pending.Tag)); break; }
                var lines = Chronological(result, out string? next, pending.What == "walk" ? pending.Uuid : null, out bool found);
                // Not on this page: the message is further back, or (at the last page) nowhere.
                if (pending.What == "walk" && !found)
                {
                    if (next != null) effects.Add(Turns(next, pending));
                    else effects.Add(new Effect(Kind.Reply, HistoryFrame(new List<byte[]>(), false, pending.Request), pending.Tag));
                    break;
                }
                // The message opened its page: what comes before it is the next page, whole.
                if (lines.Count == 0 && next != null) { effects.Add(Turns(next, new Pending("history", pending.Request, pending.Tag))); break; }
                if (FirstUuid(lines) is { Length: > 0 } first) _pageBefore[first] = next;
                effects.Add(new Effect(Kind.Reply, HistoryFrame(lines, next != null, pending.Request), pending.Tag));
                break;
            }
            case "sessions":
            {
                var entries = new List<ChatSessions.Entry>();
                if (ok && Get(result, "data", out var data) && data.ValueKind == JsonValueKind.Array)
                    foreach (var t in data.EnumerateArray())
                    {
                        string tid = Text(t, "id");
                        if (tid.Length == 0 || string.Equals(tid, _thread, StringComparison.OrdinalIgnoreCase)) continue;
                        string label = Text(t, "name") is { Length: > 0 } given ? given : ChatSessions.OneLine(Text(t, "preview"));
                        long at = Get(t, "updatedAt", out var u) && u.TryGetInt64(out long seconds) ? seconds * 1000 : 0;
                        if (label.Length > 0) entries.Add(new ChatSessions.Entry(tid, label, at, false));
                    }
                effects.Add(new Effect(Kind.Reply, ChatSessions.ListFrame(pending.Request, _thread, entries), pending.Tag));
                break;
            }
            case "rename":
                if (!ok)
                {
                    effects.Add(new Effect(Kind.Reply, ChatSessions.NotRenamedFrame(pending.Request, why.Length > 0 ? why : "Codex did not rename the conversation."), pending.Tag));
                    break;
                }
                // The thread may have been left meanwhile: the name is the one it was given for.
                if (pending.Session == _thread) { _titled = true; Title(pending.Name, record, effects); }
                effects.Add(new Effect(Kind.Reply, ChatSessions.RenamedFrame(pending.Request, pending.Name), pending.Tag));
                break;
            case "initial_name":
                break;
            case "goal":
                if (ok)
                {
                    var parsed = Get(result, "goal", out var g) ? ParseGoal(g) : null;
                    if (parsed != null || _goal != null) SetGoal(parsed, effects);
                }
                break;
            case "goal_set":
                if (ok)
                {
                    if (Get(result, "goal", out var g) && ParseGoal(g) is { } parsed) SetGoal(parsed, effects);
                    if (pending.ViewerId.Length > 0)
                        effects.Add(Live(new { type = "control_response", response = new { subtype = "success", request_id = pending.ViewerId, response = new { } } }));
                }
                else if (pending.ViewerId.Length > 0)
                    effects.Add(Live(new { type = "control_response", response = new { subtype = "error", request_id = pending.ViewerId, error = why.Length > 0 ? why : "Codex did not update the goal." } }));
                break;
            case "goal_clear":
                if (ok)
                {
                    SetGoal(null, effects);
                    if (pending.ViewerId.Length > 0)
                        effects.Add(Live(new { type = "control_response", response = new { subtype = "success", request_id = pending.ViewerId, response = new { } } }));
                }
                else if (pending.ViewerId.Length > 0)
                    effects.Add(Live(new { type = "control_response", response = new { subtype = "error", request_id = pending.ViewerId, error = why.Length > 0 ? why : "Codex did not clear the goal." } }));
                break;
            case "turn":
                if (ok && Get(result, "turn", out var turn)) _turn = Text(turn, "id");
                _turnStarting = false;
                if (!ok)
                {
                    effects.Add(Durable(new { type = "result", subtype = "error", is_error = true, result = why.Length > 0 ? why : "Codex did not start the turn" }));
                    record.LastEvent = "Stop";
                    Status(record, "idle", now);
                }
                Flush(effects);
                break;
            case "steer":
                // The turn ended before the message reached it: it starts the next one.
                if (!ok && Get(msg, "error", out _)) effects.Add(Durable(new { type = "host", subtype = "stderr", text = "That message did not reach the running turn" + (why.Length > 0 ? ": " + why : ".") }));
                break;
        }
    }

    void LoadModels(JsonElement models)
    {
        _models.Clear();
        if (Get(models, "data", out var data) && data.ValueKind == JsonValueKind.Array)
            foreach (var m in data.EnumerateArray())
            {
                if (Text(m, "id").Length == 0 || (Get(m, "hidden", out var hidden) && hidden.ValueKind == JsonValueKind.True)) continue;
                var efforts = new List<string>();
                if (Get(m, "supportedReasoningEfforts", out var levels) && levels.ValueKind == JsonValueKind.Array)
                    foreach (var level in levels.EnumerateArray())
                        if (Text(level, "reasoningEffort") is { Length: > 0 } effort) efforts.Add(effort);
                _models.Add(new { value = Text(m, "id"), resolved = Text(m, "model"), name = Text(m, "displayName"), description = Text(m, "description"), efforts });
            }
    }

    void LoadSkills(JsonElement skillsResult)
    {
        _skills.Clear();
        if (!Get(skillsResult, "data", out var data) || data.ValueKind != JsonValueKind.Array) return;
        foreach (var entry in data.EnumerateArray())
        {
            if (!Get(entry, "skills", out var skills) || skills.ValueKind != JsonValueKind.Array) continue;
            foreach (var s in skills.EnumerateArray())
            {
                if (Get(s, "enabled", out var en) && en.ValueKind == JsonValueKind.False) continue;
                string name = Text(s, "name");
                if (name.Length == 0) continue;
                string desc = Text(s, "shortDescription") is { Length: > 0 } sd ? sd : Text(s, "description");
                _skills[name] = desc;
            }
        }
    }

    string BuildCatalog()
    {
        var commands = new List<object>
        {
            new { name = "review", description = "Review uncommitted changes, a base branch, or a commit", argumentHint = "[base <branch> | commit <sha> | <instructions>]" },
            new { name = "compact", description = "Compact conversation history to free context", argumentHint = "" },
        };
        foreach (var kv in _skills.OrderBy(kv => kv.Key, StringComparer.Ordinal))
            if (kv.Key is not ("review" or "compact"))
                commands.Add(new { name = kv.Key, description = kv.Value, argumentHint = "" });
        return JsonSerializer.Serialize(new
        {
            type = "catalog", agent = "Codex", models = _models, commands, reload = true, mcp = true, fork = true, rewind = true,
            modes = new[] { new[] { Ask, "Ask before acting", "Ask" }, new[] { Full, "Full access", "Full" }, new[] { Plan, "Plan mode", "Plan" } },
        });
    }

    static byte[] CodexMcpFrame(string request, JsonElement result)
    {
        var servers = new List<object>();
        if (Get(result, "data", out var data) && data.ValueKind == JsonValueKind.Array)
            foreach (var s in data.EnumerateArray())
            {
                string name = Text(s, "name");
                if (name.Length == 0) continue;
                string auth = Text(s, "authStatus");
                bool needsAuth = string.Equals(auth, "notLoggedIn", StringComparison.OrdinalIgnoreCase) || string.Equals(auth, "expired", StringComparison.OrdinalIgnoreCase);
                var tools = new List<object>();
                if (Get(s, "tools", out var ts))
                {
                    if (ts.ValueKind == JsonValueKind.Object)
                        foreach (var prop in ts.EnumerateObject())
                            tools.Add(new { name = prop.Name, description = prop.Value.ValueKind == JsonValueKind.Object ? Text(prop.Value, "description") : "" });
                    else if (ts.ValueKind == JsonValueKind.Array)
                        foreach (var t in ts.EnumerateArray())
                            if (Text(t, "name") is { Length: > 0 } tn) tools.Add(new { name = tn, description = Text(t, "description") });
                }
                servers.Add(new
                {
                    name,
                    scope = "codex",
                    transport = "mcp",
                    url = "",
                    command = "",
                    disabled = false,
                    needsAuth,
                    connected = !needsAuth,
                    status = auth.Length > 0 ? auth : "connected",
                    error = "",
                    editable = false,
                    canToggle = false,
                    canReconnect = false,
                    tools,
                });
            }
        return Encoding.UTF8.GetBytes(JsonSerializer.Serialize(new
        {
            type = "mcp",
            request,
            ok = true,
            agent = "Codex",
            live = true,
            canToggle = false,
            canReconnect = true,
            servers,
        }));
    }

    // ---- items as lines ----

    void ItemStarted(JsonElement item, HostRecord record, List<Effect> effects)
    {
        string type = Text(item, "type");
        if (type is "agentMessage" or "reasoning")
        {
            effects.Add(Live(new { type = "stream_event", @event = new { type = "content_block_start", content_block = new { type = type == "reasoning" ? "thinking" : "text" } }, parent_tool_use_id = (string?)null }));
            return;
        }
        if (type is "userMessage" or "hookPrompt" or "functionCallOutput" or "plan" or "contextCompaction" or "enteredReviewMode" or "exitedReviewMode") return;
        if (ToolCall(item, history: false) is not { } call) return;
        _toolsShown.Add(Text(item, "id"));
        record.LastTool = ToolName(item);
        effects.Add(new Effect(Kind.Durable, call));
    }

    /// <summary>
    /// A finished item as the lines a viewer reads: a message, or a tool call and its result.
    /// <paramref name="callShown"/> says the call was already sent when the item began.
    /// </summary>
    internal static List<byte[]> Lines(JsonElement item, bool history, bool callShown = false, string turnId = "")
    {
        var lines = new List<byte[]>();
        string id = Text(item, "id");
        switch (Text(item, "type"))
        {
            case "userMessage":
            {
                var u = new Dictionary<string, object?> { ["type"] = "user", ["uuid"] = id, ["isReplay"] = true, ["message"] = new { role = "user", content = UserContent(item) }, ["parent_tool_use_id"] = null };
                if (turnId.Length > 0) u["turn_id"] = turnId;
                lines.Add(Line(u, history));
                break;
            }
            case "agentMessage":
                if (Text(item, "text").Length > 0 || !history)
                    lines.Add(Assistant(id, new { type = "text", text = Text(item, "text") }, history));
                break;
            case "plan":
                if (Text(item, "text") is { Length: > 0 } plan) lines.Add(Assistant(id, new { type = "text", text = plan }, history));
                break;
            case "reasoning":
                string thought = string.Join("\n\n", Strings(item, "summary").Concat(Strings(item, "content")).Where(s => s.Length > 0));
                if (thought.Length > 0 || !history) lines.Add(Assistant(id, new { type = "thinking", thinking = thought }, history));
                break;
            case "hookPrompt":
            case "functionCallOutput":
                break;
            case "contextCompaction":
                lines.Add(Line(new Dictionary<string, object?> { ["type"] = "system", ["subtype"] = "compact_boundary" }, history));
                break;
            case "enteredReviewMode":
                lines.Add(Line(new Dictionary<string, object?> { ["type"] = "host", ["subtype"] = "note", ["text"] = Text(item, "review") is { Length: > 0 } r ? "Started review: " + r : "Started review" }, history));
                break;
            case "exitedReviewMode":
                lines.Add(Line(new Dictionary<string, object?> { ["type"] = "host", ["subtype"] = "note", ["text"] = "Finished review" }, history));
                break;
            default:
                if (!callShown && ToolCall(item, history) is { } call) lines.Add(call);
                if (ToolResult(item, history) is { } result) lines.Add(result);
                break;
        }
        // Codex records when each item started and completed, and says so again when the turns are read back.
        if (When(item) is { } at)
            for (int i = 0; i < lines.Count; i++) lines[i] = ChatLines.Stamped(lines[i], at);
        return lines;
    }

    /// <summary>When an item was said: when it completed, or when it started if it has not; null when Codex recorded neither.</summary>
    internal static DateTimeOffset? When(JsonElement item)
    {
        foreach (string name in new[] { "completedAtMs", "startedAtMs" })
            if (item.ValueKind == JsonValueKind.Object && item.TryGetProperty(name, out var v) && v.ValueKind == JsonValueKind.Number && v.TryGetInt64(out long ms) && ms > 0)
                try { return DateTimeOffset.FromUnixTimeMilliseconds(ms); } catch (ArgumentOutOfRangeException) { }
        return null;
    }

    static byte[] Assistant(string id, object block, bool history) =>
        Line(new Dictionary<string, object?> { ["type"] = "assistant", ["uuid"] = id, ["message"] = new { role = "assistant", content = new[] { block } }, ["parent_tool_use_id"] = null }, history);

    static byte[] Line(Dictionary<string, object?> line, bool history)
    {
        if (history) line["history"] = true;
        return JsonSerializer.SerializeToUtf8Bytes(line);
    }

    static string ToolName(JsonElement item) => Text(item, "type") switch
    {
        "commandExecution" => "Shell",
        "fileChange" => "Edit",
        "mcpToolCall" => Text(item, "server") + ":" + Text(item, "tool"),
        "dynamicToolCall" => Text(item, "tool"),
        "collabAgentToolCall" or "subAgentActivity" => "Agent",
        "webSearch" => "WebSearch",
        var other => other.Length > 0 ? char.ToUpperInvariant(other[0]) + other[1..] : "Tool",
    };

    static byte[]? ToolCall(JsonElement item, bool history)
    {
        string id = Text(item, "id");
        if (id.Length == 0) return null;
        object input = Text(item, "type") switch
        {
            "commandExecution" => new { command = Command(item) },
            "fileChange" => new { file_path = string.Join(", ", Changes(item).Select(c => c.Path)), diff = string.Join("\n", Changes(item).Select(c => c.Diff)) },
            "mcpToolCall" or "dynamicToolCall" => Get(item, "arguments", out var arguments) ? (object)arguments : new { },
            "collabAgentToolCall" => new { prompt = Text(item, "prompt") },
            "webSearch" => new { query = Text(item, "query") },
            _ => new { },
        };
        return Assistant(id, new { type = "tool_use", id, name = ToolName(item), input }, history);
    }

    static byte[]? ToolResult(JsonElement item, bool history)
    {
        string id = Text(item, "id"), status = Text(item, "status");
        if (id.Length == 0 || status == "inProgress") return null;
        bool failed = status is "failed" or "declined";
        string text = "";
        switch (Text(item, "type"))
        {
            case "commandExecution":
                text = Text(item, "aggregatedOutput");
                if (Get(item, "exitCode", out var code) && code.ValueKind == JsonValueKind.Number && code.GetInt32() != 0) failed = true;
                if (status == "declined" && text.Length == 0) text = "Declined.";
                break;
            case "fileChange":
                if (failed) text = status == "declined" ? "Declined." : "The change was not applied.";
                break;
            case "mcpToolCall":
                if (Get(item, "error", out var error) && Text(error, "message") is { Length: > 0 } message) { text = message; failed = true; }
                else if (Get(item, "result", out var result) && result.ValueKind == JsonValueKind.Object && Get(result, "content", out var content) && content.ValueKind == JsonValueKind.Array)
                    text = string.Join("\n", content.EnumerateArray().Select(c => Text(c, "text") is { Length: > 0 } t ? t : c.GetRawText()));
                break;
        }
        return Line(new Dictionary<string, object?>
        {
            ["type"] = "user", ["uuid"] = id,
            ["message"] = new { role = "user", content = new[] { new { type = "tool_result", tool_use_id = id, content = text, is_error = failed } } },
            ["parent_tool_use_id"] = null,
        }, history);
    }

    /// <summary>The command as the person would type it: Codex wraps each one in a shell invocation, and says what is inside.</summary>
    static string Command(JsonElement item)
    {
        if (Get(item, "commandActions", out var actions) && actions.ValueKind == JsonValueKind.Array && actions.GetArrayLength() == 1 && Text(actions[0], "command") is { Length: > 0 } inner) return inner;
        return Text(item, "command");
    }

    /// <summary>Each changed file with its change as diff lines: a new file's text is all additions, a removed one's all removals.</summary>
    static List<(string Path, string Diff)> Changes(JsonElement item)
    {
        var changes = new List<(string, string)>();
        if (!Get(item, "changes", out var list) || list.ValueKind != JsonValueKind.Array) return changes;
        foreach (var change in list.EnumerateArray())
        {
            string diff = Text(change, "diff"), kind = Get(change, "kind", out var k) ? Text(k, "type") : "";
            if (kind is "add" or "delete")
                diff = string.Join("\n", diff.TrimEnd('\n').Split('\n').Select(l => (kind == "add" ? "+" : "-") + l.TrimEnd('\r')));
            changes.Add((Text(change, "path"), diff.TrimEnd('\n')));
        }
        return changes;
    }

    static object UserContent(JsonElement item)
    {
        var blocks = new List<object>();
        string text = "";
        if (Get(item, "content", out var content) && content.ValueKind == JsonValueKind.Array)
            foreach (var part in content.EnumerateArray())
            {
                string type = Text(part, "type");
                if (type == "text")
                {
                    var (clean, docs) = ChatAttachments.ExtractReferences(Text(part, "text"));
                    if (clean.Length > 0) text += (text.Length > 0 ? "\n" : "") + clean;
                    foreach (var name in docs)
                        blocks.Add(new { type = "document", title = name, source = new { type = "base64", media_type = "application/pdf", data = "", omitted = 1 } });
                }
                // The picture itself stays out of the scrollback, as with Claude: megabytes no later viewer reads.
                else if (type is "image" or "localImage") blocks.Add(new { type = "image", source = new { type = "base64", media_type = "", data = "", omitted = Text(part, "url").Length } });
            }
        if (blocks.Count == 0) return text;
        if (text.Length > 0) blocks.Insert(0, new { type = "text", text });
        return blocks;
    }

    static string FirstText(JsonElement item)
    {
        string? docFallback = null;
        if (Get(item, "content", out var content) && content.ValueKind == JsonValueKind.Array)
            foreach (var part in content.EnumerateArray())
                if (Text(part, "type") == "text" && Text(part, "text") is { Length: > 0 } text)
                {
                    var (clean, docs) = ChatAttachments.ExtractReferences(text);
                    if (clean.Length > 0) return clean;
                    if (docFallback == null && docs.Count > 0) docFallback = docs[0];
                }
        return docFallback ?? "";
    }

    List<byte[]> Chronological(JsonElement page, out string? next) => Chronological(page, out next, null, out _);

    /// <summary>
    /// A page of turns (newest first, as the app server gives them) as lines oldest first. With
    /// <paramref name="before"/>, only what precedes the item of that id, and whether it was on the page.
    /// </summary>
    static List<byte[]> Chronological(JsonElement page, out string? next, string? before, out bool found)
    {
        next = Text(page, "nextCursor") is { Length: > 0 } cursor ? cursor : null;
        found = before == null;
        var lines = new List<byte[]>();
        if (!Get(page, "data", out var turns) || turns.ValueKind != JsonValueKind.Array) return lines;
        var newestFirst = turns.EnumerateArray().ToList();
        int from = 0;
        JsonElement? partial = null;
        if (before != null)
            for (int i = 0; i < newestFirst.Count && !found; i++)
                if (newestFirst[i].TryGetProperty("items", out var items) && items.ValueKind == JsonValueKind.Array && items.EnumerateArray().Any(item => Text(item, "id") == before))
                {
                    found = true;
                    partial = newestFirst[i];
                    from = i + 1;
                }
        if (!found) return lines;
        for (int i = newestFirst.Count - 1; i >= from; i--) AddTurn(newestFirst[i], null, lines);
        if (partial is { } cut) AddTurn(cut, before, lines);
        return lines;
    }

    static void AddTurn(JsonElement turn, string? stopAt, List<byte[]> lines)
    {
        string turnId = Text(turn, "id");
        if (!Get(turn, "items", out var items) || items.ValueKind != JsonValueKind.Array) return;
        foreach (var item in items.EnumerateArray())
        {
            if (stopAt != null && Text(item, "id") == stopAt) return;
            lines.AddRange(Lines(item, history: true, false, turnId));
        }
        if (stopAt == null && Text(turn, "status") == "interrupted")
            lines.Add(JsonSerializer.SerializeToUtf8Bytes(new { type = "user", history = true, message = new { role = "user", content = "[Request interrupted by user]" }, parent_tool_use_id = (string?)null }));
    }

    /// <summary>The id of the first message in the lines: what a viewer will name as its oldest.</summary>
    static string FirstUuid(List<byte[]> lines)
    {
        foreach (var line in lines)
        {
            using var doc = JsonDocument.Parse(line);
            if (Text(doc.RootElement, "type") is "user" or "assistant" && Text(doc.RootElement, "uuid") is { Length: > 0 } uuid) return uuid;
        }
        return "";
    }

    static IEnumerable<string> Strings(JsonElement item, string name) =>
        Get(item, name, out var list) && list.ValueKind == JsonValueKind.Array
            ? list.EnumerateArray().Where(s => s.ValueKind == JsonValueKind.String).Select(s => s.GetString() ?? "")
            : Array.Empty<string>();

    static void Status(HostRecord record, string status, DateTime now)
    {
        if (record.AgentStatus == status) return;
        record.AgentStatus = status;
        record.StatusAt = now;
    }

    /// <summary>A property of an object, and false for anything that is not one: what a viewer or the app server sends is not trusted to have its shape.</summary>
    static bool Get(JsonElement e, string name, out JsonElement value)
    {
        value = default;
        return e.ValueKind == JsonValueKind.Object && e.TryGetProperty(name, out value);
    }

    static string Text(JsonElement e, string name) =>
        e.ValueKind == JsonValueKind.Object && Get(e, name, out var v) && v.ValueKind == JsonValueKind.String ? v.GetString() ?? "" : "";
}
