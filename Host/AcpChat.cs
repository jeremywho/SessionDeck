using System.Globalization;
using System.Text;
using System.Text.Json;
using Effect = SessionDeck.Host.ChatEffect;
using Kind = SessionDeck.Host.ChatEffectKind;

namespace SessionDeck.Host;

/// <summary>
/// A chat with an agent that speaks the Agent Client Protocol: JSON-RPC 2.0 over the agent's stdio,
/// one object per line (<c>agy acp</c>, <c>opencode acp</c>). It turns the agent's session updates
/// into the lines a chat viewer already reads from Claude, and a viewer's lines into ACP requests,
/// so the pane is one pane for every agent. Measured against Antigravity 1.5.8 and OpenCode 2.2.6.
/// <para>What the protocol gives, and what follows from it here: a turn is one
/// <c>session/prompt</c> request answered when the turn ends, with <c>session/update</c>
/// notifications in between; text arrives in chunks with no end mark, so a message is whole when
/// something else follows it; a past conversation is reopened with <c>session/load</c>, which
/// replays all of it as updates before answering, so an earlier page is read from what is kept here; the
/// model, effort and mode are <c>configOptions</c> the agent lists and the client sets; Antigravity
/// accepts a second <c>session/prompt</c> mid-turn to steer a running turn (yielding the earlier
/// request), while OpenCode waits for the current turn to end.</para>
/// </summary>
internal sealed class AcpChat : IChatAgent
{
    /// <summary>The providers whose chat is this translator, by the name the host record carries.</summary>
    public static bool Speaks(string provider) => provider is "Agy" or "OpenCode" or "Aeh";

    /// <summary>What the pane calls the agent ("Message …").</summary>
    public static string NameOf(string provider) => provider switch { "Agy" => "Antigravity", "Aeh" => "AEH", _ => provider };

    const string RequestPrefix = "acp-";
    const string ElicitPrefix = "acp-e-";
    const string AskTool = "ask_question";

    sealed record Pending(string What, string Request = "", string Tag = "", string Session = "", string ViewerId = "", List<ChatSessions.Entry>? Listed = null, int Page = 0);
    sealed record Choice(string Value, string Name);
    sealed record Option(string Id, string Category, string Current, List<Choice> Choices);
    sealed record ElicitChoice(string Id, string Label);
    sealed record ElicitQuestion(string Key, string OtherKey, string Question, bool MultiSelect, List<ElicitChoice> Options);
    sealed record OpenRequest(JsonElement Id, string Tool, List<(string Id, string Kind)>? Options = null, List<ElicitQuestion>? Questions = null)
    {
        public bool IsElicit => Questions != null;
    }

    sealed class Tool
    {
        public string Id = "", Title = "", Kind = "", Name = "", Status = "", LastProgress = "", LastStreamed = "";
        public JsonElement Input, Content, Output;
        public bool Shown, Done;
        /// <summary>When it was first shown, for one made by this process.</summary>
        public DateTime At;
        /// <summary>A call that starts a subagent, counted once among those waiting for theirs to show up on disk.</summary>
        public bool Spawned;
        /// <summary>Made by the process running now, not read back from an earlier one.</summary>
        public bool Live;
    }

    readonly string _provider, _cwd;
    readonly string? _attachmentsDir;
    readonly int _budget;
    readonly Dictionary<long, Pending> _pending = new();
    readonly Dictionary<string, OpenRequest> _open = new(StringComparer.Ordinal);
    readonly List<(JsonElement Id, JsonElement Params)> _deferredElicit = new();
    /// <summary>A viewer asked for the turn to stop, and the agent has not yet said it did.</summary>
    bool _stopping;
    /// <summary>The agent would not open a session, and has not been asked again.</summary>
    bool _unopened;
    Dictionary<string, Tool> _tools = new(StringComparer.Ordinal);
    readonly Dictionary<string, string> _titles = new(StringComparer.Ordinal);
    readonly List<JsonElement> _waiting = new();
    readonly List<byte[]> _replay = new();
    readonly StringBuilder _run = new();
    List<Option> _options = new();
    string _commands = "[]";
    long _next = 1, _made;
    string _session = "", _resume, _catalog = "", _runKind = "", _runId = "";
    string _wantModel, _wantEffort, _wantMode;
    /// <summary>The conversation being reopened: until the agent answers, its updates are the past being replayed and not something happening now.</summary>
    string? _loading;
    int _prompts, _configuring;
    bool _prompting => _prompts > 0;
    bool _canList, _canLoad, _canAudio, _canEmbedded, _canFork, _titled;
    bool NativePdf => _provider == "Agy" && _canAudio && _canEmbedded;
    bool CanSteer => _provider == "Agy";
    bool CanSendNow => _session.Length > 0 && _loading == null && !_tailing && !_resuming && _configuring == 0 && _open.Count == 0 && (!_prompting || (CanSteer && !_stopping));
    /// <summary>The agent can be attached to a conversation again without replaying it (<c>session/resume</c>).</summary>
    bool _canResume;
    /// <summary>The open conversation is being attached to again and the agent has not answered: no turn is started meanwhile.</summary>
    bool _resuming;
    /// <summary>A viewer asked for the commands to be read again: who, and what they were. Answered when the agent next says its commands.</summary>
    (string Request, string Tag, Dictionary<string, string> Before)? _reload;

    /// <summary>
    /// Whether attaching to the open conversation again makes the agent read its commands and skills
    /// from disk and say them. Measured, not assumed: Antigravity 1.5.13 does. OpenCode 2.2.6 answers
    /// with the list it already had (it reads a command's file when the command is used, so a new one
    /// works at once and only its list is stale).
    /// </summary>
    internal static bool RereadsCommands(string provider) => provider == "Agy";

    bool CanReload => _canResume && RereadsCommands(_provider);

    /// <summary>The context use said while a conversation was being replayed: the record's once that conversation is the one served.</summary>
    long _replayUsed, _replayWindow;

    /// <summary>When the agent last said or did something.</summary>
    DateTime _heardAt;
    /// <summary>
    /// The agent is working with no turn of ours running. Antigravity goes on after it has ended a turn
    /// (measured, 1.5.13: tool calls and a closing message 20 s to minutes after <c>end_turn</c>), and
    /// nothing in the protocol says when that is over.
    /// </summary>
    bool _unasked;

    /// <summary>
    /// The call an agent leaves running to come back by itself. Antigravity's <c>schedule</c> is its timer
    /// and its wait on a background task both (measured, 1.5.13): the turn ends with the call still in
    /// progress, and when it fires the agent goes on unasked. The timer lives in the agent's process, so
    /// one read back from an earlier process is not waiting on anything.
    /// </summary>
    bool Waking => _tools.Values.Any(t => t.Live && t.Shown && !t.Done && t.Name == "schedule");

    /// <summary>
    /// The calls still going with no turn running: commands the agent sent to the background.
    /// Measured on Antigravity 1.5.13: such a call stays open past <c>end_turn</c> and reports when the
    /// command ends (minutes later), and the agent then goes on by itself. One that has not reported in
    /// <see cref="CallMost"/> is taken to be lost.
    /// </summary>
    IEnumerable<Tool> Going(DateTime now) => _tools.Values.Where(t => t.Live && t.Shown && !t.Done && t.Name != "schedule" && now - t.At < CallMost);

    /// <summary>The ids of every call a turn leaves running, timers too: said in the line that ends it, so a pane does not show them as cut off.</summary>
    string[] LeftRunning(DateTime now) => _tools.Values.Where(t => t.Live && t.Shown && !t.Done && (t.Name == "schedule" || now - t.At < CallMost)).Select(t => t.Id).ToArray();

    object Over(DateTime now)
    {
        var running = LeftRunning(now);
        return running.Length > 0
            ? new { type = "result", subtype = "success", is_error = false, result = "", running }
            : new { type = "result", subtype = "success", is_error = false, result = "" };
    }

    /// <summary>What a session with no turn running is: waiting for the person, or for a timer or a subagent of its own.</summary>
    string Rest(DateTime now) => Waking || Going(now).Any() || Helping(now) || Swarming(now) ? "scheduled" : "idle";

    /// <summary>A session at rest is what <see cref="Rest"/> says now: a subagent can finish, or go quiet, with the agent saying nothing.</summary>
    void Settle(HostRecord record, DateTime now)
    {
        if (record.AgentStatus is "idle" or "scheduled") Status(record, Rest(now), now);
    }

    /// <summary>How long a pause makes what the agent said unasked a message of the conversation.</summary>
    internal static readonly TimeSpan SaidQuiet = TimeSpan.FromSeconds(2);
    /// <summary>How long with nothing heard and no call running before work nobody asked for is taken to be over.</summary>
    internal static readonly TimeSpan WorkQuiet = TimeSpan.FromSeconds(30);
    /// <summary>
    /// How long work nobody asked for is taken to go on with nothing heard, when the last thing heard
    /// was not the agent's words. What a call came back with is always answered, so silence after it
    /// is the model at work (measured: 5 min 24 s while it compacted its context); it is not for ever.
    /// </summary>
    internal static readonly TimeSpan StillQuiet = TimeSpan.FromMinutes(10);
    /// <summary>How long a command left running is waited on.</summary>
    internal static readonly TimeSpan CallMost = TimeSpan.FromHours(2);
    /// <summary>A call that ends this soon after its turn did crossed with the end of the turn: nothing follows from it.</summary>
    internal static readonly TimeSpan Crossed = TimeSpan.FromSeconds(2);
    /// <summary>
    /// The agent has yet to speak: it made a call (whose answer it will be given) or was thinking, and has said
    /// nothing to the person since. Its work is not over while it does. A timer that fires or a command left
    /// running that ends does not set it: the agent may have nothing to say to that.
    /// </summary>
    bool _owes;
    DateTime _turnEnded;

    Effect Working() => Live(new { type = "system", subtype = "init", session_id = _session, model = Current("model"), permissionMode = Current("mode") });

    /// <summary>The agent said or did something that is happening now. Outside a turn that is work of its own: the session is busy again.</summary>
    void Heard(string kind, JsonElement update, HostRecord record, DateTime now, List<Effect> effects)
    {
        bool said = (kind is "agent_message_chunk" or "agent_thought_chunk") && Get(update, "content", out var content) && Text(content, "text").Length > 0;
        bool began = kind == "tool_call" || (kind == "tool_call_update" && Text(update, "status") is "pending" or "in_progress");
        // A timer that fires, or a command left running that ends, is the agent starting on what comes of it: it speaks
        // a few seconds later (measured). One that ends within a moment of its turn only crossed with the turn's end.
        if (kind == "tool_call_update" && Text(update, "status") is "completed" or "failed"
            && _tools.TryGetValue(Text(update, "toolCallId"), out var left) && left is { Live: true, Done: false }
            && (left.Name == "schedule" || now - _turnEnded >= Crossed)) began = true;
        if (!said && !began && kind != "tool_call_update") return;
        _heardAt = now;
        if (kind == "tool_call" || (kind == "agent_thought_chunk" && said)) _owes = true;
        else if (kind == "agent_message_chunk" && said) _owes = false;
        if (!(said || began) || _prompting || _unasked) return;
        _unasked = true;
        effects.Add(Working());
        Status(record, "busy", now);
    }

    /// <summary>
    /// What an agent says is whole when something else follows it. Said outside a turn, nothing may
    /// follow: it stayed out of the conversation (and off every viewer that was not watching it being
    /// typed) until the next message was sent. A pause is the only end it has, so a pause makes it a
    /// line; and a longer one, with no call running, ends the work as the end of a turn does.
    /// </summary>
    public List<Effect> Tick(HostRecord record, DateTime now) => Logged(Ticked(record, now), now);

    List<Effect> Ticked(HostRecord record, DateTime now)
    {
        var effects = new List<Effect>();
        EndTail(record, now, effects);
        if (_prompting || _loading != null || _tailing || _session.Length == 0 || _open.Count > 0) return effects;
        var quiet = now - _heardAt;
        if (_runKind.Length > 0 && quiet >= SaidQuiet)
        {
            Flush(false, effects);
        }
        if (!_unasked && _runKind.Length == 0) Settle(record, now);
        if (!_unasked || _runKind.Length > 0 || quiet < WorkQuiet) return effects;
        // Its work is over when it has spoken and said no more. After anything else (what a call came back with, a
        // thought) it has yet to speak, however long it takes. A timer or a command still going is not work going
        // on: the session rests, scheduled, until it reports.
        if (_owes && quiet < StillQuiet) return effects;
        _unasked = false;
        _owes = false;
        _turnEnded = now;
        effects.Add(Durable(Over(now)));
        record.LastEvent = "Stop";
        Status(record, Rest(now), now);
        return effects;
    }

    /// <summary>Where the names given to conversations are kept: the protocol has no rename.</summary>
    readonly IChatNames _names;
    /// <summary>The name given to the conversation open now, or empty: nothing the agent calls it replaces one.</summary>
    string _given = "";
    string _initialTitle = "";

    /// <summary>What the agent keeps on disk about a conversation, where its protocol does not say it.</summary>
    readonly IAgentDisk _disk;
    /// <summary>The open conversation's calls, while another conversation is being read to move to.</summary>
    Dictionary<string, Tool>? _held;
    /// <summary>
    /// The conversation was opened a moment ago and more of its past may still be arriving. Antigravity
    /// answers <c>session/load</c> before it has finished replaying a long conversation (measured,
    /// 1.5.13: 1,073 of 2,374 messages before the answer, the rest over the next half second), and
    /// nothing marks the end of a replay. Until the agent has been quiet for <see cref="ReplayQuiet"/>,
    /// what it sends for the conversation is the past: kept as read back, with its own times, never
    /// shown as being said, and no turn is started meanwhile.
    /// </summary>
    bool _tailing;
    DateTime _tailAt;
    readonly List<byte[]> _tail = new();
    /// <summary>What was replayed before the answer, as it came, and how many lines it made once given its times: the rest is timed after it.</summary>
    List<byte[]>? _first;
    int _firstTimed;
    internal static readonly TimeSpan ReplayQuiet = TimeSpan.FromSeconds(1);

    /// <summary>The replay is over once nothing has come for a while: what arrived late is kept, and a message that waited is sent.</summary>
    void EndTail(HostRecord record, DateTime now, List<Effect> effects, bool force = false)
    {
        if (!_tailing || (!force && now - _tailAt < ReplayQuiet)) return;
        Flush(true, effects);
        _tailing = false;
        var late = new List<byte[]>(_tail);
        _tail.Clear();
        if (late.Count > 0)
        {
            // Times are found going forward through the conversation, so the late lines are timed after the first ones.
            var all = Timed((_first ?? new List<byte[]>()).Concat(late).ToList(), _session);
            if (_first != null && all.Count >= _firstTimed) late = all.GetRange(_firstTimed, all.Count - _firstTimed);
        }
        if (_swarmLate is { } left)
        {
            _swarmLate = null;
            late = Placed(late, left.Roster, left.Posts, left.Call, keepEnd: true).With;
            // An unchanged roster is never said again: one followed by more than the scrollback keeps is said once more at the end.
            int at = left.Roster == null ? -1 : late.IndexOf(left.Roster);
            if (at >= 0 && late.Skip(at + 1).Sum(l => (long)l.Length + 1) > _budget) late.Add(left.Roster!);
        }
        foreach (var line in late) effects.Add(new Effect(Kind.Durable, line));
        _first = null;
        Next(record, now, effects);
    }

    /// <summary>The ids the agent gave to messages already kept: a viewer names a line by its id, so none is used twice.</summary>
    readonly HashSet<string> _lineIds = new(StringComparer.Ordinal);

    /// <summary>
    /// Every line of the open conversation, oldest first: what was replayed, then what has been kept
    /// since. The scrollback holds only the end of it, and the protocol cannot be asked for a part
    /// of a conversation, so this is what an earlier page is read from.
    /// </summary>
    readonly List<byte[]> _log = new();
    /// <summary>For each line of the log: its id, the call it is under, and whether it is a message of the conversation itself.</summary>
    readonly List<(string Id, string Under, bool Top)> _logShape = new();
    long _logBytes;
    /// <summary>What a conversation being opened replayed, all of it: the log once that conversation is the one served.</summary>
    List<byte[]>? _opening;
    /// <summary>The most the log holds. Past it the oldest lines go, and there is no page before them.</summary>
    internal long LogMost = 64L * 1024 * 1024;
    internal const int PageBytes = 256 * 1024, PageLines = 400;

    public AcpChat(string provider, string cwd, string session, string model, string effort, string mode, int budget = 2 * 1024 * 1024, IChatNames? names = null, IAgentDisk? disk = null, string? attachmentsDir = null, string initialTitle = "")
    {
        _names = names ?? new MemoryChatNames();
        _disk = disk ?? new NoAgentDisk();
        _provider = provider;
        _cwd = cwd;
        _attachmentsDir = attachmentsDir;
        _resume = session;
        _wantModel = model;
        _wantEffort = effort;
        _wantMode = mode;
        _budget = budget;
        if (session.Length == 0 && initialTitle.Length > 0) _initialTitle = ChatNames.Clean(initialTitle);
    }

    public string CatalogFrame() => _catalog;

    Option? OptionOf(string category) => _options.FirstOrDefault(o => o.Category == category);
    string Current(string category) => OptionOf(category)?.Current ?? "";

    public string SettingsFrame() => JsonSerializer.Serialize(new { type = "settings", mode = Current("mode"), model = Current("model"), effort = Current("thought_level"), resume = "" });

    // ---- to the agent ----

    Effect Call(string method, object @params, Pending pending)
    {
        long id = _next++;
        _pending[id] = pending;
        return new Effect(Kind.ToCli, JsonSerializer.SerializeToUtf8Bytes(new { jsonrpc = "2.0", id, method, @params }));
    }

    static Effect Notify(string method, object @params) => new(Kind.ToCli, JsonSerializer.SerializeToUtf8Bytes(new { jsonrpc = "2.0", method, @params }));
    static Effect Answer(JsonElement id, object result) => new(Kind.ToCli, JsonSerializer.SerializeToUtf8Bytes(new { jsonrpc = "2.0", id, result }));
    static Effect Durable(object line) => new(Kind.Durable, JsonSerializer.SerializeToUtf8Bytes(line));
    static Effect Live(object line) => new(Kind.Live, JsonSerializer.SerializeToUtf8Bytes(line));
    static Effect Frame(string json) => new(Kind.Frame, Encoding.UTF8.GetBytes(json));

    /// <summary>
    /// The client offers form elicitation so the agent sends structured multiple-choice prompts instead
    /// of dumping numbered choices as plain text; files and terminals stay unoffered so the agent uses its own tools.
    /// </summary>
    public List<Effect> Start() => new()
    {
        Call("initialize", new
        {
            protocolVersion = 1,
            clientCapabilities = new { fs = new { readTextFile = false, writeTextFile = false }, terminal = false, elicitation = new { form = new { } } },
            clientInfo = new { name = "session-deck", title = "Session Deck", version = "1" },
        }, new Pending("initialize")),
    };

    Effect Open()
    {
        if (_resume.Length > 0 && _canLoad)
        {
            _loading = _resume;
            _replay.Clear();
            _tools.Clear();
            return Call("session/load", new { sessionId = _resume, cwd = _cwd, mcpServers = Array.Empty<object>() }, new Pending("load", Session: _resume));
        }
        return Call("session/new", new { cwd = _cwd, mcpServers = Array.Empty<object>() }, new Pending("new"));
    }

    // ---- from a viewer ----

    public List<Effect> FromViewer(JsonElement line, HostRecord record, DateTime now) => Logged(Viewed(line, record, now), now);

    List<Effect> Viewed(JsonElement line, HostRecord record, DateTime now)
    {
        var effects = new List<Effect>();
        EndTail(record, now, effects);
        switch (Text(line, "type"))
        {
            case "user":
                if (!Get(line, "message", out var message) || !Get(message, "content", out var content)) break;
                var prompt = Prompt(content);
                if (prompt.GetArrayLength() == 0) break;
                if (!CanSendNow) _waiting.Add(prompt);
                else Send(prompt, record, now, effects);
                // OpenCode's service can fail a session once and open it the next time: a message is reason to ask again.
                if (_unopened) { _unopened = false; effects.Add(Open()); }
                break;
            case "control_response":
                if (!Get(line, "response", out var response)) break;
                string key = Text(response, "request_id");
                if (!_open.Remove(key, out var asked)) break;
                bool allow = false, always = false;
                JsonElement answer = default;
                if (Get(response, "response", out answer))
                {
                    allow = Text(answer, "behavior") == "allow";
                    always = Get(answer, "updatedPermissions", out var kept) && kept.ValueKind == JsonValueKind.Array && kept.GetArrayLength() > 0;
                }
                effects.Add(Answer(asked.Id, asked.IsElicit
                    ? allow ? ElicitAccept(asked.Questions!, answer) : new { action = "decline" }
                    : Chosen(asked.Options!, allow, always)));
                effects.Add(new Effect(Kind.Durable, Encoding.UTF8.GetBytes(line.GetRawText())));
                if (_open.Count == 0)
                {
                    if (_prompting || _unasked) Status(record, "busy", now);
                    Next(record, now, effects);
                }
                break;
            case "control_request":
                string id = Text(line, "request_id");
                if (!Get(line, "request", out var request)) break;
                string subtype = Text(request, "subtype");
                if (subtype == "interrupt")
                {
                    if (_prompting || _unasked || _open.Count > 0)
                    {
                        if (_prompting || _unasked) _stopping = true;
                        CancelAsked(effects);
                        if (_prompting || _unasked) effects.Add(Notify("session/cancel", new { sessionId = _session }));
                        else Status(record, Rest(now), now);
                    }
                    effects.Add(Live(new { type = "control_response", response = new { subtype = "success", request_id = id } }));
                    break;
                }
                (string category, string value) = subtype switch
                {
                    "set_model" => ("model", Text(request, "model")),
                    "set_permission_mode" => ("mode", Text(request, "mode")),
                    "apply_flag_settings" => ("thought_level", Get(request, "settings", out var settings) ? Text(settings, "effortLevel") : ""),
                    _ => ("", ""),
                };
                var option = OptionOf(category);
                if (option == null || value.Length == 0 || _session.Length == 0 || !option.Choices.Any(c => c.Value == value))
                {
                    effects.Add(Live(new { type = "control_response", response = new { subtype = "error", request_id = id, error = $"{NameOf(_provider)} has no such setting" } }));
                    break;
                }
                effects.Add(Call("session/set_config_option", new { sessionId = _session, configId = option.Id, value }, new Pending("config", ViewerId: id)));
                break;
        }
        return effects;
    }

    /// <summary>The option that says what the viewer chose: the agent names its own options, each of a known kind.</summary>
    static object Chosen(List<(string Id, string Kind)> options, bool allow, bool always)
    {
        string[] kinds = allow ? always ? new[] { "allow_always", "allow_once" } : new[] { "allow_once", "allow_always" } : new[] { "reject_once", "reject_always" };
        foreach (string kind in kinds)
            if (options.FirstOrDefault(o => o.Kind == kind) is { Id.Length: > 0 } hit) return new { outcome = new { outcome = "selected", optionId = hit.Id } };
        // Nothing of the kind on offer: declining is saying the request was called off.
        return new { outcome = new { outcome = "cancelled" } };
    }

    /// <summary>Requests still waiting when the turn is stopped or over: answered as called off, as the protocol asks, and closed for the viewers.</summary>
    void CancelAsked(List<Effect> effects)
    {
        foreach (var (key, asked) in _open)
        {
            effects.Add(Answer(asked.Id, asked.IsElicit ? (object)new { action = "cancel" } : new { outcome = new { outcome = "cancelled" } }));
            effects.Add(Durable(new { type = "control_cancel_request", request_id = key }));
        }
        _open.Clear();
    }

    void Send(JsonElement prompt, HostRecord record, DateTime now, List<Effect> effects)
    {
        // What the agent was saying unasked comes before what is said to it now, as it did for anyone watching.
        Flush(false, effects);
        _unasked = false;
        _prompts++;
        // The agent does not have to say back what it was told (Antigravity does, OpenCode does not): the message is shown as sent.
        effects.Add(new Effect(Kind.Durable, UserLine("u-" + ++_made, prompt, history: false)));
        effects.Add(Working());
        effects.Add(Call("session/prompt", new { sessionId = _session, prompt }, new Pending("prompt")));
        record.LastEvent = "UserPromptSubmit";
        Status(record, "busy", now);
        if (!_titled && FirstText(prompt) is { Length: > 0 } first) { _titled = true; Title(Short(first), record, effects); }
    }

    /// <summary>A viewer's message as ACP content blocks: text, images, inline audio, and native embedded PDFs (or disk-saved fallback).</summary>
    JsonElement Prompt(JsonElement content)
    {
        var blocks = new List<object>();
        if (content.ValueKind == JsonValueKind.String) { if (content.GetString() is { Length: > 0 } text) blocks.Add(new { type = "text", text }); }
        else if (content.ValueKind == JsonValueKind.Array)
            foreach (var block in content.EnumerateArray())
            {
                string type = Text(block, "type");
                if (type == "text" && Text(block, "text") is { Length: > 0 } said) blocks.Add(new { type = "text", text = said });
                else if (type == "image" && Get(block, "source", out var source) && Text(source, "data") is { Length: > 0 } data)
                    blocks.Add(new { type = "image", mimeType = Text(source, "media_type"), data });
                else if (type == "audio" && _canAudio && Get(block, "source", out var audioSource) && Text(audioSource, "data") is { Length: > 0 } audioData)
                {
                    string mime = Text(audioSource, "media_type");
                    blocks.Add(new { type = "audio", mimeType = mime.Length > 0 ? mime : "audio/mpeg", data = audioData });
                }
                else if (type == "document" && Get(block, "source", out var docSource) && Text(docSource, "data") is { Length: > 0 } docData)
                {
                    string mime = Text(docSource, "media_type");
                    if (mime.Length == 0) mime = "application/pdf";
                    if (NativePdf)
                    {
                        string title = System.IO.Path.GetFileName(Text(block, "title").Replace('\\', '/'));
                        if (string.IsNullOrWhiteSpace(title)) title = "document.pdf";
                        blocks.Add(new { type = "resource", resource = new { uri = "file:///" + Uri.EscapeDataString(title), mimeType = mime, blob = docData } });
                    }
                    else if (ChatAttachments.SavePdf(Text(block, "title"), docData, _attachmentsDir) is { } saved)
                        blocks.Add(new { type = "text", text = ChatAttachments.FormatReference(saved.Name, saved.Path) });
                }
            }
        return JsonSerializer.SerializeToElement(blocks);
    }

    public List<Effect> Sessions(string request, string tag)
    {
        if (!_canList || _session.Length == 0) return new() { new Effect(Kind.Reply, ChatSessions.ListFrame(request, _session, new List<ChatSessions.Entry>()), tag) };
        return new() { Call("session/list", new { cwd = _cwd }, new Pending("sessions", request, tag)) };
    }

    /// <summary>How many pages of conversations are asked for before the list is shown as it stands.</summary>
    internal const int ListPages = 10;

    /// <summary>Whether two spellings name one folder: agents write a Windows path as given, lower-cased, or as <c>/C:/…</c>.</summary>
    internal static bool SameFolder(string a, string b) => string.Equals(Folder(a), Folder(b), StringComparison.OrdinalIgnoreCase);

    /// <summary>A folder written as a URL's path is (<c>/C:/Repos/x</c>).</summary>
    static bool Placed(string folder) => folder.Length > 2 && folder[0] == '/' && folder[2] == ':';

    static string Folder(string path)
    {
        string p = path.Replace('/', '\\');
        if (p.Length >= 3 && p[0] == '\\' && char.IsAsciiLetter(p[1]) && p[2] == ':') p = p[1..];
        return p.Length > 3 ? p.TrimEnd('\\') : p;
    }

    /// <summary>A session id as an agent may write one (a UUID for Antigravity, <c>ses_…</c> for OpenCode): short and plain, since it goes back to the agent as is.</summary>
    internal static bool IsSessionId(string id) => id.Length is > 0 and <= 128 && id.All(c => char.IsAsciiLetterOrDigit(c) || c is '-' or '_' or '.');

    public List<Effect> Resume(string request, string session, string tag)
    {
        string refusal = !IsSessionId(session) ? "That is not a conversation."
            : session == _session ? "That conversation is the one open here."
            : !_canLoad ? $"{NameOf(_provider)} cannot reopen a conversation."
            : _prompting || _open.Count > 0 ? "Stop the current turn first."
            : _loading != null || _resuming || _session.Length == 0 ? "The session is already changing." : "";
        if (refusal.Length > 0) return new() { new Effect(Kind.Reply, ChatSessions.RefusedFrame(request, refusal), tag) };
        // Whatever of the open conversation's past was still arriving is not waited for: it is being left.
        _tailing = false;
        _tail.Clear();
        _first = null;
        _loading = session;
        _reload = null;
        _unasked = false;
        (_replayUsed, _replayWindow) = (0, 0);
        _replay.Clear();
        // The replay fills these with the other conversation's calls. Until that one is the one open, this one's
        // calls (its timers) are set aside, not forgotten, and its subagents are still followed.
        _held = _tools;
        _tools = new Dictionary<string, Tool>(StringComparer.Ordinal);
        EndRun();
        return new() { Call("session/load", new { sessionId = session, cwd = _cwd, mcpServers = Array.Empty<object>() }, new Pending("load", request, tag, session)) };
    }

    public List<Effect> Fork(string request, string messageId, string turnId, string tag)
    {
        string refusal = !_canFork ? $"{NameOf(_provider)} does not advertise session forking."
            : _session.Length == 0 || _loading != null || _resuming ? "The session is still opening."
            : _prompting || _open.Count > 0 ? "Stop the current turn first." : "";
        if (refusal.Length > 0)
            return new() { new Effect(Kind.Reply, Encoding.UTF8.GetBytes(JsonSerializer.Serialize(new { type = "forked", request, ok = false, error = refusal })), tag) };
        var args = new Dictionary<string, object> { ["sessionId"] = _session, ["cwd"] = _cwd };
        if (messageId.Length > 0)
            args["_meta"] = new Dictionary<string, object> { ["jetbrains.air.fork"] = new { messageId } };
        return new() { Call("session/fork", args, new Pending("fork", request, tag, _session)) };
    }

    /// <summary>
    /// Read the agent's commands and skills from disk again. The protocol has no request for that. An
    /// agent that reads them whenever a conversation is attached to (<see cref="RereadsCommands"/>) is
    /// attached to the one already open: it replays nothing, keeps the conversation and its settings,
    /// and then says its commands, which is when the asking viewer is answered. Refused while anything
    /// is in progress, since only a conversation at rest was measured.
    /// </summary>
    public List<Effect> Commands(string request, string tag)
    {
        string refusal = !CanReload ? $"{NameOf(_provider)} cannot reload its skills in a chat."
            : _session.Length == 0 || _loading != null ? "The session is still opening."
            : _prompting ? "Reload when the turn has finished."
            : _resuming ? "The skills are already being reloaded." : "";
        if (refusal.Length > 0) return new() { new Effect(Kind.Reply, ChatSessions.NoCommandsFrame(request, refusal), tag) };
        _reload = (request, tag, Described());
        _resuming = true;
        return new() { Call("session/resume", new { sessionId = _session, cwd = _cwd, mcpServers = Array.Empty<object>() }, new Pending("commands", request, tag)) };
    }

    /// <summary>The commands the agent last said, each with what it says of it.</summary>
    Dictionary<string, string> Described()
    {
        var known = new Dictionary<string, string>(StringComparer.Ordinal);
        using var doc = JsonDocument.Parse(_commands);
        foreach (var c in doc.RootElement.EnumerateArray()) known[Text(c, "name")] = Text(c, "description") + "\n" + Text(c, "hint");
        return known;
    }

    /// <summary>The protocol has no rename, so the name is kept by the conversation here (<see cref="IChatNames"/>) and wins over what the agent calls it.</summary>
    public List<Effect> Rename(string request, string name, string tag, HostRecord record)
    {
        string refusal = _session.Length == 0 ? "There is no conversation to name yet."
            : _loading != null ? "The session is already changing."
            : !_names.Set(_session, name) ? "The name could not be saved." : "";
        if (refusal.Length > 0) return new() { new Effect(Kind.Reply, ChatSessions.NotRenamedFrame(request, refusal), tag) };
        var effects = new List<Effect>();
        _given = name;
        _titled = true;
        Title(name, record, effects);
        effects.Add(new Effect(Kind.Reply, ChatSessions.RenamedFrame(request, name), tag));
        return effects;
    }

    /// <summary>
    /// The conversation before the message a viewer names (the oldest it shows), as much as makes a
    /// page. Nothing when the message is not known, or is the first there is.
    /// </summary>
    public List<Effect> History(string request, string uuid, string tag)
    {
        int before = uuid.Length > 0 ? _logShape.FindIndex(s => s.Id == uuid) : -1, start = Math.Max(before, 0);
        long size = 0;
        while (start > 0 && before - start < PageLines && (start == before || size + _log[start - 1].Length + 1 <= PageBytes)) size += _log[--start].Length + 1;
        start = Whole(start, before);
        var lines = before > 0 ? _log.GetRange(start, before - start) : new List<byte[]>();
        return new() { new Effect(Kind.Reply, ChatStream.HistoryFrame(new ChatTranscript.Page(lines, before > 0 && start > 0 ? start : -1), request), tag) };
    }

    // ---- from the agent ----

    public List<Effect> FromCli(JsonElement msg, HostRecord record, DateTime now) => Logged(Told(msg, record, now), now);

    /// <summary>
    /// Where a page that was to start at <paramref name="start"/> has to start for a viewer to use it.
    /// A viewer asks for the page before the first message of the conversation itself that it shows,
    /// so a page that holds none would be asked for again and again; and it shows a subagent's line
    /// only under a call it has, so the page takes in the call of every such line in it. That can
    /// make it longer than a page is meant to be: as long as the subagent's work.
    /// </summary>
    int Whole(int start, int before)
    {
        for (bool moved = true; moved && start > 0;)
        {
            moved = false;
            var here = new HashSet<string>(StringComparer.Ordinal);
            for (int i = start; i < before; i++) here.Add(_logShape[i].Id);
            var asked = new HashSet<string>(StringComparer.Ordinal);
            for (int i = start; i < before; i++)
            {
                string under = _logShape[i].Under;
                if (under.Length == 0 || here.Contains(under) || !asked.Add(under)) continue;
                int call = _logShape.FindLastIndex(start - 1, start, s => s.Id == under);
                if (call < 0) continue;
                start = call;
                moved = true;
                break;
            }
            while (start > 0 && !_logShape[start].Top)
            {
                start--;
                moved = true;
            }
        }
        return start;
    }

    /// <summary>
    /// What is about to be kept is given its time and remembered, in the order it is kept. A message
    /// with no time of its own is being said now; one read back from an earlier process keeps what
    /// it has.
    /// </summary>
    List<Effect> Logged(List<Effect> effects, DateTime now)
    {
        for (int i = 0; i < effects.Count; i++)
        {
            var effect = effects[i];
            if (effect.Kind == Kind.Reset)
            {
                _log.Clear();
                _logShape.Clear();
                _logBytes = 0;
                foreach (var line in _opening ?? effect.Seed!.Lines) Remember(line);
                _opening = null;
            }
            else if (effect.Kind == Kind.Durable)
            {
                byte[] line = ChatLines.StampedNow(effect.Data, now);
                effects[i] = effect with { Data = line };
                Remember(line);
            }
        }
        return effects;
    }

    void Remember(byte[] line)
    {
        _log.Add(line);
        _logShape.Add(Shape(line));
        _logBytes += line.Length;
        int gone = 0;
        while (_logBytes > LogMost && gone < _log.Count - 1) _logBytes -= _log[gone++].Length;
        if (gone == 0) return;
        _log.RemoveRange(0, gone);
        _logShape.RemoveRange(0, gone);
    }

    /// <summary>A line's id, the call it is under (a subagent's line, or word of the subagent's task), and whether it is a message of the conversation itself.</summary>
    static (string Id, string Under, bool Top) Shape(byte[] line)
    {
        try
        {
            using var doc = JsonDocument.Parse(line);
            var root = doc.RootElement;
            string type = Text(root, "type"), under = Text(root, "parent_tool_use_id");
            if (under.Length == 0 && type == "system") under = Text(root, "tool_use_id");
            return (Text(root, "uuid"), under, type is "user" or "assistant" && under.Length == 0);
        }
        catch (JsonException) { return ("", "", false); }
    }

    List<Effect> Told(JsonElement msg, HostRecord record, DateTime now)
    {
        var effects = new List<Effect>();
        EndTail(record, now, effects);
        if (msg.ValueKind != JsonValueKind.Object) return effects;
        bool hasId = Get(msg, "id", out var id) && id.ValueKind is JsonValueKind.Number or JsonValueKind.String;
        string method = Text(msg, "method");
        if (!Get(msg, "params", out var p)) p = default;
        if (method.Length == 0)
        {
            if (hasId && id.ValueKind == JsonValueKind.Number && id.TryGetInt64(out long answered) && _pending.Remove(answered, out var pending)) Answered(pending, msg, record, now, effects);
            return effects;
        }
        if (hasId)
        {
            if (method == "session/request_permission" && Text(p, "sessionId") == _session) Asked(id, p, record, now, effects);
            // About a conversation that is not the one shown here (OpenCode's child sessions): nobody to put it to.
            else if (method == "session/request_permission") effects.Add(Answer(id, new { outcome = new { outcome = "cancelled" } }));
            else if (method == "elicitation/create" && Text(p, "mode") == "form")
            {
                string sid = Text(p, "sessionId");
                if (_loading != null && sid == _loading) _deferredElicit.Add((id.Clone(), p.Clone()));
                else if (sid == _session) Elicited(id, p, record, now, effects);
                else effects.Add(Answer(id, new { action = "cancel" }));
            }
            // Anything else the agent asks of its client (a file to read, a terminal to run, URL elicitation) was never offered.
            else effects.Add(new Effect(Kind.ToCli, JsonSerializer.SerializeToUtf8Bytes(new { jsonrpc = "2.0", id, error = new { code = -32601, message = $"Session Deck does not handle {method}" } })));
            return effects;
        }
        if (method != "session/update" || !Get(p, "update", out var update)) return effects;
        string about = Text(p, "sessionId");
        bool replay = _loading != null && about == _loading;
        if (!replay && about != _session) return effects;
        // Only the conversation itself is replayed: its name, its settings and its context use are said as they are now.
        if (!replay && _tailing && Text(update, "sessionUpdate") is "agent_message_chunk" or "agent_thought_chunk" or "user_message_chunk" or "tool_call" or "tool_call_update" or "plan")
        {
            _tailAt = now;
            replay = true;
        }
        Update(update, replay, record, now, effects);
        return effects;
    }

    void Update(JsonElement update, bool replay, HostRecord record, DateTime now, List<Effect> effects)
    {
        string kind = Text(update, "sessionUpdate");
        if (!replay) Heard(kind, update, record, now, effects);
        switch (kind)
        {
            case "agent_message_chunk": Chunk("text", update, replay, effects); break;
            case "agent_thought_chunk": Chunk("thinking", update, replay, effects); break;
            // What was said to the agent is shown when it is sent; said back, it is only news while the past is replayed.
            case "user_message_chunk": if (replay) Chunk("user", update, replay, effects); break;
            case "tool_call":
            case "tool_call_update":
                Flush(replay, effects);
                Tooled(update, replay, record, now, effects);
                break;
            case "plan":
            {
                Flush(replay, effects);
                if (Get(update, "entries", out var entries) && entries.ValueKind == JsonValueKind.Array)
                {
                    var steps = new List<object>();
                    foreach (var entry in entries.EnumerateArray())
                    {
                        string stepTitle = Text(entry, "content");
                        if (stepTitle.Length == 0) stepTitle = Text(entry, "title");
                        if (stepTitle.Length == 0) continue;
                        string status = Text(entry, "status") switch
                        {
                            "in_progress" or "inProgress" => "in_progress",
                            "completed" or "done" => "done",
                            "failed" => "failed",
                            "skipped" => "skipped",
                            _ => "pending",
                        };
                        steps.Add(new { title = stepTitle, status });
                    }
                    Keep(Line(new Dictionary<string, object?> { ["type"] = "system", ["subtype"] = "plan_steps", ["explanation"] = "", ["steps"] = steps }, replay), replay, effects);
                }
                break;
            }
            case "available_commands_update":
                if (Get(update, "availableCommands", out var commands) && commands.ValueKind == JsonValueKind.Array)
                {
                    _commands = JsonSerializer.Serialize(commands.EnumerateArray().Where(c => Text(c, "name").Length > 0)
                        .Select(c => new { name = Text(c, "name"), description = Text(c, "description"), hint = Get(c, "input", out var input) ? Text(input, "hint") : "" }));
                    Catalog(effects);
                    if (_reload is { } asked)
                    {
                        _reload = null;
                        var known = Described();
                        effects.Add(new Effect(Kind.Reply, ChatSessions.CommandsFrame(asked.Request, known.Count,
                            known.Keys.Where(n => !asked.Before.ContainsKey(n)).OrderBy(n => n, StringComparer.Ordinal),
                            asked.Before.Keys.Where(n => !known.ContainsKey(n)).OrderBy(n => n, StringComparer.Ordinal),
                            known.Where(c => asked.Before.TryGetValue(c.Key, out var was) && was != c.Value).Select(c => c.Key).OrderBy(n => n, StringComparer.Ordinal)), asked.Tag));
                    }
                }
                break;
            case "usage_update":
            {
                // How full the context is, as the agent counts it (Antigravity and OpenCode both say `used` of `size`).
                if (!Get(update, "used", out var u) || u.ValueKind != JsonValueKind.Number || !u.TryGetInt64(out long used) || used < 0) break;
                long size = Get(update, "size", out var z) && z.ValueKind == JsonValueKind.Number && z.TryGetInt64(out long all) && all > 0 ? all : 0;
                // Said while a conversation is replayed, it is about the one being opened, not the one still shown.
                if (replay) (_replayUsed, _replayWindow) = (used, size);
                else (record.ContextTokens, record.ContextWindow) = (used, size);
                break;
            }
            case "session_info_update":
                if (Text(update, "title") is not { Length: > 0 } title) break;
                // Said while a conversation is replayed, it names the one being opened, not the one still shown.
                if (replay) { if (_loading != null) _titles[_loading] = title; }
                else if (_given.Length == 0) { _titled = true; Title(title, record, effects); }
                else _titles[_session] = title;
                break;
            case "config_option_update":
                if (Get(update, "configOptions", out var options)) { Configure(options, record); Catalog(effects); effects.Add(Frame(SettingsFrame())); }
                break;
            case "current_mode_update":
                if (OptionOf("mode") is { } mode && Text(update, "currentModeId") is { Length: > 0 } now2)
                {
                    _options = _options.Select(o => o == mode ? o with { Current = now2 } : o).ToList();
                    record.PermissionMode = now2;
                    effects.Add(Frame(SettingsFrame()));
                }
                break;
        }
    }

    /// <summary>
    /// A replayed conversation with the times its messages were said, where the agent keeps them:
    /// Antigravity replays none and writes one for every step to disk (<see cref="AgyTimes"/>).
    /// What it keeps is its own business and can change, so anything unexpected leaves the lines as they came.
    /// </summary>
    List<byte[]> Timed(List<byte[]> lines, string session)
    {
        if (_provider != "Agy" || lines.Count == 0) return lines;
        try { return AgyTimes.Stamp(lines, _disk.Steps(session)); }
        catch (Exception e) when (e is JsonException or InvalidOperationException or FormatException or ArgumentException) { return lines; }
    }

    // ---- text: chunks with no end mark ----

    void Chunk(string kind, JsonElement update, bool replay, List<Effect> effects)
    {
        string text = Get(update, "content", out var content) ? Text(content, "text") : "", id = Text(update, "messageId");
        // A message is whole when something else follows it: another kind of thing, or a chunk of another message.
        if (_runKind.Length > 0 && (_runKind != kind || (id.Length > 0 && _runId.Length > 0 && id != _runId))) Flush(replay, effects);
        if (_runKind.Length == 0)
        {
            _runKind = kind;
            _runId = id;
            if (!replay) effects.Add(Live(new { type = "stream_event", @event = new { type = "content_block_start", content_block = new { type = kind } }, parent_tool_use_id = (string?)null }));
        }
        if (text.Length == 0) return;
        _run.Append(text);
        if (replay) return;
        object delta = kind == "text" ? new { type = "text_delta", text } : new { type = "thinking_delta", thinking = text };
        effects.Add(Live(new { type = "stream_event", @event = new { type = "content_block_delta", delta }, parent_tool_use_id = (string?)null }));
    }

    void EndRun()
    {
        _run.Clear();
        _runKind = _runId = "";
    }

    /// <summary>What has been said so far becomes a line of the conversation.</summary>
    void Flush(bool replay, List<Effect> effects)
    {
        if (_runKind.Length == 0) return;
        bool given = _runId.Length > 0;
        string kind = _runKind, text = _run.ToString(), id = given ? _runId + (kind == "thinking" ? ":t" : "") : (kind == "user" ? "u-" : "a-") + ++_made;
        EndRun();
        // Said now, even nothing at all is kept: viewers were told a message began, and only a line ends it for them.
        if (text.Trim().Length == 0 && replay) return;
        // A message the agent gave an id can be kept in two parts (said, a pause, said on).
        if (given && !_lineIds.Add(id)) id += "." + ++_made;
        byte[] line = kind switch
        {
            "user" => UserLine(id, JsonSerializer.SerializeToElement(new[] { new { type = "text", text } }), replay),
            "thinking" => Assistant(id, new { type = "thinking", thinking = text.Trim() }, replay),
            _ => Assistant(id, new { type = "text", text }, replay),
        };
        Keep(line, replay, effects);
    }

    void Keep(byte[] line, bool replay, List<Effect> effects)
    {
        if (replay) (_loading == null && _tailing ? _tail : _replay).Add(line);
        else effects.Add(new Effect(Kind.Durable, line));
    }

    // ---- subagents ----

    /// <summary>Antigravity's call that starts a subagent.</summary>
    const string Spawn = "invoke_subagent";
    const string Workflow = "run_workflow";
    /// <summary>What a subagent with no role of its own is called.</summary>
    const string NoRole = "Subagent";
    const string Killed = "SUBAGENT_STATE_KILLED";

    /// <summary>
    /// A subagent the open conversation started in this process, under the call that started it.
    /// Antigravity ends a call that starts one at once and says no more of it over the protocol;
    /// what the subagent does is read from its transcript on disk (<see cref="AgyWatch"/>) and
    /// shown as a Claude subagent's work is: lines under the call, and a task that is running
    /// until the subagent has had its say. Its file never says it is done (it stays alive to be
    /// spoken to again), so it is over when its last step is words with no call: the end of a turn.
    /// </summary>
    sealed class Helper
    {
        public string Id = "", Call = "", Tag = "", Role = "", Last = "";
        public int Uses, Made;
        /// <summary>Its turn has ended, or it was killed.</summary>
        public bool Over;
        /// <summary>Viewers have been told it is at work, and not yet that it stopped.</summary>
        public bool Told;
        public bool FromWorkflow;
        public DateTime HeardAt;
        public readonly Queue<string> Open = new();
    }

    /// <summary>The calls of this process that started a subagent not yet seen on disk, oldest first.</summary>
    readonly List<(string Call, DateTime At)> _spawns = new();
    /// <summary>Active <c>run_workflow</c> calls that can fan out to multiple child subagents on disk.</summary>
    readonly List<string> _workflows = new();
    /// <summary>Subagents seen on disk with no call yet to put them under, and what they have done meanwhile.</summary>
    readonly List<(AgySubagent Subagent, List<AgyStep> Steps, DateTime At)> _unclaimed = new();
    /// <summary>Subagents no call asked for in time: not this conversation's to show, whatever is called for later.</summary>
    readonly HashSet<string> _strangers = new(StringComparer.Ordinal);

    /// <summary>
    /// How long a call and a subagent wait for each other. Measured: the subagent's file is there 0.1
    /// to 1.6 s after its call is announced. A call nothing came for in this long started nothing, and
    /// a subagent no call came for was not started here; without the limit either would be paired with
    /// the next of the other kind, and every pairing after it would be off by one.
    /// </summary>
    internal static readonly TimeSpan SpawnWait = TimeSpan.FromSeconds(60);
    readonly Dictionary<string, Helper> _helpers = new(StringComparer.Ordinal);

    /// <summary>
    /// How long a subagent that has not ended its turn is taken to be at work with nothing new on
    /// disk. A step is written when it ends, so a long command is silence; and a subagent whose
    /// process died is silence for ever.
    /// </summary>
    internal static readonly TimeSpan HelperQuiet = TimeSpan.FromMinutes(30);

    bool Helping(DateTime now) => _helpers.Values.Any(h => !h.Over && now - h.HeardAt < HelperQuiet);

    /// <summary>The open conversation's subagents are no longer followed: it is another conversation now, or none.</summary>
    void Alone()
    {
        _helpers.Clear();
        _spawns.Clear();
        _workflows.Clear();
        _unclaimed.Clear();
        _strangers.Clear();
        _posted = long.MinValue;
        _roster = "";
        _members = new List<AgyMember>();
    }

    /// <summary>What the open conversation's subagents wrote to disk since the last look.</summary>
    public List<Effect> Outside(AgyNews news, HostRecord record, DateTime now) => Logged(Seen(news, record, now), now);

    List<Effect> Seen(AgyNews news, HostRecord record, DateTime now)
    {
        var effects = new List<Effect>();
        if (news.Conversation != _session) return effects;
        bool reported = false;
        foreach (var one in news.Subagents)
        {
            if (_helpers.TryGetValue(one.Subagent.Id, out var helper))
            {
                bool was = helper.Over;
                foreach (var line in Walked(helper, one.Steps, one.Subagent.State, now, history: false)) effects.Add(new Effect(Kind.Durable, line));
                reported |= !was && helper.Over && one.Subagent.State != Killed;
                continue;
            }
            if (_strangers.Contains(one.Subagent.Id)) continue;
            int waiting = _unclaimed.FindIndex(u => u.Subagent.Id == one.Subagent.Id);
            if (waiting >= 0)
            {
                _unclaimed[waiting].Steps.AddRange(one.Steps);
                _unclaimed[waiting] = (one.Subagent, _unclaimed[waiting].Steps, _unclaimed[waiting].At);
            }
            else _unclaimed.Add((one.Subagent, new List<AgyStep>(one.Steps), now));
        }
        Claim(now, effects);
        if (news.Swarm is { } swarm) foreach (var line in Swarmed(swarm, history: false)) effects.Add(new Effect(Kind.Durable, line));
        // A subagent that has had its say has reported to the agent, which goes on from there (measured: it speaks
        // within seconds, and can be a second behind the subagent's last words): the session is at work, not done.
        if (reported && !_prompting && !_unasked)
        {
            _unasked = true;
            _heardAt = now;
            effects.Add(Working());
            Status(record, "busy", now);
        }
        Settle(record, now);
        return effects;
    }

    /// <summary>
    /// Puts each subagent seen on disk under the call that started it: the oldest call still without
    /// one, since the agent starts them in the order it calls for them. A call that names a role is
    /// only given a subagent of that role, so one that is not this conversation's to show is never
    /// put under a call that did not start it.
    /// </summary>
    void Claim(DateTime now, List<Effect> effects)
    {
        _spawns.RemoveAll(s => now - s.At > SpawnWait);
        for (int i = 0; i < _unclaimed.Count; i++)
        {
            var (subagent, steps, seen) = _unclaimed[i];
            if (now - seen > SpawnWait)
            {
                _strangers.Add(subagent.Id);
                _unclaimed.RemoveAt(i--);
                continue;
            }
            int call = _spawns.FindIndex(s => _tools.TryGetValue(s.Call, out var tool) && tool.Shown && (RoleOf(tool).Length == 0 || subagent.Role.Length == 0 || RoleOf(tool) == subagent.Role));
            string parentCall;
            bool fromWorkflow = false;
            if (call >= 0)
            {
                parentCall = _spawns[call].Call;
                _spawns.RemoveAt(call);
            }
            else if (ActiveWorkflow() is { Length: > 0 } wfCall)
            {
                parentCall = wfCall;
                fromWorkflow = true;
            }
            else continue;
            var helper = new Helper { Id = subagent.Id, Call = parentCall, Tag = "sub-" + subagent.Id[..8], Role = subagent.Role.Length > 0 ? subagent.Role : NoRole, FromWorkflow = fromWorkflow, HeardAt = now };
            _unclaimed.RemoveAt(i--);
            _helpers[subagent.Id] = helper;
            foreach (var line in Walked(helper, steps, subagent.State, now, history: false)) effects.Add(new Effect(Kind.Durable, line));
        }
    }

    string ActiveWorkflow()
    {
        for (int i = _workflows.Count - 1; i >= 0; i--)
        {
            string id = _workflows[i];
            if (_tools.TryGetValue(id, out var t) && t.Shown && !t.Done) return id;
            _workflows.RemoveAt(i);
        }
        return "";
    }

    static string RoleOf(Tool tool) =>
        tool.Input.ValueKind == JsonValueKind.Object && tool.Input.TryGetProperty("Role", out var role) && role.ValueKind == JsonValueKind.String ? role.GetString() ?? "" : "";

    /// <summary>
    /// A subagent's steps as lines under the call that started it, with the task lines that say it
    /// is at work, how far along, and that it has stopped. Its thinking and the messages it is sent
    /// are not shown: what it says and does is.
    /// </summary>
    List<byte[]> Walked(Helper helper, IReadOnlyList<AgyStep> steps, string state, DateTime now, bool history)
    {
        var lines = new List<byte[]>();
        bool moved = false;
        foreach (var step in steps)
        {
            helper.HeardAt = now;
            byte[] At(byte[] line) => history && step.At is { } when ? ChatLines.Stamped(line, new DateTimeOffset(DateTime.SpecifyKind(when, DateTimeKind.Utc))) : line;
            if (step.Type == AgyStep.Planner)
            {
                bool said = step.Content.Trim().Length > 0;
                // The agent speaks again once every call of its last step has come back: one still open then never will.
                helper.Open.Clear();
                if (said) lines.Add(At(Assistant($"{helper.Tag}-{++helper.Made}", new { type = "text", text = step.Content }, history, helper.Call)));
                foreach (var made in step.Calls)
                {
                    // A call the pane has no reading for is told by the first thing it was given (a message's words).
                    string about = made.Args.Values.FirstOrDefault(v => v.Length > 0) ?? "";
                    var tool = new Tool { Id = $"{helper.Tag}-{++helper.Made}", Name = made.Name, Title = about.Length > 120 ? about[..120] : about, Kind = KindOf(made.Name), Input = JsonSerializer.SerializeToElement(made.Args) };
                    var input = Input(tool);
                    helper.Open.Enqueue(tool.Id);
                    helper.Uses++;
                    string stepBrief = (NameOfTool(tool) + " " + Brief(input)).Trim();
                    helper.Last = helper.FromWorkflow ? $"{helper.Role}: {stepBrief}" : stepBrief;
                    lines.Add(At(Assistant(tool.Id, new { type = "tool_use", id = tool.Id, name = NameOfTool(tool), input }, history, helper.Call)));
                    moved = true;
                }
                helper.Over = said && step.Calls.Count == 0;
            }
            else
            {
                // Anything else is something it will answer: what a call came back with, or a message sent to it.
                helper.Over = false;
                if (step.Type != AgyStep.Outcome || helper.Open.Count == 0) continue;
                string id = helper.Open.Dequeue();
                lines.Add(At(Line(new Dictionary<string, object?>
                {
                    ["type"] = "user", ["uuid"] = id + ":r",
                    ["message"] = new { role = "user", content = new[] { new { type = "tool_result", tool_use_id = id, content = Unwrapped(step.Content), is_error = false } } },
                    ["parent_tool_use_id"] = helper.Call,
                }, history)));
                moved = true;
            }
        }
        if (state == Killed) helper.Over = true;
        // One that had already had its say when it was first seen is still shown as a task: begun, and over.
        if (!helper.Told && (!helper.Over || lines.Count > 0))
        {
            helper.Told = true;
            lines.Insert(0, TaskLine(helper, "task_started", history, new() { ["description"] = helper.Role, ["is_backgrounded"] = true }));
        }
        if (moved && helper.Told) lines.Add(TaskLine(helper, "task_progress", history, new() { ["description"] = helper.Last, ["usage"] = new { tool_uses = helper.Uses } }));
        if (helper.Over && helper.Told)
        {
            helper.Told = false;
            lines.Add(TaskLine(helper, "task_notification", history, new() { ["status"] = state == Killed ? "stopped" : "completed" }));
        }
        return lines;
    }

    static byte[] TaskLine(Helper helper, string subtype, bool history, Dictionary<string, object?> more)
    {
        var line = new Dictionary<string, object?> { ["type"] = "system", ["subtype"] = subtype, ["tool_use_id"] = helper.Call, ["task_id"] = helper.Id };
        foreach (var (name, value) in more) line[name] = value;
        return Line(line, history);
    }

    /// <summary>The names Antigravity's transcript gives its tools, as kinds the protocol would have said. Only the ones measured: any other keeps its own name.</summary>
    static string KindOf(string name) => name switch
    {
        "run_command" => "execute",
        "write_file" or "edit_file" => "edit",
        _ => "other",
    };

    /// <summary>The one thing a call was given that says what it is about.</summary>
    static string Brief(Dictionary<string, object?> input)
    {
        foreach (string name in new[] { "summary", "command", "file_path", "pattern", "url", "description" })
            if (input.TryGetValue(name, out var value) && value is string { Length: > 0 } said) return said.Length > 80 ? said[..80] : said;
        return "";
    }

    /// <summary>What a step came back with, without the lines Antigravity heads it with (when it began and ended, repeated).</summary>
    static string Unwrapped(string content)
    {
        const string output = "\nCommand output:\n";
        int at = content.StartsWith("Created At:", StringComparison.Ordinal) ? content.IndexOf(output, StringComparison.Ordinal) : -1;
        if (at >= 0) return content[(at + output.Length)..];
        int start = 0;
        while (start < content.Length)
        {
            int end = content.IndexOf('\n', start);
            string line = end < 0 ? content[start..] : content[start..end];
            if (!line.StartsWith("Created At:", StringComparison.Ordinal) && !line.StartsWith("Completed At:", StringComparison.Ordinal)) break;
            start = end < 0 ? content.Length : end + 1;
        }
        return content[start..];
    }

    /// <summary>
    /// A replayed conversation with what its subagents did put under the calls that started them,
    /// read from disk. Only when every such call has its subagent and each is of the role its call
    /// named: otherwise which belongs to which is a guess, and the replay stays as it came. They
    /// belong to a process that is gone, so none is shown as still at work.
    /// </summary>
    List<byte[]> Helped(List<byte[]> lines, string session)
    {
        if (_provider != "Agy" || lines.Count == 0) return lines;
        try
        {
            var subagents = _disk.Subagents(session);
            if (subagents.Count == 0) return lines;
            var calls = new List<(int Line, string Id, string Role)>();
            var ids = new List<string>(lines.Count);
            for (int i = 0; i < lines.Count; i++)
            {
                using var doc = JsonDocument.Parse(lines[i]);
                var root = doc.RootElement;
                ids.Add(Text(root, "uuid"));
                if (Text(root, "type") != "assistant" || !Get(root, "message", out var message) || !Get(message, "content", out var content) || content.ValueKind != JsonValueKind.Array) continue;
                foreach (var block in content.EnumerateArray())
                    if (Text(block, "type") == "tool_use" && Text(block, "name") == "Agent" && Text(block, "id") is { Length: > 0 } id)
                        calls.Add((i, id, Get(block, "input", out var input) ? Text(input, "description") : ""));
            }
            if (calls.Count != subagents.Count) return lines;
            for (int k = 0; k < calls.Count; k++)
                if (subagents[k].Role.Length > 0 && calls[k].Role != NoRole && calls[k].Role != subagents[k].Role) return lines;

            var after = new Dictionary<int, int>();
            for (int k = 0; k < calls.Count; k++)
            {
                int at = calls[k].Line;
                for (int j = at + 1; j < lines.Count && j <= at + 64; j++)
                    if (ids[j] == calls[k].Id + ":r") { at = j; break; }
                after[at] = k;
            }
            var with = new List<byte[]>(lines.Count);
            for (int i = 0; i < lines.Count; i++)
            {
                with.Add(lines[i]);
                if (!after.TryGetValue(i, out int which)) continue;
                var subagent = subagents[which];
                var helper = new Helper { Id = subagent.Id, Call = calls[which].Id, Tag = "sub-" + subagent.Id[..8], Role = subagent.Role.Length > 0 ? subagent.Role : NoRole };
                with.AddRange(Walked(helper, _disk.Steps(subagent.Id), subagent.State, DateTime.MinValue, history: true));
                if (helper.Told) with.Add(TaskLine(helper, "task_notification", true, new() { ["status"] = "stopped" }));
            }
            return with;
        }
        catch (Exception e) when (e is JsonException or InvalidOperationException or FormatException or ArgumentException) { return lines; }
    }


    long _posted = long.MinValue;
    string _roster = "";
    List<AgyMember> _members = new();

    /// <summary>
    /// Only a member this process has seen write: after a restart a member's transcript still ends mid-turn, and
    /// nothing runs it until a post names it (Antigravity's <c>native_swarm</c> skill: "stopped: not loaded, e.g. after a restart").
    /// </summary>
    bool Swarming(DateTime now) => _members.Any(m => m.State == AgySwarmReader.Working && m.HeardAt is { } heard && now - heard < HelperQuiet);

    List<byte[]> Swarmed(AgySwarmNews swarm, bool history)
    {
        var lines = new List<byte[]>();
        if (swarm.Members != null)
        {
            _members = swarm.Members.ToList();
            var roster = RosterOf(swarm.Title, swarm.Members);
            string shown = JsonSerializer.Serialize(roster);
            if (shown != _roster)
            {
                _roster = shown;
                lines.Add(Line(roster, history));
            }
        }
        foreach (var post in swarm.Posts.OrderBy(p => p.Seq))
        {
            if (post.Seq <= _posted) continue;
            _posted = post.Seq;
            lines.Add(PostLine(post, history));
        }
        return lines;
    }

    static Dictionary<string, object?> RosterOf(string title, IEnumerable<AgyMember> members) => new()
    {
        ["type"] = "system", ["subtype"] = "swarm_roster", ["title"] = title,
        ["members"] = members.Select(m => new { name = m.Name, role = m.Role, state = m.State, activity = m.Activity, steps = m.Steps, failed = m.Failed }).ToArray(),
    };

    static byte[] PostLine(AgyPost post, bool history)
    {
        var line = new Dictionary<string, object?> { ["type"] = "system", ["subtype"] = "swarm_post", ["seq"] = post.Seq, ["agent"] = post.Agent, ["text"] = post.Text };
        if (post.At is { } at) line["timestamp"] = at.ToString("yyyy-MM-dd'T'HH:mm:ss.fff'Z'", CultureInfo.InvariantCulture);
        return Line(line, history);
    }

    /// <summary>
    /// Antigravity answers <c>session/load</c> before a long replay is over, so the newest of the conversation (the
    /// call that set the swarm up among it) can be still to come: what would go after the last line replayed by then
    /// is placed once the rest has come (<see cref="EndTail"/>).
    /// </summary>
    (byte[]? Roster, List<(AgyPost Post, byte[] Line)> Posts, string Call)? _swarmLate;

    List<byte[]> WithSwarm(List<byte[]> lines, string session, out byte[]? roster)
    {
        roster = null;
        _swarmLate = null;
        if (_provider != "Agy" || _disk.Swarm(session) is not { } swarm) return lines;
        var posts = swarm.Posts.DistinctBy(p => p.Seq).OrderBy(p => p.Seq).ToList();
        if (posts.Count > 0) _posted = posts[^1].Seq;
        byte[]? rosterLine = null;
        if (swarm.Members != null)
        {
            _members = swarm.Members.ToList();
            var line = RosterOf(swarm.Title, swarm.Members);
            _roster = JsonSerializer.Serialize(line);
            rosterLine = Line(line, true);
        }
        if (posts.Count == 0 && rosterLine == null) return lines;
        var placed = Placed(lines, rosterLine, posts.Select(p => (p, PostLine(p, true))).ToList(), "", keepEnd: false);
        if (placed.Roster != null || placed.Posts.Count > 0) _swarmLate = (placed.Roster, placed.Posts, placed.Call);
        if (rosterLine != null && placed.Roster == null) roster = rosterLine;
        return placed.With;
    }

    /// <summary>Unless <paramref name="keepEnd"/>, what would go after the last line is handed back instead of placed.</summary>
    static (List<byte[]> With, byte[]? Roster, List<(AgyPost Post, byte[] Line)> Posts, string Call) Placed(List<byte[]> lines, byte[]? roster, List<(AgyPost Post, byte[] Line)> posts, string call, bool keepEnd)
    {
        var shape = new List<(bool Top, DateTime? At)>(lines.Count);
        int setUp = -1;
        for (int i = 0; i < lines.Count; i++)
        {
            using var doc = JsonDocument.Parse(lines[i]);
            var root = doc.RootElement;
            var (id, _, top) = Shape(lines[i]);
            DateTime? at = DateTime.TryParse(Text(root, "timestamp"), CultureInfo.InvariantCulture, DateTimeStyles.AdjustToUniversal | DateTimeStyles.AssumeUniversal, out var when) ? when : null;
            shape.Add((top, at));
            if (setUp >= 0) continue;
            if (call.Length > 0)
            {
                setUp = id == call + ":r" ? i + 1 : i;
                continue;
            }
            if (top && Text(root, "type") == "assistant" && Get(root, "message", out var message) && Get(message, "content", out var content) && content.ValueKind == JsonValueKind.Array)
                foreach (var block in content.EnumerateArray())
                    if (call.Length == 0 && Text(block, "type") == "tool_use" && Text(block, "name") == "Swarm") call = Text(block, "id");
        }
        if (setUp < 0 && call.Length > 0) setUp = lines.Count;

        var slots = new List<byte[]>?[lines.Count + 1];
        var places = new List<int>(posts.Count);
        int from = Math.Max(setUp, 0);
        foreach (var (post, _) in posts)
        {
            int i = from;
            if (post.At is { } said) while (i < lines.Count && !(shape[i].Top && shape[i].At > said)) i++;
            else i = lines.Count;
            places.Add(from = i);
        }
        byte[]? rosterLeft = null;
        var postsLeft = new List<(AgyPost Post, byte[] Line)>();
        if (roster != null)
        {
            int at = setUp >= 0 ? setUp : places.Count > 0 ? places[0] : lines.Count;
            if (at == lines.Count && !keepEnd) rosterLeft = roster;
            else (slots[at] ??= new()).Add(roster);
        }
        for (int k = 0; k < posts.Count; k++)
        {
            if (places[k] == lines.Count && !keepEnd) postsLeft.Add(posts[k]);
            else (slots[places[k]] ??= new()).Add(posts[k].Line);
        }

        var with = new List<byte[]>(lines.Count + posts.Count + 1);
        for (int i = 0; i <= lines.Count; i++)
        {
            if (slots[i] is { } here) with.AddRange(here);
            if (i < lines.Count) with.Add(lines[i]);
        }
        return (with, rosterLeft, postsLeft, call);
    }

    // ---- tool calls ----

    Tool ToolOf(JsonElement call)
    {
        string id = Text(call, "toolCallId");
        if (!_tools.TryGetValue(id, out var tool)) _tools[id] = tool = new Tool { Id = id };
        if (Text(call, "title") is { Length: > 0 } title) tool.Title = title;
        if (Text(call, "kind") is { Length: > 0 } kind) tool.Kind = kind;
        if (Text(call, "name") is { Length: > 0 } name) tool.Name = name;
        if (Text(call, "status") is { Length: > 0 } status) tool.Status = status;
        // An update carries what changed: an empty input does not take back the one already given.
        if (Get(call, "rawInput", out var input) && input.ValueKind == JsonValueKind.Object && input.EnumerateObject().Any()) tool.Input = input.Clone();
        if (Get(call, "content", out var content) && content.ValueKind == JsonValueKind.Array && content.GetArrayLength() > 0) tool.Content = content.Clone();
        if (Get(call, "rawOutput", out var output) && output.ValueKind is JsonValueKind.Object or JsonValueKind.String) tool.Output = output.Clone();
        return tool;
    }

    void Tooled(JsonElement call, bool replay, HostRecord record, DateTime now, List<Effect> effects)
    {
        if (Text(call, "toolCallId").Length == 0) return;
        var tool = ToolOf(call);
        if (!replay) tool.Live = true;
        if (!replay && tool.Name == Spawn && !tool.Spawned)
        {
            tool.Spawned = true;
            _spawns.Add((tool.Id, now));
        }
        if (!replay && tool.Name == Workflow && !_workflows.Contains(tool.Id))
            _workflows.Add(tool.Id);
        bool ended = tool.Status is "completed" or "failed";
        // OpenCode announces a call before it knows what the call is ("shell", no command yet): it is shown once it runs.
        if (!tool.Shown && (ended || tool.Status == "in_progress")) Show(tool, replay, record, effects);
        if (!replay && tool.Shown && !ended) EmitLiveToolProgress(tool, effects);
        // A call that failed started nothing: the next subagent to show up is not its.
        if (ended && tool.Spawned && Failed(tool)) _spawns.RemoveAll(s => s.Call == tool.Id);
        if (ended && tool.Name == Workflow) _workflows.Remove(tool.Id);
        if (!replay && (tool.Spawned || tool.Name == Workflow) && _unclaimed.Count > 0) Claim(now, effects);
        if (!ended || tool.Done) return;
        tool.Done = true;
        // With no work going on, a command or timer that was being waited on and is over changes what the session is.
        if (!replay && !_prompting && !_unasked) Settle(record, now);
        // OpenCode runs a call it was waiting to ask about once an "always" given meanwhile covers it, and never
        // takes the question back: the card would stay up over a call that is over.
        foreach (var (key, asked) in _open.Where(o => o.Value.Tool == tool.Id).ToList())
        {
            _open.Remove(key);
            effects.Add(Answer(asked.Id, asked.IsElicit
                ? (object)new { action = "cancel" }
                : Failed(tool) ? new { outcome = new { outcome = "cancelled" } } : Chosen(asked.Options!, true, false)));
            effects.Add(Durable(new { type = "control_cancel_request", request_id = key }));
            if (_open.Count == 0)
            {
                if (_prompting || _unasked) Status(record, "busy", now);
                Next(record, now, effects);
            }
        }
        Keep(Line(new Dictionary<string, object?>
        {
            // Not the call's own id: a viewer names the oldest line it shows to ask for the page before it.
            ["type"] = "user", ["uuid"] = tool.Id + ":r",
            ["message"] = new { role = "user", content = new[] { new { type = "tool_result", tool_use_id = tool.Id, content = Result(tool), is_error = Failed(tool) } } },
            ["parent_tool_use_id"] = null,
        }, replay), replay, effects);
    }

    void Show(Tool tool, bool replay, HostRecord record, List<Effect> effects)
    {
        tool.Shown = true;
        tool.LastProgress = tool.Title;
        if (!replay) tool.At = record.StatusAt is { } since && _heardAt < since ? since : _heardAt;
        if (!replay) record.LastTool = NameOfTool(tool);
        Keep(Assistant(tool.Id, new { type = "tool_use", id = tool.Id, name = NameOfTool(tool), input = Input(tool) }, replay), replay, effects);
    }

    static void EmitLiveToolProgress(Tool tool, List<Effect> effects)
    {
        if (tool.Title.Length > 0 && tool.Title != tool.LastProgress)
        {
            tool.LastProgress = tool.Title;
            effects.Add(Live(new { type = "system", subtype = "tool_progress", tool_use_id = tool.Id, message = tool.Title }));
        }
        string text = ContentText(tool.Content);
        if (text.Length > 0 && text != tool.LastStreamed)
        {
            string delta = tool.LastStreamed.Length > 0 && text.StartsWith(tool.LastStreamed, StringComparison.Ordinal)
                ? text[tool.LastStreamed.Length..]
                : text;
            tool.LastStreamed = text;
            if (delta.Length > 0)
                effects.Add(Live(new { type = "system", subtype = "tool_output_delta", tool_use_id = tool.Id, delta }));
        }
    }

    static string ContentText(JsonElement content)
    {
        if (content.ValueKind != JsonValueKind.Array) return "";
        var parts = new List<string>();
        foreach (var part in content.EnumerateArray())
        {
            if (Text(part, "type") == "content" && Get(part, "content", out var inner) && Text(inner, "type") == "text" && Text(inner, "text") is { Length: > 0 } t)
                parts.Add(t);
            else if (Text(part, "type") == "text" && Text(part, "text") is { Length: > 0 } t2)
                parts.Add(t2);
        }
        return string.Join("\n", parts);
    }

    /// <summary>The agent's own name for a call is its implementation's ("run_command", "shell"); the protocol's kind says what it is to a reader.</summary>
    static string NameOfTool(Tool tool) => tool.Name == Spawn ? "Agent" : tool.Name == Workflow ? "Workflow" : tool.Name == AskTool ? "AskUserQuestion" : tool.Kind switch
    {
        "execute" => "Shell",
        "edit" => "Edit",
        "read" => "Read",
        "search" => "Search",
        "delete" => "Delete",
        "move" => "Move",
        "fetch" => "Fetch",
        "think" => "Think",
        // Its own name, as words: "send_message" is how the agent's code spells it.
        _ => tool.Name.Length > 0 ? char.ToUpperInvariant(tool.Name[0]) + tool.Name[1..].Replace('_', ' ') : tool.Title.Length > 0 ? tool.Title : "Tool",
    };

    /// <summary>
    /// What the call was given, under the names the pane reads. Each agent names its tools' inputs
    /// its own way (<c>CommandLine</c>, <c>command</c>; <c>Target</c>/<c>Replacement</c>,
    /// <c>oldString</c>/<c>newString</c>), so they are read by meaning, and an edit the agent
    /// describes only as a diff is read from the diff.
    /// </summary>
    static Dictionary<string, object?> Input(Tool tool)
    {
        string Raw(params string[] names)
        {
            if (tool.Input.ValueKind != JsonValueKind.Object) return "";
            foreach (var property in tool.Input.EnumerateObject())
                if (property.Value.ValueKind == JsonValueKind.String && names.Contains(property.Name, StringComparer.OrdinalIgnoreCase)) return property.Value.GetString() ?? "";
            return "";
        }
        bool Has(params string[] names) => tool.Input.ValueKind == JsonValueKind.Object && tool.Input.EnumerateObject().Any(p => p.Value.ValueKind == JsonValueKind.String && names.Contains(p.Name, StringComparer.OrdinalIgnoreCase));

        // A subagent's call reads as Claude's does: who it is, and what it was asked.
        if (tool.Name == Spawn) return new() { ["description"] = Raw("Role") is { Length: > 0 } role ? role : NoRole, ["prompt"] = Raw("Prompt"), ["subagent_type"] = Raw("TypeName") };
        if (tool.Name == Workflow)
        {
            var wf = new Dictionary<string, object?> { ["description"] = Raw("Description") is { Length: > 0 } desc ? desc : tool.Title };
            if (Raw("ScriptPath") is { Length: > 0 } sp) wf["file_path"] = sp;
            return wf;
        }
        if (tool.Name == AskTool && AskInput(tool.Input) is { } asked) return asked;
        string command = Raw("command", "CommandLine", "cmd"), path = Raw("path", "file_path", "filePath", "AbsolutePath", "TargetFile", "file");
        if (command.Length > 0)
        {
            // Antigravity says what each command is for (`toolSummary`). It goes out under a name of its own, not as
            // Claude's `description`: the pane shows this one on the row, and Claude's rows keep showing the command.
            string summary = Raw("toolSummary").Trim();
            return summary.Length > 0 ? new() { ["command"] = command, ["summary"] = summary } : new() { ["command"] = command };
        }
        if (Has("oldString", "old_string", "Target", "oldText") && Has("newString", "new_string", "Replacement", "newText"))
            return new() { ["file_path"] = path, ["old_string"] = Raw("oldString", "old_string", "Target", "oldText"), ["new_string"] = Raw("newString", "new_string", "Replacement", "newText") };
        if (path.Length > 0 && Has("content", "CodeContent", "text")) return new() { ["file_path"] = path, ["content"] = Raw("content", "CodeContent", "text") };
        if (tool.Content.ValueKind == JsonValueKind.Array)
            foreach (var part in tool.Content.EnumerateArray())
                if (Text(part, "type") == "diff")
                    return new() { ["file_path"] = Text(part, "path") is { Length: > 0 } changed ? changed : path, ["old_string"] = Text(part, "oldText"), ["new_string"] = Text(part, "newText") };
        if (path.Length > 0) return new() { ["file_path"] = path };
        if (Raw("pattern", "query", "Query", "SearchPattern") is { Length: > 0 } pattern) return new() { ["pattern"] = pattern };
        if (Raw("url", "Url") is { Length: > 0 } url) return new() { ["url"] = url };
        return new() { ["description"] = tool.Title };
    }

    /// <summary>What the call came back with: its text content, else whatever the agent calls its output.</summary>
    static string Result(Tool tool)
    {
        var parts = new List<string>();
        if (tool.Content.ValueKind == JsonValueKind.Array)
            foreach (var part in tool.Content.EnumerateArray())
                if (Text(part, "type") == "content" && Get(part, "content", out var inner) && Text(inner, "text") is { Length: > 0 } text) parts.Add(text);
        string output = parts.Count > 0 ? string.Join("\n", parts) : tool.Output.ValueKind == JsonValueKind.String ? tool.Output.GetString() ?? "" : Text(tool.Output, "output");
        // Antigravity wraps a command's output in a header of its own (when it started, when it ended, how it exited),
        // in the text it shows as much as in what it calls the output.
        int at = output.StartsWith("Created At:", StringComparison.Ordinal) ? output.IndexOf("\nCommand output:\n", StringComparison.Ordinal) : -1;
        return at >= 0 ? output[(at + "\nCommand output:\n".Length)..] : output;
    }

    /// <summary>A call the agent calls finished can still have failed: a command says so by how it exited.</summary>
    static bool Failed(Tool tool)
    {
        if (tool.Status == "failed") return true;
        if (tool.Output.ValueKind != JsonValueKind.Object) return false;
        foreach (string name in new[] { "exit_code", "exitCode" })
            if (Get(tool.Output, name, out var code) && code.ValueKind == JsonValueKind.Number && code.TryGetInt32(out int exit)) return exit != 0;
        return Get(tool.Output, "metadata", out var meta) && Get(meta, "exit", out var status) && status.ValueKind == JsonValueKind.Number && status.TryGetInt32(out int left) && left != 0;
    }

    void Asked(JsonElement id, JsonElement p, HostRecord record, DateTime now, List<Effect> effects)
    {
        if (!Get(p, "toolCall", out var call) || Text(call, "toolCallId").Length == 0) { effects.Add(Answer(id, new { outcome = new { outcome = "cancelled" } })); return; }
        Flush(false, effects);
        var tool = ToolOf(call);
        if (!tool.Shown) Show(tool, false, record, effects);
        var options = new List<(string Id, string Kind)>();
        bool always = false;
        if (Get(p, "options", out var offered) && offered.ValueKind == JsonValueKind.Array)
            foreach (var option in offered.EnumerateArray())
            {
                options.Add((Text(option, "optionId"), Text(option, "kind")));
                always |= Text(option, "kind") == "allow_always";
            }
        string key = RequestPrefix + id.GetRawText().Trim('"');
        _open[key] = new OpenRequest(id.Clone(), tool.Id, Options: options);
        // "Always" is whatever the agent means by it, and the protocol does not say what it covers: the rule is offered
        // without naming anything. OpenCode keeps it for the folder, past the session (measured, 2.2.6: a new session
        // there is not asked again).
        object[] remember = always
            ? new object[] { new { type = "addRules", rules = new[] { new { toolName = "" } }, behavior = "allow", destination = _provider == "OpenCode" ? "localSettings" : "session" } }
            : Array.Empty<object>();
        effects.Add(Durable(new
        {
            type = "control_request", request_id = key,
            request = new { subtype = "can_use_tool", tool_name = NameOfTool(tool), tool_use_id = tool.Id, description = "", input = Input(tool), permission_suggestions = remember },
        }));
        record.LastTool = NameOfTool(tool);
        record.LastEvent = "PermissionRequest";
        Status(record, "waiting", now);
    }

    /// <summary>An agent's <c>ask_question</c> call input turned into the <c>AskUserQuestion</c> shape the pane renders.</summary>
    static Dictionary<string, object?>? AskInput(JsonElement raw)
    {
        if (raw.ValueKind != JsonValueKind.Object || !Get(raw, "questions", out var list) || list.ValueKind != JsonValueKind.Array) return null;
        var questions = new List<object>();
        foreach (var item in list.EnumerateArray())
        {
            if (item.ValueKind != JsonValueKind.Object) continue;
            string q = Text(item, "question");
            bool multi = Get(item, "is_multi_select", out var ms) && ms.ValueKind == JsonValueKind.True
                || Get(item, "multiSelect", out var ms2) && ms2.ValueKind == JsonValueKind.True;
            var options = new List<object>();
            if (Get(item, "options", out var opts) && opts.ValueKind == JsonValueKind.Array)
            {
                foreach (var opt in opts.EnumerateArray())
                {
                    if (opt.ValueKind == JsonValueKind.String && opt.GetString() is { Length: > 0 } label)
                        options.Add(new { label, description = "" });
                    else if (opt.ValueKind == JsonValueKind.Object && Text(opt, "label") is { Length: > 0 } objLabel)
                        options.Add(new { label = objLabel, description = Text(opt, "description") });
                }
            }
            if (q.Length > 0 || options.Count > 0) questions.Add(new { question = q, multiSelect = multi, options });
        }
        return questions.Count > 0 ? new() { ["questions"] = questions } : null;
    }

    static bool TryParseQuestionIndex(string key, out int index, out bool isOther)
    {
        index = 0;
        isOther = false;
        if (key.Length < 2 || key[0] != 'q') return false;
        ReadOnlySpan<char> rest = key.AsSpan(1);
        if (rest.EndsWith("_other", StringComparison.Ordinal))
        {
            isOther = true;
            rest = rest[..^"_other".Length];
        }
        return rest.Length > 0 && int.TryParse(rest, NumberStyles.None, CultureInfo.InvariantCulture, out index);
    }

    static List<ElicitQuestion> ParseElicitation(JsonElement p)
    {
        var result = new List<ElicitQuestion>();
        if (!Get(p, "requestedSchema", out var schema) || schema.ValueKind != JsonValueKind.Object) return result;
        if (!Get(schema, "properties", out var props) || props.ValueKind != JsonValueKind.Object) return result;

        var order = new List<(string Name, JsonElement Prop)>();
        var byName = new Dictionary<string, JsonElement>(StringComparer.Ordinal);
        foreach (var entry in props.EnumerateObject())
        {
            order.Add((entry.Name, entry.Value));
            byName[entry.Name] = entry.Value;
        }

        // Pair `<key>_other` with `<key>` so write-in fields attach to their question instead of becoming separate questions.
        var pairedOther = new HashSet<string>(StringComparer.Ordinal);
        foreach (var (name, _) in order)
            if (name.EndsWith("_other", StringComparison.Ordinal) && byName.ContainsKey(name[..^"_other".Length]))
                pairedOther.Add(name);

        var numbered = new List<(int Index, ElicitQuestion Question)>();
        var extra = new List<ElicitQuestion>();
        const string OtherPrefix = "Optional free-form answer to: ";

        foreach (var (name, prop) in order)
        {
            if (pairedOther.Contains(name) || prop.ValueKind != JsonValueKind.Object) continue;
            bool isNumbered = TryParseQuestionIndex(name, out int idx, out bool isStandaloneOther);
            string otherKey = isStandaloneOther ? name : byName.ContainsKey(name + "_other") ? name + "_other" : "";
            string key = isStandaloneOther ? "" : name;

            string title = Text(prop, "title");
            string desc = Text(prop, "description");
            string question;
            if (isStandaloneOther)
            {
                if (desc.StartsWith(OtherPrefix, StringComparison.Ordinal)) question = desc[OtherPrefix.Length..].Trim();
                else if (title.Length > 0 && !string.Equals(title, "Other", StringComparison.OrdinalIgnoreCase)) question = title;
                else question = desc.Length > 0 ? desc : name;
            }
            else
            {
                question = title.Length > 0 ? title : desc.Length > 0 ? desc : name;
            }

            bool multi = Text(prop, "type") == "array";
            var choices = new List<ElicitChoice>();
            if (!isStandaloneOther)
            {
                if (Get(prop, "oneOf", out var oneOf) && oneOf.ValueKind == JsonValueKind.Array)
                {
                    ReadChoices(oneOf, choices);
                }
                else if (Get(prop, "items", out var items) && items.ValueKind == JsonValueKind.Object)
                {
                    multi = true;
                    if (Get(items, "anyOf", out var anyOf) && anyOf.ValueKind == JsonValueKind.Array) ReadChoices(anyOf, choices);
                    else if (Get(items, "oneOf", out var itemOneOf) && itemOneOf.ValueKind == JsonValueKind.Array) ReadChoices(itemOneOf, choices);
                    else if (Get(items, "enum", out var itemEnum) && itemEnum.ValueKind == JsonValueKind.Array) ReadEnum(itemEnum, choices);
                }
                else if (Get(prop, "enum", out var directEnum) && directEnum.ValueKind == JsonValueKind.Array)
                {
                    ReadEnum(directEnum, choices);
                }
            }

            var q = new ElicitQuestion(key, otherKey, question, multi, choices);
            if (isNumbered) numbered.Add((idx, q));
            else extra.Add(q);
        }

        foreach (var (_, q) in numbered.OrderBy(n => n.Index)) result.Add(q);
        result.AddRange(extra);
        return result;
    }

    static void ReadChoices(JsonElement array, List<ElicitChoice> into)
    {
        foreach (var item in array.EnumerateArray())
        {
            if (item.ValueKind != JsonValueKind.Object) continue;
            string id = Text(item, "const");
            string label = Text(item, "title");
            if (label.Length == 0) label = id;
            if (id.Length == 0) id = label;
            if (id.Length > 0) into.Add(new ElicitChoice(id, label));
        }
    }

    static void ReadEnum(JsonElement array, List<ElicitChoice> into)
    {
        foreach (var item in array.EnumerateArray())
            if (item.ValueKind == JsonValueKind.String && item.GetString() is { Length: > 0 } val)
                into.Add(new ElicitChoice(val, val));
    }

    /// <summary>An ACP form elicitation (<c>elicitation/create</c>) translated into the pane's <c>AskUserQuestion</c> card.</summary>
    void Elicited(JsonElement id, JsonElement p, HostRecord record, DateTime now, List<Effect> effects)
    {
        var questions = ParseElicitation(p);
        if (questions.Count == 0) { effects.Add(Answer(id, new { action = "cancel" })); return; }
        if (_tail.Count > 0) EndTail(record, now, effects, force: true);
        Flush(false, effects);
        string key = ElicitPrefix + id.GetRawText().Trim('"');
        if (_open.ContainsKey(key)) key += "-" + ++_made;
        string toolId = Text(p, "toolCallId");
        var input = new
        {
            questions = questions.Select(q => new
            {
                key = q.Key,
                otherKey = q.OtherKey,
                question = q.Question,
                multiSelect = q.MultiSelect,
                allowOther = q.OtherKey.Length > 0 || q.Options.Count == 0,
                options = q.Options.Select(o => new { id = o.Id, label = o.Label, description = "" }).ToArray(),
            }).ToArray(),
        };
        if (toolId.Length > 0 && _tools.TryGetValue(toolId, out var tool))
        {
            tool.Name = AskTool;
            if (!tool.Shown)
            {
                tool.Shown = true;
                tool.At = record.StatusAt is { } since && _heardAt < since ? since : _heardAt;
                record.LastTool = "AskUserQuestion";
                Keep(Assistant(tool.Id, new { type = "tool_use", id = tool.Id, name = "AskUserQuestion", input }, false), false, effects);
            }
        }
        else if (toolId.Length == 0)
        {
            toolId = key;
        }
        _open[key] = new OpenRequest(id.Clone(), toolId, Questions: questions);
        effects.Add(Durable(new
        {
            type = "control_request", request_id = key,
            request = new { subtype = "can_use_tool", tool_name = "AskUserQuestion", tool_use_id = toolId, description = Text(p, "message"), input, permission_suggestions = Array.Empty<object>() },
        }));
        record.LastTool = "AskUserQuestion";
        record.LastEvent = "PermissionRequest";
        Status(record, "waiting", now);
    }

    /// <summary>Turn a viewer's <c>AskUserQuestion</c> answer back into an ACP <c>CreateElicitationResult</c>.</summary>
    static object ElicitAccept(List<ElicitQuestion> questions, JsonElement answer)
    {
        var content = new Dictionary<string, object?>();
        if (!Get(answer, "updatedInput", out var updated) || updated.ValueKind != JsonValueKind.Object)
            return new { action = "accept", content };

        if (Get(updated, "elicit", out var elicit) && elicit.ValueKind == JsonValueKind.Object)
        {
            foreach (var q in questions)
            {
                if (q.Key.Length > 0 && Get(elicit, q.Key, out var picked))
                {
                    if (q.MultiSelect && picked.ValueKind == JsonValueKind.Array)
                    {
                        var ids = new List<string>();
                        foreach (var item in picked.EnumerateArray())
                            if (item.ValueKind == JsonValueKind.String && item.GetString() is { Length: > 0 } val)
                                ids.Add(ResolveOptionId(q.Options, val));
                        if (ids.Count > 0) content[q.Key] = ids;
                    }
                    else if (!q.MultiSelect && picked.ValueKind == JsonValueKind.String && picked.GetString() is { Length: > 0 } single)
                    {
                        content[q.Key] = q.Options.Count > 0 ? ResolveOptionId(q.Options, single) : single.Trim();
                    }
                }
                if (q.OtherKey.Length > 0 && Get(elicit, q.OtherKey, out var other) && other.ValueKind == JsonValueKind.String && other.GetString()?.Trim() is { Length: > 0 } text)
                    content[q.OtherKey] = text;
            }
            return new { action = "accept", content };
        }

        // Older viewers that send only `answers` (display text) still work, including options whose labels contain commas.
        if (Get(updated, "answers", out var answers) && answers.ValueKind == JsonValueKind.Object)
        {
            foreach (var q in questions)
            {
                string raw = Text(answers, q.Question).Trim();
                if (raw.Length == 0) continue;
                if (q.Options.Count == 0)
                {
                    string target = q.OtherKey.Length > 0 ? q.OtherKey : q.Key;
                    if (target.Length > 0) content[target] = raw;
                    continue;
                }
                if (!q.MultiSelect)
                {
                    var match = q.Options.FirstOrDefault(o => o.Label == raw || o.Id == raw);
                    if (match != null && q.Key.Length > 0) content[q.Key] = match.Id;
                    else if (q.OtherKey.Length > 0) content[q.OtherKey] = raw;
                    else if (q.Key.Length > 0) content[q.Key] = raw;
                    continue;
                }
                var ids = new List<string>();
                string otherText = "";
                var byLen = q.Options.OrderByDescending(o => o.Label.Length).ToList();
                ReadOnlySpan<char> rem = raw.AsSpan();
                while (rem.Length > 0)
                {
                    ElicitChoice? hit = null;
                    int hitLen = 0;
                    foreach (var opt in byLen)
                    {
                        if (StartsWithOption(rem, opt.Label)) { hit = opt; hitLen = opt.Label.Length; break; }
                        if (StartsWithOption(rem, opt.Id)) { hit = opt; hitLen = opt.Id.Length; break; }
                    }
                    if (hit != null)
                    {
                        ids.Add(hit.Id);
                        rem = rem[hitLen..];
                        if (rem.StartsWith(", ", StringComparison.Ordinal)) rem = rem[2..];
                        else break;
                    }
                    else
                    {
                        otherText = rem.ToString().Trim();
                        break;
                    }
                }
                if (ids.Count > 0 && q.Key.Length > 0) content[q.Key] = ids;
                if (otherText.Length > 0 && q.OtherKey.Length > 0) content[q.OtherKey] = otherText;
            }
        }
        return new { action = "accept", content };
    }

    static string ResolveOptionId(List<ElicitChoice> options, string value) =>
        options.FirstOrDefault(o => o.Id == value || o.Label == value)?.Id ?? value;

    static bool StartsWithOption(ReadOnlySpan<char> text, string candidate) =>
        candidate.Length > 0 && text.StartsWith(candidate, StringComparison.Ordinal)
        && (text.Length == candidate.Length || text[candidate.Length..].StartsWith(", ", StringComparison.Ordinal));

    // ---- answers ----

    void Answered(Pending pending, JsonElement msg, HostRecord record, DateTime now, List<Effect> effects)
    {
        bool ok = Get(msg, "result", out var result) && result.ValueKind == JsonValueKind.Object;
        string why = Get(msg, "error", out var error) ? Text(error, "message") : "";
        switch (pending.What)
        {
            case "initialize":
                if (ok && Get(result, "agentCapabilities", out var can))
                {
                    _canLoad = Get(can, "loadSession", out var load) && load.ValueKind == JsonValueKind.True;
                    _canList = Get(can, "sessionCapabilities", out var sessions) && Get(sessions, "list", out _);
                    _canResume = Get(can, "sessionCapabilities", out var again) && Get(again, "resume", out _);
                    _canFork = Get(can, "sessionCapabilities", out var forkCap) && Get(forkCap, "fork", out _);
                    if (Get(can, "promptCapabilities", out var pc))
                    {
                        _canAudio = Get(pc, "audio", out var audio) && audio.ValueKind == JsonValueKind.True;
                        _canEmbedded = Get(pc, "embeddedContext", out var emb) && emb.ValueKind == JsonValueKind.True;
                    }
                }
                effects.Add(Open());
                break;
            case "new":
                if (!ok)
                {
                    effects.Add(Durable(new { type = "host", subtype = "stderr", text = $"{NameOf(_provider)} could not start a conversation" + (why.Length > 0 ? ": " + why : ".") + " Send a message to try again." }));
                    _unopened = true;
                    break;
                }
                _session = Text(result, "sessionId");
                Opened(result, record, effects);
                record.SessionId = _session;
                if (_session.Length > 0 && _initialTitle.Length > 0)
                {
                    string initial = _initialTitle;
                    _initialTitle = "";
                    _names.Set(_session, initial);
                    _given = initial;
                    _titled = true;
                    Title(initial, record, effects);
                }
                Next(record, now, effects);
                break;
            case "fork":
            {
                if (!ok)
                {
                    effects.Add(new Effect(Kind.Reply, Encoding.UTF8.GetBytes(JsonSerializer.Serialize(new { type = "forked", request = pending.Request, ok = false, error = why.Length > 0 ? why : "Could not fork conversation." })), pending.Tag));
                    break;
                }
                string forkedId = Text(result, "sessionId");
                if (forkedId.Length == 0)
                {
                    effects.Add(new Effect(Kind.Reply, Encoding.UTF8.GetBytes(JsonSerializer.Serialize(new { type = "forked", request = pending.Request, ok = false, error = "Agent did not return a forked session id." })), pending.Tag));
                    break;
                }
                effects.Add(new Effect(Kind.Reply, Encoding.UTF8.GetBytes(JsonSerializer.Serialize(new { type = "forked", request = pending.Request, ok = true, session = forkedId })), pending.Tag));
                if (_canLoad)
                {
                    foreach (var eff in Resume("", forkedId, "")) effects.Add(eff);
                }
                else
                {
                    _session = forkedId;
                    Opened(result, record, effects);
                    record.SessionId = _session;
                }
                break;
            }
            case "load":
            {
                string session = pending.Session;
                bool startup = pending.Request.Length == 0 && pending.Tag.Length == 0;
                _loading = null;
                if (!ok)
                {
                    foreach (var (eid, _) in _deferredElicit) effects.Add(Answer(eid, new { action = "cancel" }));
                    _deferredElicit.Clear();
                    _replay.Clear();
                    (_tools, _held) = (_held ?? _tools, null);
                    EndRun();
                    string note = "Could not resume that conversation" + (why.Length > 0 ? ": " + why : ".");
                    if (!startup) { effects.Add(new Effect(Kind.Reply, ChatSessions.RefusedFrame(pending.Request, note), pending.Tag)); break; }
                    // The conversation this session was started on is gone: a new one, and a line that says so.
                    effects.Add(Durable(new { type = "host", subtype = "stderr", text = note + " A new one was started." }));
                    _resume = "";
                    effects.Add(Open());
                    break;
                }
                Flush(true, effects);
                _session = session;
                _open.Clear();
                _held = null;
                Alone();
                _first = new List<byte[]>(_replay);
                var timed = Timed(_first, session);
                _firstTimed = timed.Count;
                var lines = WithSwarm(Helped(timed, session), session, out var roster);
                _replay.Clear();
                _tail.Clear();
                _tailing = true;
                _tailAt = now;
                _opening = new List<byte[]>(lines);
                int size = lines.Sum(l => l.Length + 1), drop = 0;
                while (drop < lines.Count - 1 && size > _budget) size -= lines[drop++].Length + 1;
                // What is shown begins at a message of the conversation itself: a subagent's lines stay with their
                // call, in the page before.
                while (drop < lines.Count - 1 && !Shape(lines[drop]).Top) drop++;
                // An unchanged roster is never said again: one cut off with the start would leave what is shown without its card.
                int rosterAt = roster == null ? -1 : lines.IndexOf(roster);
                bool rosterCut = rosterAt >= 0 && rosterAt < drop;
                lines.RemoveRange(0, drop);
                if (rosterCut) lines.Insert(Math.Min(1, lines.Count), roster!);
                _given = _names.Of(session);
                string title = _given.Length > 0 ? _given : _titles.GetValueOrDefault(session, "");
                bool named = title.Length > 0;
                if (!named) title = Short(FirstSaid(lines));
                _titled = title.Length > 0;
                Opened(result, record, effects);
                record.SessionId = _session;
                // The conversation's own, or none: never the figure of the one that was open before.
                (record.ContextTokens, record.ContextWindow) = (_replayUsed, _replayWindow);
                record.Title = title;
                record.LastTool = "";
                record.LastEvent = "";
                Status(record, "idle", now);
                effects.Add(new Effect(Kind.Reset, Array.Empty<byte>(), Seed: new ChatSeed(_session, title, "", lines, drop > 0)));
                if (_deferredElicit.Count > 0)
                {
                    var deferred = new List<(JsonElement Id, JsonElement Params)>(_deferredElicit);
                    _deferredElicit.Clear();
                    foreach (var (eid, ep) in deferred) Elicited(eid, ep, record, now, effects);
                }
                // A conversation is replayed without its name: the agent's list has it.
                if (!named && _canList) effects.Add(Call("session/list", new { cwd = _cwd }, new Pending("title", Session: _session)));
                Next(record, now, effects);
                break;
            }
            case "title":
            {
                if (!ok || _given.Length > 0 || !Get(result, "sessions", out var known) || known.ValueKind != JsonValueKind.Array) break;
                foreach (var entry in known.EnumerateArray())
                {
                    if (Text(entry, "sessionId") != _session || Text(entry, "title") is not { Length: > 0 } theirs) continue;
                    _titles[_session] = theirs;
                    _titled = true;
                    Title(theirs, record, effects);
                    break;
                }
                break;
            }
            case "prompt":
            {
                if (_prompts > 0) _prompts--;
                if (_prompts > 0)
                {
                    if (!ok) effects.Add(Durable(new { type = "host", subtype = "note", text = why.Length > 0 ? why : $"{NameOf(_provider)} did not accept the message" }));
                    break;
                }
                Flush(false, effects);
                CancelAsked(effects);
                string stop = ok ? Text(result, "stopReason") : "";
                // OpenCode also ends a turn as cancelled when a call was declined: that one was not interrupted.
                if (stop == "cancelled" && _stopping) effects.Add(Durable(new { type = "user", message = new { role = "user", content = "[Request interrupted by user]" }, parent_tool_use_id = (string?)null }));
                _stopping = false;
                bool failed = !ok || stop == "refusal";
                _turnEnded = now;
                _owes = false;
                // A turn that was stopped or failed leaves nothing running: its calls were cut off.
                if (failed || stop == "cancelled")
                    foreach (var tool in _tools.Values.Where(t => t.Live && !t.Done)) tool.Live = false;
                string said = !ok ? (why.Length > 0 ? why : $"{NameOf(_provider)} did not finish the turn") : stop == "refusal" ? "The model declined to answer." : stop == "max_tokens" ? "The reply was cut off at the model's length limit." : stop == "max_turn_requests" ? "Reached the turn's tool-round limit. Send \"continue\" to keep going." : "";
                effects.Add(Durable(failed || stop == "cancelled" || said.Length > 0
                    ? new { type = "result", subtype = failed ? "error" : stop == "cancelled" ? "error_during_execution" : "success", is_error = failed, result = said }
                    : Over(now)));
                if (!failed && said.Length > 0) effects.Add(Durable(new { type = "host", subtype = "note", text = said }));
                record.LastEvent = "Stop";
                Status(record, Rest(now), now);
                Next(record, now, effects);
                break;
            }
            case "commands":
                // The agent says its commands after this answer, and the asker is told then. Nothing in the answer is
                // taken: the conversation and its settings are the ones already here.
                _resuming = false;
                if (!ok && _reload is { } refused && refused.Request == pending.Request)
                {
                    _reload = null;
                    effects.Add(new Effect(Kind.Reply, ChatSessions.NoCommandsFrame(pending.Request, $"{NameOf(_provider)} could not reload its skills" + (why.Length > 0 ? ": " + why : ".")), pending.Tag));
                }
                Next(record, now, effects);
                break;
            case "config":
                if (ok && Get(result, "configOptions", out var options))
                {
                    Configure(options, record);
                    Catalog(effects);
                    effects.Add(Frame(SettingsFrame()));
                }
                if (pending.ViewerId.Length == 0)
                {
                    if (_configuring > 0) _configuring--;
                    if (_wantEffort.Length > 0)
                    {
                        if (ok) ApplyWanted(effects);
                        else _wantEffort = "";
                    }
                    Next(record, now, effects);
                }
                if (pending.ViewerId.Length > 0)
                    effects.Add(Live(ok
                        ? new { type = "control_response", response = (object)new { subtype = "success", request_id = pending.ViewerId, response = new { mode = Current("mode") } } }
                        : new { type = "control_response", response = (object)new { subtype = "error", request_id = pending.ViewerId, error = why.Length > 0 ? why : "The setting was not changed" } }));
                break;
            case "sessions":
            {
                var entries = pending.Listed ?? new List<ChatSessions.Entry>();
                if (ok && Get(result, "sessions", out var list) && list.ValueKind == JsonValueKind.Array)
                {
                    // Antigravity answers with every folder's conversations whatever folder was asked for, writes a folder
                    // as /C:/…, and gives the ones it has no folder for its own (measured, 1.5.8: 250 of 469). Where an
                    // agent writes any folder that way, only those so written are known to be where they say.
                    bool placed = list.EnumerateArray().Any(s => Placed(Text(s, "cwd")));
                    foreach (var s in list.EnumerateArray())
                    {
                        string sid = Text(s, "sessionId");
                        if (!IsSessionId(sid)) continue;
                        string where = Text(s, "cwd");
                        if (where.Length > 0 && (!SameFolder(where, _cwd) || placed && !Placed(where))) continue;
                        _titles[sid] = Text(s, "title");
                        if (sid == _session || entries.Any(e => e.Id == sid)) continue;
                        long at = DateTimeOffset.TryParse(Text(s, "updatedAt"), CultureInfo.InvariantCulture, DateTimeStyles.AssumeUniversal, out var when) ? when.ToUnixTimeMilliseconds() : 0;
                        entries.Add(new ChatSessions.Entry(sid, _names.Of(sid) is { Length: > 0 } given ? given : ChatSessions.OneLine(Text(s, "title")), at, false));
                    }
                }
                // OpenCode answers a hundred at a time, and names a next page even after the last.
                if (ok && Text(result, "nextCursor") is { Length: > 0 } cursor && pending.Page + 1 < ListPages && Get(result, "sessions", out var page) && page.ValueKind == JsonValueKind.Array && page.GetArrayLength() > 0)
                {
                    effects.Add(Call("session/list", new { cwd = _cwd, cursor }, pending with { Listed = entries, Page = pending.Page + 1 }));
                    break;
                }
                effects.Add(new Effect(Kind.Reply, ChatSessions.ListFrame(pending.Request, _session, entries.OrderByDescending(e => e.At).ToList()), pending.Tag));
                break;
            }
        }
    }

    /// <summary>A session is open: what the agent offers, and what a restarted session is put back to.</summary>
    void Opened(JsonElement result, HostRecord record, List<Effect> effects)
    {
        if (Get(result, "configOptions", out var options)) Configure(options, record);
        Catalog(effects);
        effects.Add(Frame(SettingsFrame()));
        ApplyWanted(effects);
    }

    void ApplyWanted(List<Effect> effects)
    {
        bool changingModel = false;
        if (_wantModel.Length > 0)
        {
            if (OptionOf("model") is { } option && option.Current != _wantModel && option.Choices.Any(c => c.Value == _wantModel))
            {
                _configuring++;
                effects.Add(Call("session/set_config_option", new { sessionId = _session, configId = option.Id, value = _wantModel }, new Pending("config")));
                changingModel = true;
            }
            _wantModel = "";
        }
        if (_wantEffort.Length > 0)
        {
            if (OptionOf("thought_level") is { } option && option.Choices.Any(c => c.Value == _wantEffort))
            {
                if (option.Current != _wantEffort)
                {
                    _configuring++;
                    effects.Add(Call("session/set_config_option", new { sessionId = _session, configId = option.Id, value = _wantEffort }, new Pending("config")));
                }
                _wantEffort = "";
            }
            else if (!changingModel) _wantEffort = "";
        }
        if (_wantMode.Length > 0)
        {
            if (OptionOf("mode") is { } option && option.Current != _wantMode && option.Choices.Any(c => c.Value == _wantMode))
            {
                _configuring++;
                effects.Add(Call("session/set_config_option", new { sessionId = _session, configId = option.Id, value = _wantMode }, new Pending("config")));
            }
            _wantMode = "";
        }
    }

    void Configure(JsonElement options, HostRecord record)
    {
        if (options.ValueKind != JsonValueKind.Array) return;
        var parsed = new List<Option>();
        foreach (var o in options.EnumerateArray())
        {
            var choices = new List<Choice>();
            if (Get(o, "options", out var list) && list.ValueKind == JsonValueKind.Array)
                foreach (var c in list.EnumerateArray())
                    if (Text(c, "value") is { Length: > 0 } value) choices.Add(new Choice(value, Text(c, "name") is { Length: > 0 } name ? name : value));
            if (Text(o, "id").Length > 0) parsed.Add(new Option(Text(o, "id"), Text(o, "category"), Text(o, "currentValue"), choices));
        }
        _options = parsed;
        record.Model = Current("model");
        record.Effort = Current("thought_level");
        record.PermissionMode = Current("mode");
    }

    void Catalog(List<Effect> effects)
    {
        var efforts = OptionOf("thought_level")?.Choices.Select(c => c.Value).ToList() ?? new List<string>();
        var models = OptionOf("model")?.Choices.Select(c => (object)new { value = c.Value, resolved = c.Value, name = c.Name, description = "", efforts }).ToList() ?? new List<object>();
        var modes = OptionOf("mode")?.Choices.Select(c => new[] { c.Value, c.Name, c.Name }).ToList() ?? new List<string[]>();
        using var commands = JsonDocument.Parse(_commands);
        _catalog = JsonSerializer.Serialize(new { type = "catalog", agent = NameOf(_provider), models, commands = commands.RootElement, modes, reload = CanReload, audio = _canAudio, fork = _canFork });
        effects.Add(Frame(_catalog));
    }

    /// <summary>What was typed while there was no turn to start: the next one, now that there is.</summary>
    void Next(HostRecord record, DateTime now, List<Effect> effects)
    {
        if (!CanSendNow || _waiting.Count == 0) return;
        var prompt = _waiting[0];
        _waiting.RemoveAt(0);
        Send(prompt, record, now, effects);
    }

    void Title(string title, HostRecord record, List<Effect> effects)
    {
        if (title.Length == 0 || record.Title == title) return;
        record.Title = title;
        effects.Add(Frame(JsonSerializer.Serialize(new { type = "title", title })));
    }

    static string Short(string text)
    {
        string line = ChatSessions.OneLine(text);
        return line.Length > 60 ? line[..59].TrimEnd() + "…" : line;
    }

    static string FirstText(JsonElement prompt)
    {
        string? docFallback = null;
        foreach (var block in prompt.EnumerateArray())
        {
            string kind = Text(block, "type");
            if (kind == "text" && Text(block, "text") is { Length: > 0 } text)
            {
                var (clean, docs) = ChatAttachments.ExtractReferences(text);
                if (clean.Length > 0) return clean;
                if (docFallback == null && docs.Count > 0) docFallback = docs[0];
            }
            else if (kind == "resource" && docFallback == null && Get(block, "resource", out var res))
            {
                string name = ResourceName(Text(res, "uri"));
                if (name.Length > 0) docFallback = name;
            }
        }
        return docFallback ?? "";
    }

    /// <summary>What was first said in replayed lines, for a conversation the agent gave no name.</summary>
    static string FirstSaid(List<byte[]> lines)
    {
        foreach (var line in lines)
        {
            using var doc = JsonDocument.Parse(line);
            if (Text(doc.RootElement, "type") != "user" || !Get(doc.RootElement, "message", out var message) || !Get(message, "content", out var content)) continue;
            if (content.ValueKind == JsonValueKind.String) return content.GetString() ?? "";
            if (content.ValueKind == JsonValueKind.Array)
                foreach (var block in content.EnumerateArray())
                    if (Text(block, "type") == "text" && Text(block, "text") is { Length: > 0 } text) return text;
        }
        return "";
    }

    // ---- lines ----

    static string ResourceName(string uri)
    {
        if (string.IsNullOrWhiteSpace(uri)) return "";
        int slash = uri.LastIndexOf('/');
        string tail = slash >= 0 ? uri[(slash + 1)..] : uri;
        try { return Uri.UnescapeDataString(tail); }
        catch { return tail; }
    }

    /// <summary>What was said to the agent, as a viewer reads it: the words, and pictures, documents, or audio without their bytes.</summary>
    static byte[] UserLine(string id, JsonElement prompt, bool history)
    {
        var blocks = new List<object>();
        string text = "";
        foreach (var block in prompt.EnumerateArray())
        {
            string kind = Text(block, "type");
            if (kind == "text")
            {
                var (clean, docs) = ChatAttachments.ExtractReferences(Text(block, "text"));
                if (clean.Length > 0) text += (text.Length > 0 ? "\n" : "") + clean;
                foreach (var name in docs)
                    blocks.Add(new { type = "document", title = name, source = new { type = "base64", media_type = "application/pdf", data = "", omitted = 1 } });
            }
            else if (kind == "image") blocks.Add(new { type = "image", source = new { type = "base64", media_type = Text(block, "mimeType"), data = "", omitted = Text(block, "data").Length } });
            else if (kind == "audio") blocks.Add(new { type = "audio", source = new { type = "base64", media_type = Text(block, "mimeType"), data = "", omitted = Text(block, "data").Length } });
            else if (kind == "resource" && Get(block, "resource", out var res))
            {
                string name = ResourceName(Text(res, "uri"));
                string mime = Text(res, "mimeType");
                blocks.Add(new { type = "document", title = name.Length > 0 ? name : "document.pdf", source = new { type = "base64", media_type = mime.Length > 0 ? mime : "application/pdf", data = "", omitted = Text(res, "blob").Length } });
            }
        }
        object content = text;
        if (blocks.Count > 0)
        {
            if (text.Length > 0) blocks.Insert(0, new { type = "text", text });
            content = blocks;
        }
        return Line(new Dictionary<string, object?> { ["type"] = "user", ["uuid"] = id, ["isReplay"] = true, ["message"] = new { role = "user", content }, ["parent_tool_use_id"] = null }, history);
    }

    static byte[] Assistant(string id, object block, bool history, string? parent = null) =>
        Line(new Dictionary<string, object?> { ["type"] = "assistant", ["uuid"] = id, ["message"] = new { role = "assistant", content = new[] { block } }, ["parent_tool_use_id"] = parent }, history);

    static byte[] Line(Dictionary<string, object?> line, bool history)
    {
        if (history) line["history"] = true;
        return JsonSerializer.SerializeToUtf8Bytes(line);
    }

    static void Status(HostRecord record, string status, DateTime now)
    {
        if (record.AgentStatus == status) return;
        record.AgentStatus = status;
        record.StatusAt = now;
    }

    /// <summary>A property of an object, and false for anything that is not one: what a viewer or the agent sends is not trusted to have its shape.</summary>
    static bool Get(JsonElement e, string name, out JsonElement value)
    {
        value = default;
        return e.ValueKind == JsonValueKind.Object && e.TryGetProperty(name, out value);
    }

    static string Text(JsonElement e, string name) =>
        e.ValueKind == JsonValueKind.Object && e.TryGetProperty(name, out var v) && v.ValueKind == JsonValueKind.String ? v.GetString() ?? "" : "";
}
