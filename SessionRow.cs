using System.ComponentModel;
using System.Text.RegularExpressions;

namespace SessionDeck;

/// <summary>
/// Observable view-model wrapping a <see cref="SessionInfo"/> so the grid updates and re-sorts in
/// place as the 1s scan refreshes data.
/// </summary>
internal sealed class SessionRow : INotifyPropertyChanged
{
    /// <summary>Context-window size used as the Context % divisor — fixed at the 1M max.</summary>
    public static long ContextWindow = 1_000_000;

    public string SessionId { get; }
    SessionInfo _s;

    /// <summary>The deck host this row stands for, as last read. Rows exist only for hosts; the scanner's
    /// <see cref="SessionInfo"/> is what it knows about the CLI running inside the host, and it can be
    /// a placeholder before the CLI has registered itself.</summary>
    public Host.HostRecord Host { get; private set; }

    public SessionRow(Host.HostRecord host, SessionInfo s)
    {
        Host = host;
        SessionId = host.Id;
        _s = s;
        _hosted = true;
        TrackState();
    }

    /// <summary>A row with no real host behind it, for tests of the view-model's own derivations.</summary>
    public SessionRow(SessionInfo s) : this(new Host.HostRecord { Id = s.SessionId, SessionId = s.SessionId, Provider = s.Provider.ToString(), Cwd = s.Cwd, ChildPid = s.Pid }, s) { }

    /// <summary>What the scanner has not told us yet: a row for a host whose CLI has not written its
    /// registry entry (a Codex TUI before its first turn, a Claude that is still starting).</summary>
    public static SessionInfo Placeholder(Host.HostRecord h) => new()
    {
        Provider = ProviderOf(h.Provider),
        Pid = h.ChildPid,
        SessionId = h.SessionId,
        Cwd = h.Cwd,
        Status = h.HasExited ? "exited" : "",
        Kind = "interactive",
        StartedAt = h.StartedAt,
        UpdatedAt = h.StartedAt,
    };

    public static SessionProvider ProviderOf(string hostProvider) =>
        string.Equals(hostProvider, "Codex", StringComparison.OrdinalIgnoreCase) ? SessionProvider.Codex
        : string.Equals(hostProvider, "Agy", StringComparison.OrdinalIgnoreCase) ? SessionProvider.Agy
        : string.Equals(hostProvider, "OpenCode", StringComparison.OrdinalIgnoreCase) ? SessionProvider.OpenCode
        : string.Equals(hostProvider, "Aeh", StringComparison.OrdinalIgnoreCase) ? SessionProvider.Aeh
        : SessionProvider.Claude;

    /// <summary>Take the latest scan and the host record as it is on disk now: the host follows the
    /// session's id through /resume and /clear, and the row's group key has to follow with it.</summary>
    public int Update(SessionInfo s, Host.HostRecord? host = null)
    {
        var h = PropertyChanged;
        if (h == null) { Take(s, host); TrackState(); return 0; }

        // Raise only what actually changed. Every raise re-runs bindings and converters, and three
        // of these are live-sort keys the collection view re-evaluates per raise — so a blanket
        // raise on the 2s tick had the whole grid churning while nothing was visibly different.
        var before = new object?[Tracked.Length];
        for (int i = 0; i < Tracked.Length; i++) before[i] = Tracked[i].Get(this);
        Take(s, host);
        TrackState();
        int changed = 0;
        for (int i = 0; i < Tracked.Length; i++)
            if (!Equals(before[i], Tracked[i].Get(this)))
            {
                IsolationTelemetry.PropertyChanged(Tracked[i].Name);
                h(this, new PropertyChangedEventArgs(Tracked[i].Name));
                changed++;
            }
        return changed;
    }

    void Take(SessionInfo s, Host.HostRecord? host)
    {
        _s = s;
        if (host != null && host.Id == Host.Id) Host = host;
        if (_held != DateTime.MinValue && HasTakenATurn) { _held = DateTime.MinValue; _heldPriority = null; }
    }

    static readonly (string Name, Func<SessionRow, object?> Get)[] Tracked =
    {
        (nameof(Pid), r => r.Pid),
        (nameof(Name), r => r.Name),
        (nameof(Status), r => r.Status),
        (nameof(State), r => r.State),
        (nameof(StateTooltip), r => r.StateTooltip),
        (nameof(IsUnread), r => r.IsUnread),
        (nameof(SortPriority), r => r.SortPriority),
        (nameof(ShortId), r => r.ShortId),
        (nameof(Model), r => r.Model),
        (nameof(ModelChip), r => r.ModelChip),
        (nameof(Effort), r => r.Effort),
        (nameof(HasEffort), r => r.HasEffort),
        (nameof(HasModel), r => r.HasModel),
        (nameof(ModelTooltip), r => r.ModelTooltip),
        (nameof(Provider), r => r.Provider),
        (nameof(ProviderGlyph), r => r.ProviderGlyph),
        (nameof(IsCodex), r => r.IsCodex),
        (nameof(ContextPct), r => r.ContextPct),
        (nameof(ContextDisplay), r => r.ContextDisplay),
        (nameof(ContextTokensDisplay), r => r.ContextTokensDisplay),
        (nameof(IdleDisplay), r => r.IdleDisplay),
        (nameof(LastTool), r => r.LastTool),
        (nameof(Cwd), r => r.Cwd),
        (nameof(Version), r => r.Version),
        (nameof(ApiError), r => r.ApiError),
        (nameof(RowTooltip), r => r.RowTooltip),
        (nameof(LastChanged), r => r.LastChanged),
        (nameof(SubagentsActive), r => r.SubagentsActive),
        (nameof(HasActiveSubagents), r => r.HasActiveSubagents),
        (nameof(SubagentTooltip), r => r.SubagentTooltip),
        (nameof(IsBackgroundAgent), r => r.IsBackgroundAgent),
        (nameof(HostExited), r => r.HostExited),
    };

    public SessionInfo Info => _s;

    public int Pid => _s.Pid;
    public string Name =>
        IsBackgroundAgent ? CompanionName(_s.DisplayName)
        : _s.Name.Length > 0 ? _s.Name
        : _s.Title.Length > 0 && !LooksLikeId(_s.Title) ? DeckPane.DeckTab.StripMark(_s.Title)
        : Host.Title.Length > 0 && !LooksLikeId(Host.Title) ? DeckPane.DeckTab.StripMark(Host.Title)
        : _s.Provider == SessionProvider.Codex ? "Codex"
        : _s.SessionId.Length > 0 ? _s.ShortId
        : Host.Provider;

    /// <summary>A bare uuid or hex handle is not a name worth showing; the provider's word is.</summary>
    static bool LooksLikeId(string s) => Regex.IsMatch(s.Trim(), "^[0-9a-fA-F]{8}(-[0-9a-fA-F]{4}){3}-[0-9a-fA-F]{12}$|^[0-9a-fA-F]{12,}$");

    // --- background agents (companion threads driven by another app, not a terminal) ---

    /// <summary>
    /// A thread another app is driving through the codex app server (the Claude Code codex plugin's
    /// "Codex Companion Task" second opinions, IDE extensions). Live and worth listing, but it has no
    /// terminal window — so double-click must not hunt for one, and the row wears an agent badge
    /// instead of pretending to be a session you could sit in.
    /// </summary>
    public bool IsBackgroundAgent => _s.Kind == "companion";

    /// <summary>
    /// The plugin names its threads "Codex Companion Task: &lt;task&gt;…"; the badge already says
    /// "agent", so the row shows just the task text. The raw name stays in the tooltip.
    /// </summary>
    internal static string CompanionName(string name)
    {
        const string prefix = "Codex Companion Task";
        string n = name.Trim();
        if (n.StartsWith(prefix, StringComparison.OrdinalIgnoreCase))
        {
            n = n.Substring(prefix.Length).TrimStart(':', ' ');
            if (n.StartsWith("<task>", StringComparison.OrdinalIgnoreCase)) n = n.Substring(6);
            n = n.Trim();
        }
        return n.Length > 0 ? n : "Codex agent";
    }
    public string Status => _s.Status;                            // raw status (optional column)
    public bool HostExited => Host.HasExited;
    /// <summary>
    /// A session whose own turn is over but whose subagents are still streaming, or whose Codex
    /// tasks are still running, is not done: it shows as Scheduled, since their end brings it back.
    /// A background shell does not: it can outlive the turn by hours while the session waits for
    /// the person, so it counts in the badge only and the turn's end shows as Completed.
    /// </summary>
    public SessionState State
    {
        get
        {
            if (Host.HasExited) return SessionState.Idle;
            if (_s.ApiError) return SessionState.Error;
            var state = SessionStateMap.FromStatus(_s.Status);
            if (state is SessionState.Completed or SessionState.Idle && _s.SubagentsActive + _s.BackgroundTasks > 0) return SessionState.Scheduled;
            return state;
        }
    }

    /// <summary>What the status glyph means, for its tooltip; the legend used to live at the bottom of the window.</summary>
    public string StateTooltip => Host.HasExited ? "Ended" : State switch
    {
        SessionState.Working => "Working",
        SessionState.Awaiting => "Awaiting you",
        SessionState.Scheduled => "Scheduled",
        SessionState.Completed => IsUnread ? "Unread" : "Completed",
        SessionState.Error => "Error",
        _ => "Idle",
    };

    DateTime _readAt = DateTime.MaxValue;
    DateTime _stateSince;
    SessionState _stateFor;

    /// <summary>
    /// When the row entered its current state. <see cref="LastChanged"/> moves on every hook event,
    /// the idle notification a minute after a turn included, so it cannot say when the turn ended.
    /// </summary>
    public DateTime StateSince => _stateSince;

    void TrackState(bool force = false)
    {
        var state = State;
        if (!force && _stateSince != default && state == _stateFor)
        {
            if (state == SessionState.Completed
                && _held == DateTime.MinValue
                && Host.AgentStatus == "idle"
                && Host.LastEvent is "Stop" or "Interrupt"
                && Host.StatusAt is DateTime hostAt
                && hostAt.ToUniversalTime() > _stateSince.ToUniversalTime())
            {
                _stateSince = hostAt.ToLocalTime();
            }
            return;
        }
        _stateFor = state;
        _stateSince = LastChanged;
    }

    bool _front;

    /// <summary>This session's tab is the one in front of the deck: where typing goes. Set by the window from the deck.</summary>
    public bool IsFront
    {
        get => _front;
        set
        {
            if (_front == value) return;
            _front = value;
            PropertyChanged?.Invoke(this, new PropertyChangedEventArgs(nameof(IsFront)));
        }
    }

    /// <summary>Finished a turn since it was last in view: results are waiting. Set from the window's ledger.</summary>
    public bool IsUnread => State == SessionState.Completed && !Host.HasExited && _stateSince.ToUniversalTime() > _readAt;

    /// <summary>When the session was last in view (UTC); <see cref="DateTime.MinValue"/> for never. Returns whether the badge changed.</summary>
    public bool SetReadAt(DateTime readAtUtc)
    {
        bool was = IsUnread;
        _readAt = readAtUtc;
        if (was == IsUnread) return false;
        var h = PropertyChanged;
        if (h != null) foreach (var name in new[] { nameof(IsUnread), nameof(StateTooltip) }) h(this, new PropertyChangedEventArgs(name));
        return true;
    }
    public bool ApiError => _s.ApiError;

    /// <summary>When the status last changed — secondary sort key (most-recent-first within each group).</summary>
    public DateTime LastChanged => _held != DateTime.MinValue ? _held : _s.StatusUpdatedAt > DateTime.MinValue ? _s.StatusUpdatedAt : _s.UpdatedAt;

    DateTime _held = DateTime.MinValue;

    static readonly HashSet<string> TurnEvents = new(StringComparer.Ordinal)
        { "UserPromptSubmit", "PreToolUse", "PostToolUse", "PermissionRequest", "Stop", "Interrupt" };

    /// <summary>The host has run a turn since it started; a resume or an idle notification is not one.</summary>
    bool HasTakenATurn => TurnEvents.Contains(Host.LastEvent);

    /// <summary>
    /// A session brought back in a new host (restart, reboot resume) reports its startup as a status
    /// change. Until it takes a turn, it keeps <paramref name="settledAt"/>, the time it last settled
    /// before this host, so it keeps its place in its group.
    /// </summary>
    public void Hold(DateTime settledAt)
    {
        if (settledAt == DateTime.MinValue || HasTakenATurn) return;
        if (settledAt.ToUniversalTime() >= Host.StartedAt.ToUniversalTime()) return;
        _held = settledAt;
        TrackState(force: true);
    }

    int? _heldPriority;

    /// <summary>
    /// This row stands for a session restarted out of the row that had <paramref name="groupedAs"/>,
    /// <paramref name="lastChanged"/> and <paramref name="sortPriority"/>. It keeps that row's place
    /// in the list until it takes a turn: a restart passes through starting-up states that would
    /// otherwise bounce the row between bands.
    /// </summary>
    public void Inherit(string groupedAs, DateTime lastChanged, int? sortPriority = null)
    {
        GroupedAs = groupedAs;
        Hold(lastChanged);
        if (_held != DateTime.MinValue && sortPriority is int p) _heldPriority = p;
    }

    readonly bool _hosted;

    /// <summary>What a group membership is keyed on: the conversation running in the pane once known, else the host.</summary>
    public string GroupKey => LiveSessionId.Length > 0 ? LiveSessionId : Host.Id;

    /// <summary>The key by the host record alone; a membership stored under it moves to <see cref="GroupKey"/>.</summary>
    public string HostGroupKey => Host.SessionId.Length > 0 ? Host.SessionId : Host.Id;

    /// <summary>The key this row was grouped under last time; when the key changes (the session
    /// switched conversation, or first learned its id) the membership is moved to the new key.</summary>
    public string GroupedAs { get; set; } = "";

    /// <summary>"" for ungrouped, which sorts first.</summary>
    public string GroupName { get; private set; } = "";
    public int GroupOrder { get; private set; }

    public void SetGroup(string name, int order)
    {
        if (GroupName == name && GroupOrder == order) return;
        GroupName = name; GroupOrder = order;
        var h = PropertyChanged;
        if (h == null) return;
        h(this, new PropertyChangedEventArgs(nameof(GroupOrder)));
        h(this, new PropertyChangedEventArgs(nameof(GroupName)));
    }

    // --- background work this session has in flight ---

    /// <summary>
    /// One badge for everything this session has running elsewhere: its own Task subagents, plus any
    /// headless Codex threads it started (which used to appear as rows of their own that you couldn't
    /// click into — see <see cref="CodexAttribution"/>). They're counted together because the question
    /// the badge answers is "is this session waiting on something?", and the tooltip splits them.
    /// </summary>
    /// <summary>Shell chains under the CLI, less the one that is a foreground Bash call in progress.</summary>
    int BackgroundShells => _s.Status == "busy" && string.Equals(_s.LastTool, "Bash", StringComparison.OrdinalIgnoreCase)
        ? Math.Max(0, _s.BackgroundShells - 1)
        : _s.BackgroundShells;
    public int SubagentsActive => _s.SubagentsActive + _s.BackgroundTasks + Math.Max(_s.BackgroundWork, BackgroundShells);
    public bool HasActiveSubagents => SubagentsActive > 0;

    public string SubagentTooltip
    {
        get
        {
            var parts = new List<string>();
            if (_s.SubagentsTotal > 0)
                parts.Add($"{_s.SubagentsActive} subagent{(_s.SubagentsActive == 1 ? "" : "s")} working · {_s.SubagentsTotal} this session");
            if (_s.BackgroundTasks > 0)
                parts.Add($"{_s.BackgroundTasks} Codex task{(_s.BackgroundTasks == 1 ? "" : "s")} running (no terminal)");
            if (_s.BackgroundWork > 0)
                parts.Add($"{_s.BackgroundWork} background task{(_s.BackgroundWork == 1 ? "" : "s")} (shell, monitor or loop) still writing output");
            if (BackgroundShells > 0)
                parts.Add($"{BackgroundShells} background shell{(BackgroundShells == 1 ? "" : "s")} running");
            return string.Join("\n", parts);
        }
    }

    /// <summary>Multi-line hover summary so you can eyeball anything odd (model / context / cwd / ids).</summary>
    public string RowTooltip
    {
        get
        {
            var lines = new List<string>
            {
                _s.DisplayName,
                $"Model: {(_s.Model.Length > 0 ? _s.Model : "—")}{(HasEffort ? $" · {_s.Effort} effort" : "")}",
            };
            if (IsBackgroundAgent)
                lines.Insert(1, "Background agent — driven by another app; no terminal window");
            if (Host.HasExited)
                lines.Insert(1, "Session ended — click the X to remove");
            lines.AddRange(new[]
            {
                $"Context: {ContextPct}% ({ContextTokensDisplay} of {Window / 1000}k)",
                $"Status: {_s.Status}{(_s.ApiError ? " · API ERROR" : "")}{(LastTool.Length > 0 ? $" · {LastTool}" : "")}",
                $"Folder: {_s.Cwd}",
                $"{ProviderName} · PID {_s.Pid} · {ShortId} · v{_s.Version}",
            });
            if (UpdatePending) lines.Add($"Update installed: v{InstalledVersions.For(_s.Provider)} · restarts when idle, or right-click to restart now");
            if (HostBehind) lines.Add(Host.IsChat && Host.Protocol >= SessionDeck.Host.HostRecord.CurrentProtocol
                ? SessionScanner.CanResume(TranscriptPath, true)
                    ? "Deck updated: this chat is missing newer features until it restarts · restarts when idle, or right-click to restart now"
                    // Nothing restarts it by itself: a restart ends an agent's timers and subagents, and is the person's to choose.
                    : "Deck updated: this chat can show different things here and on the phone until it restarts · right-click to restart now"
                : "Deck updated: this pane cannot open on the phone until it restarts · restarts when idle, or right-click to restart now");
            if (_s.SubagentsActive > 0) lines.Add($"Subagents: {_s.SubagentsActive} working / {_s.SubagentsTotal} this session");
            if (_s.ApiError && _s.ErrorText.Length > 0) lines.Add(_s.ErrorText);
            return string.Join("\n", lines);
        }
    }
    public int SortPriority => _heldPriority is int held && _held != DateTime.MinValue ? held : Host.HasExited ? 8 : State switch
    {
        SessionState.Error => 0,      // API error / stuck — top
        SessionState.Awaiting => 1,   // needs your feedback
        SessionState.Working => 2,    // actively running
        SessionState.Scheduled => 3,  // waiting on a timer / background work, not on you
        SessionState.Completed => 4,  // done / idle — bottom
        SessionState.Idle => 5,
        _ => 9,
    };

    public string ShortId => _s.ShortId;
    public string Model => _s.Model;                              // raw model id (optional column)
    public string ModelChip => FriendlyModel(_s.Model);
    public bool HasModel => _s.Model.Length > 0;

    /// <summary>Reasoning effort of the latest turn. Both CLIs report one; empty means none was seen,
    /// which keeps the trailing text collapsed rather than rendering a stray separator.</summary>
    public string Effort => _s.Effort;
    public bool HasEffort => _s.Effort.Length > 0;
    public string ModelTooltip => HasModel
        ? $"{ProviderName} · {_s.Model}{(HasEffort ? $" · {_s.Effort} effort" : "")}"
        : "";

    // --- provider ---
    public SessionProvider Provider => _s.Provider;
    public bool IsCodex => _s.Provider == SessionProvider.Codex;
    public string ProviderName => _s.Provider switch { SessionProvider.Codex => "Codex", SessionProvider.Agy => "Antigravity", SessionProvider.OpenCode => "OpenCode", SessionProvider.Aeh => "AEH", _ => "Claude Code" };
    /// <summary>Marker inside the model pill. Shapes rather than letters — two of the CLIs start
    /// with a C, so a glyph tells them apart faster than initials do.</summary>
    public string ProviderGlyph => _s.Provider switch { SessionProvider.Codex => "◆", SessionProvider.Agy => "◈", SessionProvider.OpenCode => "◇", SessionProvider.Aeh => "✦", _ => "✳" };

    /// <summary>This session's context size — the model's own when we know it (Codex reports it per
    /// turn), otherwise the app-wide default.</summary>
    long Window => _s.ContextWindow > 0 ? _s.ContextWindow : ContextWindow;

    public int ContextPct => Window > 0
        ? (int)Math.Min(100.0, Math.Round(_s.ContextTokens * 100.0 / Window, MidpointRounding.AwayFromZero))  // round (match the status line), not truncate
        : 0;
    public string ContextDisplay => $"{ContextPct}%";
    public string ContextTokensDisplay => _s.ContextDisplay;      // e.g. "173.2k" (optional column)
    public string IdleDisplay => HumanizeIdle(_s.IdleSeconds);
    public string LastTool => _s.LastTool;
    public string Cwd => _s.Cwd;
    public string Version => _s.Version;

    /// <summary>The CLI on disk is newer than the one this session is running; a restart picks it up.</summary>
    public bool UpdatePending => !Host.HasExited && InstalledVersions.IsBehind(_s.Provider, _s.Version);

    /// <summary>The host runs from a copy older than this deck and lacks something the deck now relies on (the phone cannot open it); a restart moves the session onto the current host.</summary>
    public bool HostBehind => !Host.HasExited && IsBehind(Host);

    /// <summary>The host started with a different routing/proxy env var (e.g. CLOUD_CODE_URL) than the current Registry value; a restart picks up the current routing.</summary>
    public bool EnvBehind => !Host.HasExited && IsEnvBehind(Host);

    /// <summary>A host an update left behind: a terminal by its protocol, a chat also by what its chat side can do.</summary>
    internal static bool IsBehind(Host.HostRecord host) =>
        host.Protocol < SessionDeck.Host.HostRecord.CurrentProtocol || host.IsChat && host.ChatRevision < SessionDeck.Host.ChatStream.Revision;

    /// <summary>
    /// Whether the host's routing variable differs from the current Registry value. Profile/wrapper
    /// sessions manage their own endpoint and are excluded. For legacy hosts without <c>RoutingEnv</c>,
    /// inspect the live host's environment block once; if unreadable, stay conservative and return false.
    /// </summary>
    internal static bool IsEnvBehind(Host.HostRecord host, Func<string, string?>? desiredReader = null, Func<Host.HostRecord, string?>? legacyReader = null)
    {
        if (host.Profile.Length > 0) return false;
        string name = FreshEnvironment.RoutingVarFor(host.Provider);
        if (name.Length == 0) return false;
        string desired = FreshEnvironment.RoutingEnvFor(host.Provider, desiredReader ?? FreshEnvironment.ReadCurrent);
        string? actual = host.RoutingEnv;
        if (actual == null)
        {
            if (host.HostPid <= 0) return false;
            string? raw = (legacyReader ?? (h => FreshEnvironment.ReadHostProcessEnvVar(h.HostPid, h.HostStartTicks, name)))(host);
            if (raw == null) return false;
            string trimmed = raw.Trim();
            actual = trimmed.Length > 0 ? $"{name}={trimmed}" : "";
        }
        return !string.Equals(actual, desired, StringComparison.Ordinal);
    }

    /// <summary>What an automatic restart for routing-env drift is recorded against, per provider.</summary>
    public (string Kind, string Target) EnvUpkeepTarget => EnvTarget(Provider, Host);

    internal static (string Kind, string Target) EnvTarget(SessionProvider provider, Host.HostRecord host, Func<string, string?>? desiredReader = null)
    {
        string desired = FreshEnvironment.RoutingEnvFor(host.Provider, desiredReader ?? FreshEnvironment.ReadCurrent);
        return (AutoRestartLedger.EnvKind(provider), $"env-{(desired.Length > 0 ? desired : "none")}");
    }

    /// <summary>What an automatic restart of this host is recorded against, so it happens once per thing to catch up to.</summary>
    public (string Kind, string Target) HostUpkeepTarget => UpkeepTarget(Host);

    internal static (string Kind, string Target) UpkeepTarget(Host.HostRecord host) =>
        host.IsChat && host.Protocol >= SessionDeck.Host.HostRecord.CurrentProtocol
            ? (AutoRestartLedger.ChatHost, $"chat-host-{SessionDeck.Host.ChatStream.Revision}")
            : (AutoRestartLedger.HostProtocol, $"host-protocol-{SessionDeck.Host.HostRecord.CurrentProtocol}");

    /// <summary>Restart means end the child and start the same session again; both CLIs need the id for that.</summary>
    public bool CanRestart => LiveSessionId.Length > 0;

    /// <summary>
    /// The conversation actually running in the pane. The registry entry for the live process wins
    /// over the host record: a session started by hand inside the pane, or switched with /resume
    /// before the host followed such switches, is only known there.
    /// </summary>
    public string LiveSessionId => _s.SessionId.Length > 0 ? _s.SessionId : Host.SessionId;

    /// <summary>Where the CLI keeps this session's conversation, from the hook if the scanner has not said.</summary>
    public string TranscriptPath => _s.TranscriptPath.Length > 0 ? _s.TranscriptPath : Host.TranscriptPath;

    static string HumanizeIdle(int sec)
    {
        if (sec < 0) return "";
        if (sec < 60) return $"{sec}s";
        if (sec < 3600) return $"{sec / 60}m";
        return $"{sec / 3600}h {sec % 3600 / 60}m";
    }

    /// <summary>
    /// Model id -> short pill text. The minor version is optional on purpose: ids run both
    /// <c>claude-opus-4-8</c> (-> "Opus 4.8") and <c>claude-opus-5</c> / <c>claude-fable-5</c>
    /// (-> "Opus 5" / "Fable 5"). Requiring the second number is what made the newer ids fall
    /// through and render raw. A trailing date (<c>claude-haiku-4-5-20251001</c>) and a bracketed
    /// variant (<c>claude-opus-5[1m]</c>) are both ignored — the tooltip carries the full id.
    /// </summary>
    static string FriendlyModel(string id)
    {
        if (string.IsNullOrEmpty(id)) return "";

        string raw = id;
        int bracket = raw.IndexOf('[');
        if (bracket > 0) raw = raw.Substring(0, bracket);

        var m = Regex.Match(raw, @"\b(opus|sonnet|haiku|fable)-(\d+)(?:-(\d+))?", RegexOptions.IgnoreCase);
        if (m.Success)
        {
            string fam = Title(m.Groups[1].Value);
            string ver = m.Groups[3].Success ? $"{m.Groups[2].Value}.{m.Groups[3].Value}" : m.Groups[2].Value;
            return $"{fam} {ver}";
        }

        // Codex: gpt-5.6-sol -> "Sol", gpt-5.6-codex -> "Codex", plain gpt-5.6 -> "GPT-5.6".
        // The named variant is the part that distinguishes them in practice, so it wins the pill.
        m = Regex.Match(raw, @"^gpt-([\d.]+)(?:-([a-z0-9]+))?$", RegexOptions.IgnoreCase);
        if (m.Success)
            return m.Groups[2].Success && m.Groups[2].Value.Length > 0
                ? Title(m.Groups[2].Value)
                : $"GPT-{m.Groups[1].Value}";

        // Antigravity: gemini-4-argon-medium -> "Argon 4", gemini-3.5-flash -> "Flash 3.5"; the effort suffix is shown separately.
        m = Regex.Match(raw, @"^gemini-([\d.]+)-([a-z]+)(?:-(?:low|medium|high|xhigh|max))?$", RegexOptions.IgnoreCase);
        if (m.Success) return $"{Title(m.Groups[2].Value)} {m.Groups[1].Value}";

        return raw;
    }

    /// <summary>The effort an Antigravity model id carries in its last segment, or empty.</summary>
    public static string EffortOfModel(string id)
    {
        var m = Regex.Match(id, @"^gemini-[\d.]+-[a-z]+-(low|medium|high|xhigh|max)$", RegexOptions.IgnoreCase);
        return m.Success ? m.Groups[1].Value.ToLowerInvariant() : "";
    }

    static string Title(string s) =>
        char.ToUpperInvariant(s[0]) + s.Substring(1).ToLowerInvariant();

    public event PropertyChangedEventHandler? PropertyChanged;
}
