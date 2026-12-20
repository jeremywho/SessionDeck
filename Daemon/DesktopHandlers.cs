using System.Text.Json;
using System.Text.Json.Nodes;
using System.Text.RegularExpressions;
using SessionDeck.Gateway;
using SessionDeck.Host;

namespace SessionDeck.Daemon;

/// <summary>An answer to a <c>/desktop/*</c> request: a status and, unless it is a bare status, a JSON body.</summary>
internal sealed record DesktopResponse(int Status, string? Json = null)
{
    public static DesktopResponse Of(int status, object value) => new(status, DesktopJson.ToJson(value));
    public static DesktopResponse Error(int status, string message) => Of(status, new { error = message });
    public static readonly DesktopResponse NoContent = new(204);
    public static readonly DesktopResponse NotFound = new(404);
    public static readonly DesktopResponse MethodNotAllowed = new(405);
    public static readonly DesktopResponse BadJson = Error(400, "The body is not the JSON object this route takes.");
}

/// <summary>What the loopback desktop listener serves beyond transport and authentication.</summary>
internal interface IDesktopApi
{
    /// <summary>A desktop client is here: from now on the daemon owns the files the WPF window owned.</summary>
    void Claim();
    /// <summary>The last desktop client has gone: the WPF window may own those files again.</summary>
    void Release();
    IEnumerable<string> InitialFrames();
    string SessionsFrame();
    string SettingsFrame();
    string DevicesFrame();
    Task<DesktopResponse> HandleAsync(string method, string path, byte[] body);
}

/// <summary>The <c>WS /desktop/events</c> envelopes.</summary>
internal static class DesktopFrames
{
    static string Frame(string type, string key, object? value)
    {
        var node = new JsonObject { ["type"] = type, [key] = JsonSerializer.SerializeToNode(value, DesktopJson.Options) };
        return node.ToJsonString(DesktopJson.Options);
    }

    public static string Sessions(DesktopSessionsPayload p) =>
        DesktopJson.ToJson(new { type = "sessions", sessions = p.Sessions, external = p.External, externalCount = p.ExternalCount });

    public static string Usage(UsageSnapshot usage) => Frame("usage", "usage", usage);
    public static string Board(Board board) => Frame("prs", "board", board);

    /// <summary>A board whose only change is when it was fetched or its last error is updated in place.</summary>
    public static string Prs(PrBoardUpdate update) =>
        update.FullChange ? Board(update.Board) : DesktopJson.ToJson(new { type = "prsFetched", fetchedAt = update.Board.FetchedAt, error = update.Board.Error });

    public static string Machine(MachineLoad? machine) => Frame("machine", "machine", machine);
    public static string Relay(RelayStatus? relay) => Frame("relay", "relay", relay);
    public static string Settings(Settings settings) => Frame("settings", "settings", settings);
    public static string Devices(IEnumerable<PairedDevice> devices) => Frame("devices", "devices", DeviceList(devices));

    public static object DeviceList(IEnumerable<PairedDevice> devices) =>
        devices.Select(d => new { d.Id, d.Name, d.PairedAtUtc, d.LastSeenUtc }).ToList();

    public static string HostReplaced(string oldHostId, string newHostId, DesktopSessionEntry? host) =>
        DesktopJson.ToJson(new { type = "hostReplaced", oldHostId, newHostId, host });
}

/// <summary>
/// The daemon's <c>/desktop/*</c> routes over its single-writer services. Every side effect goes through the services
/// it is handed, so tests drive it with fakes. Processes are only killed or looked up by ids this daemon found itself:
/// adopt and focus take a session id and act on the session the last scan saw outside the deck, never on a pid a
/// client sent.
/// </summary>
internal sealed class DesktopDaemonContext : IDesktopApi
{
    const int MaxSessionId = 128;
    static readonly Regex HostRoute = new(@"^/desktop/sessions/([A-Za-z0-9]+)(?:/(restart|end))?$", RegexOptions.Compiled);
    static readonly HashSet<string> Known = new(StringComparer.Ordinal)
    {
        "/desktop/snapshot", "/desktop/sessions", "/desktop/sessions/adopt", "/desktop/sessions/mcp-auth", "/desktop/read",
        "/desktop/read-all", "/desktop/groups", "/desktop/layout", "/desktop/settings", "/desktop/visibility", "/desktop/prs/refresh",
        "/desktop/prs/toggle-section", "/desktop/prs/toggle-series", "/desktop/open-link", "/desktop/focus-external",
        "/desktop/profiles", "/desktop/pair-code", "/desktop/firewall", "/desktop/devices",
    };

    readonly DesktopStateService _state;
    readonly DesktopActionService _actions;
    readonly UsageService _usage;
    readonly PrBoardService _prs;
    readonly UpkeepService? _upkeep;
    readonly DeviceStore _devices;

    public DesktopDaemonContext(DesktopStateService state, DesktopActionService actions, UsageService usage, PrBoardService prs, UpkeepService? upkeep, DeviceStore devices)
    {
        _state = state;
        _actions = actions;
        _usage = usage;
        _prs = prs;
        _upkeep = upkeep;
        _devices = devices;
    }

    public Func<MachineLoad?> Machine { get; init; } = () => null;
    public Func<RelayStatus?> Relay { get; init; } = () => null;
    /// <summary>The phone listener's port now; 0 while it is off.</summary>
    public Func<int> MobilePort { get; init; } = () => 0;
    public Func<string> LanAddress { get; init; } = QrPayload.LanAddress;
    public Func<Settings, List<string>> Folders { get; init; } = SessionStarter.Folders;
    /// <summary>Start, stop or move the phone listener and relay after a <c>PATCH</c> changed the gateway settings.</summary>
    public Func<Settings, Task>? ApplyGateway { get; init; }
    public Func<TimeSpan, Task> Delay { get; init; } = Task.Delay;

    /// <summary>A host was replaced by a restart, asked for or unattended. The new host's entry is null when no scan has found it yet.</summary>
    public event Action<string, string, DesktopSessionEntry?>? HostReplaced;

    /// <summary>Subscribe the server to every service's changes.</summary>
    public void Attach(GatewayServer server)
    {
        _state.Changed += () =>
        {
            server.DesktopSessionsChanged();
            server.CatalogChanged();
            _prs.NotifySessionsChanged();
        };
        _state.SettingsChanged += server.SettingsChanged;
        _usage.Changed += server.UsageChanged;
        _prs.Changed += server.PrBoardChanged;
        HostReplaced += server.HostReplaced;
        server.Desktop = this;
    }

    public void Claim()
    {
        if (_state.TakeOwnership()) _state.DebouncedRefresh();
    }

    public void Release() => _state.ReleaseOwnership();

    public IEnumerable<string> InitialFrames() => new[]
    {
        SessionsFrame(),
        DesktopFrames.Usage(_usage.Latest),
        DesktopFrames.Board(_prs.Current),
        DesktopFrames.Machine(Machine()),
        DesktopFrames.Relay(Relay()),
        SettingsFrame(),
    };

    public string SessionsFrame() => DesktopFrames.Sessions(_state.DesktopSessions);
    public string SettingsFrame() => DesktopFrames.Settings(_state.SettingsSnapshot());
    public string DevicesFrame() => DesktopFrames.Devices(_devices.Devices);

    public string SnapshotJson()
    {
        var settings = _state.SettingsSnapshot();
        var sessions = _state.DesktopSessions;
        return DesktopJson.ToJson(new
        {
            sessions = sessions.Sessions,
            external = sessions.External,
            externalCount = sessions.ExternalCount,
            groups = settings.SessionGroups,
            deck = settings.Deck,
            settings,
            usage = _usage.Latest,
            prs = _prs.Current,
            machine = Machine(),
            relay = Relay(),
            profiles = _actions.ListProfiles(),
            folders = Folders(settings),
            devices = Devices(),
        });
    }

    object Devices() => DesktopFrames.DeviceList(_devices.Devices);

    public async Task<DesktopResponse> HandleAsync(string method, string path, byte[] body)
    {
        var host = HostRoute.Match(path);
        bool hostPath = host.Success && path != "/desktop/sessions/adopt";
        var route = hostPath ? HostAction(method, host.Groups[1].Value, host.Groups[2].Value) : Route(method, path, body);
        if (route == null) return hostPath || Known.Contains(path) ? DesktopResponse.MethodNotAllowed : DesktopResponse.NotFound;
        if (method != "GET") Claim();
        return await route();
    }

    static Func<Task<DesktopResponse>> Now(Func<DesktopResponse> handler) => () => Task.FromResult(handler());

    Func<Task<DesktopResponse>>? HostAction(string method, string hostId, string action) => (method, action) switch
    {
        ("POST", "restart") => () => RestartAsync(hostId),
        ("POST", "end") => Now(() => End(hostId)),
        ("DELETE", "") => Now(() => Remove(hostId)),
        _ => null,
    };

    Func<Task<DesktopResponse>>? Route(string method, string path, byte[] body) => (method, path) switch
    {
        ("GET", "/desktop/snapshot") => Now(() => new DesktopResponse(200, SnapshotJson())),
        ("POST", "/desktop/sessions") => Now(() => Start(body)),
        ("POST", "/desktop/sessions/adopt") => Now(() => Adopt(body)),
        ("POST", "/desktop/sessions/mcp-auth") => Now(() => McpAuth(body)),
        ("POST", "/desktop/read") => Now(() => Read(body)),
        ("POST", "/desktop/read-all") => Now(() => DesktopResponse.Of(200, new { count = _state.MarkAllRead() })),
        ("PUT", "/desktop/groups") => Now(() => Groups(body)),
        ("PUT", "/desktop/layout") => Now(() => Layout(body)),
        ("PATCH", "/desktop/settings") => () => PatchSettingsAsync(body),
        ("POST", "/desktop/visibility") => Now(() => Visibility(body)),
        ("POST", "/desktop/prs/refresh") => Now(() =>
        {
            _ = _prs.RequestRefreshAsync(force: true);
            return new DesktopResponse(202);
        }),
        ("POST", "/desktop/prs/toggle-section") => Now(() =>
            Text(body, "name") is { } section ? DesktopResponse.Of(200, new { board = _prs.ToggleSection(section) }) : DesktopResponse.BadJson),
        ("POST", "/desktop/prs/toggle-series") => Now(() =>
            Text(body, "key") is { } series ? DesktopResponse.Of(200, new { board = _prs.ToggleSeries(series) }) : DesktopResponse.BadJson),
        ("POST", "/desktop/open-link") => Now(() =>
            Text(body, "uri") is { } uri ? DesktopResponse.Of(200, _actions.OpenLink(uri)) : DesktopResponse.BadJson),
        ("POST", "/desktop/focus-external") => () => FocusExternalAsync(body),
        ("GET", "/desktop/profiles") => Now(() => DesktopResponse.Of(200, _actions.ListProfiles())),
        ("POST", "/desktop/pair-code") => Now(PairCode),
        ("GET", "/desktop/devices") => Now(() => DesktopResponse.Of(200, new { devices = Devices() })),
        ("POST", "/desktop/firewall") => Now(() => Firewall(body)),
        _ => null,
    };

    // ---------------- sessions ----------------

    DesktopResponse Start(byte[] body)
    {
        DesktopStartRequest? request;
        try { request = body.Length == 0 ? null : JsonSerializer.Deserialize<DesktopStartRequest>(body, DesktopJson.Options); }
        catch (JsonException) { request = null; }
        if (request == null || string.IsNullOrWhiteSpace(request.Provider)) return DesktopResponse.Error(400, "provider is required");
        HostLaunchResult? launched;
        try { launched = _actions.StartSession(request, _state.SettingsSnapshot(), cwd => _state.MutateSettings(s => s.RememberFolder(cwd))); }
        catch (InvalidOperationException ex) { return DesktopResponse.Error(400, ex.Message); }
        if (launched == null) return DesktopResponse.Error(400, "unknown provider or folder");
        RebuildSoon();
        return DesktopResponse.Of(201, launched);
    }

    async Task<DesktopResponse> RestartAsync(string hostId)
    {
        if (_state.HostDetail(hostId) is not { } detail) return DesktopResponse.NotFound;
        try { return DesktopResponse.Of(200, await RestartCoreAsync(detail.Host, detail.Info)); }
        catch (InvalidOperationException ex) { return DesktopResponse.Error(_actions.IsRestarting(hostId) ? 409 : 400, ex.Message); }
    }

    /// <summary>The unattended restart <see cref="UpkeepService"/> asks for: the same path as the desktop's, so the client hears <c>hostReplaced</c>.</summary>
    public async Task<bool> AutoRestartAsync(UpkeepDecision decision)
    {
        if (_state.HostDetail(decision.HostId) is not { } detail) return false;
        await RestartCoreAsync(detail.Host, detail.Info);
        return true;
    }

    async Task<HostRestartResult> RestartCoreAsync(HostRecord host, SessionInfo info)
    {
        var result = await _actions.RestartSessionAsync(host, info, _state.SettingsSnapshot());
        _state.RegisterSuccessor(result.OldHostId, result.NewHostId);
        var entry = await EntryAfterRebuildAsync(result.NewHostId);
        HostReplaced?.Invoke(result.OldHostId, result.NewHostId, entry);
        return result;
    }

    /// <summary>A rebuild that arrives while another scan runs returns at once (that scan goes again), so the new host is waited for, briefly.</summary>
    async Task<DesktopSessionEntry?> EntryAfterRebuildAsync(string hostId)
    {
        for (int i = 0; i < 20; i++)
        {
            _state.Rebuild();
            if (_state.DesktopSessions.Sessions.FirstOrDefault(e => e.HostId == hostId) is { } entry) return entry;
            await Delay(TimeSpan.FromMilliseconds(100));
        }
        return null;
    }

    DesktopResponse End(string hostId)
    {
        if (_state.HostDetail(hostId) is not { } detail) return DesktopResponse.NotFound;
        _actions.EndSession(detail.Host, detail.LiveSessionId);
        if (detail.Host.HasExited) RebuildSoon();
        else RebuildAfterExit(detail.Host);
        return DesktopResponse.NoContent;
    }

    DesktopResponse Remove(string hostId)
    {
        if (_state.HostDetail(hostId) is not { } detail) return DesktopResponse.NotFound;
        if (!detail.Host.HasExited && _actions.HostAlive(detail.Host)) return DesktopResponse.Error(409, "The session is still running; end it first.");
        _actions.ForgetExitedHost(detail.Host, detail.LiveSessionId);
        RebuildSoon();
        return DesktopResponse.NoContent;
    }

    DesktopResponse Adopt(byte[] body)
    {
        if (Parse(body) is not { } doc) return DesktopResponse.BadJson;
        string sessionId = Text(doc, "sessionId") ?? "";
        if (_state.ExternalSession(sessionId) is not { } external) return DesktopResponse.NotFound;
        // A headless thread has no terminal to come back to; reopening one restarts somebody's automation.
        if (!DesktopStateService.IsRestorable(external)) return DesktopResponse.Error(409, "Only a session someone sits in front of can be adopted.");
        var request = new AdoptRequest(external.SessionId, external.Pid, external.Provider.ToString(), external.Cwd, external.DisplayName, Flag(doc, "chat"));
        HostLaunchResult launched;
        try { launched = _actions.AdoptExternal(request, _state.SettingsSnapshot()); }
        catch (Exception ex) when (ex is ArgumentException or InvalidOperationException) { return DesktopResponse.Error(400, ex.Message); }
        RebuildSoon();
        return DesktopResponse.Of(201, launched);
    }

    DesktopResponse McpAuth(byte[] body)
    {
        if (Parse(body) is not { } doc) return DesktopResponse.BadJson;
        var detail = _state.HostDetail(Text(doc, "hostId") ?? "");
        if (detail is not { } d || !string.Equals(d.Host.Provider, "Agy", StringComparison.OrdinalIgnoreCase)) return DesktopResponse.NotFound;
        var launched = _actions.SpawnMcpAuth(d.Host, Text(doc, "server") ?? "");
        RebuildSoon();
        return DesktopResponse.Of(201, launched);
    }

    async Task<DesktopResponse> FocusExternalAsync(byte[] body)
    {
        if (Parse(body) is not { } doc) return DesktopResponse.BadJson;
        // Never a deck-hosted session: its window is the deck's own, and reading it through UI Automation slows the deck for good.
        if (_state.ExternalSession(Text(doc, "sessionId") ?? "") is not { } external) return DesktopResponse.NotFound;
        bool focused = await Task.Run(() => _actions.FocusExternal(external));
        return DesktopResponse.Of(200, new { focused });
    }

    // ---------------- state ----------------

    DesktopResponse Read(byte[] body)
    {
        string sessionId = Text(body, "sessionId") ?? "";
        if (sessionId.Length == 0 || sessionId.Length > MaxSessionId) return DesktopResponse.Error(400, "sessionId is required");
        _state.MarkRead(sessionId);
        return DesktopResponse.NoContent;
    }

    DesktopResponse Groups(byte[] body)
    {
        if (Parse(body) is not { } doc || !doc.TryGetProperty("groups", out var list) || list.ValueKind != JsonValueKind.Array) return DesktopResponse.BadJson;
        try
        {
            var groups = list.Deserialize<List<SessionGroup>>(DesktopJson.Options) ?? new();
            if (groups.Any(g => g == null)) return DesktopResponse.BadJson;
            return DesktopResponse.Of(200, new { groups = _state.UpdateGroups(groups) });
        }
        catch (JsonException) { return DesktopResponse.BadJson; }
        catch (ArgumentException ex) { return DesktopResponse.Error(400, ex.Message); }
    }

    DesktopResponse Layout(byte[] body)
    {
        if (Parse(body) is not { } doc) return DesktopResponse.BadJson;
        DeckLayout? layout;
        try { layout = doc.Deserialize<DeckLayout>(DesktopJson.Options); }
        catch (JsonException) { return DesktopResponse.BadJson; }
        if (layout == null) return DesktopResponse.BadJson;
        _state.UpdateLayout(layout);
        return DesktopResponse.NoContent;
    }

    async Task<DesktopResponse> PatchSettingsAsync(byte[] body)
    {
        if (Parse(body) is not { } doc) return DesktopResponse.BadJson;
        Settings updated;
        bool gatewayChanged;
        try { (updated, gatewayChanged) = _state.PatchSettings(doc); }
        catch (ArgumentException ex) { return DesktopResponse.Error(400, ex.Message); }
        if (gatewayChanged && ApplyGateway != null) await ApplyGateway(updated);
        return DesktopResponse.Of(200, updated);
    }

    DesktopResponse Visibility(byte[] body)
    {
        if (Parse(body) is not { } doc) return DesktopResponse.BadJson;
        bool visible = Flag(doc, "visible"), focused = Flag(doc, "focused"), hasPrPane = Flag(doc, "hasPrPane");
        string? active = Text(doc, "activeHostId") is { Length: > 0 } id ? id : null;
        _prs.SetVisibility(visible, hasPrPane);
        _upkeep?.SetDesktopFocus(active, focused);
        return DesktopResponse.NoContent;
    }

    DesktopResponse PairCode()
    {
        string code = _devices.IssuePairingCode(DateTime.UtcNow);
        int port = MobilePort();
        string lan = port > 0 ? LanAddress() : "";
        bool reachable = lan.Length > 0 && !lan.StartsWith("127.", StringComparison.Ordinal);
        return DesktopResponse.Of(200, new
        {
            code,
            expiresAtUtc = _devices.CodeExpiresUtc,
            qrPayload = reachable ? QrPayload.For(lan, port, code) : null,
            lanBase = reachable ? $"http://{lan}:{port}" : null,
        });
    }

    DesktopResponse Firewall(byte[] body)
    {
        int port = _state.SettingsSnapshot().Gateway.Port;
        if (body.Length > 0)
        {
            if (Parse(body) is not { } doc) return DesktopResponse.BadJson;
            if (Property(doc, "port") is { ValueKind: JsonValueKind.Number } p && p.TryGetInt32(out int asked)) port = asked;
        }
        return DesktopResponse.Of(200, _actions.AllowFirewall(port));
    }

    // ---------------- upkeep ----------------

    /// <summary>
    /// The deck's hosts as <see cref="UpkeepService"/> judges them. A host is restartable unattended only when its live
    /// conversation is provably resumable and no subagent of its own is running, as in the window's rule.
    /// </summary>
    public IReadOnlyList<UpkeepCandidate> UpkeepCandidates(Func<SessionProvider, string, string, bool, bool>? canAutoResume = null)
    {
        canAutoResume ??= (p, id, transcript, chat) => UpkeepService.CanAutoResume(p, id, transcript, chat);
        var list = new List<UpkeepCandidate>();
        foreach (var e in _state.DesktopSessions.Sessions)
        {
            if (!Enum.TryParse<SessionProvider>(e.Provider, ignoreCase: true, out var provider) || !Enum.IsDefined(provider)) continue;
            if (!Enum.TryParse<SessionState>(e.State, out var state)) continue;
            bool isChat = e.Kind == ChatStream.Kind;
            bool candidate = !e.HostExited && e.CanRestart && state == SessionState.Completed && e.Subagents == 0;
            bool canRestart = candidate && canAutoResume(provider, e.SessionId, e.TranscriptPath, isChat);
            var since = e.StateUpdatedAtMs > 0 ? DateTimeOffset.FromUnixTimeMilliseconds(e.StateUpdatedAtMs).UtcDateTime : DateTime.MinValue;
            list.Add(new UpkeepCandidate(e.HostId, e.SessionId, provider, e.Version, e.Protocol, e.ChatRevision, isChat, e.HostExited, state, since, e.EnvBehind, canRestart));
        }
        return list;
    }

    // ---------------- helpers ----------------

    void RebuildSoon() => Task.Run(() =>
    {
        try { _state.Rebuild(); }
        catch (Exception ex) { App.LogError(ex); }
    });

    /// <summary>A kill is fire-and-forget, and the host's process exits after its last record write, which no watcher sees: the scan that drops it is asked for here.</summary>
    void RebuildAfterExit(HostRecord host) => Task.Run(async () =>
    {
        try
        {
            for (int i = 0; i < 30; i++)
            {
                await Delay(TimeSpan.FromMilliseconds(100));
                if (!_actions.HostAlive(host)) break;
            }
            _state.Rebuild();
        }
        catch (Exception ex) { App.LogError(ex); }
    });

    static JsonElement? Parse(byte[] body)
    {
        if (body.Length == 0) return null;
        try
        {
            using var doc = JsonDocument.Parse(body);
            return doc.RootElement.ValueKind == JsonValueKind.Object ? doc.RootElement.Clone() : null;
        }
        catch (JsonException) { return null; }
    }

    static string? Text(byte[] body, string name) => Parse(body) is { } doc ? Text(doc, name) : null;

    static JsonElement? Property(JsonElement doc, string name)
    {
        foreach (var p in doc.EnumerateObject())
            if (string.Equals(p.Name, name, StringComparison.OrdinalIgnoreCase)) return p.Value;
        return null;
    }

    static string? Text(JsonElement doc, string name) =>
        Property(doc, name) is { ValueKind: JsonValueKind.String } value ? value.GetString() : null;

    static bool Flag(JsonElement doc, string name) => Property(doc, name) is { ValueKind: JsonValueKind.True };
}
