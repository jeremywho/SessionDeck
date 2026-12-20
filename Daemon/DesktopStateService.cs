using System.IO;
using System.Runtime.InteropServices;
using System.Text.Json;
using SessionDeck.Gateway;
using SessionDeck.Host;

namespace SessionDeck.Daemon;

/// <summary>
/// The daemon's one owner of the session list and the state around it: settings, the read ledger, groups,
/// the crash-recovery registry, and the rows the scan pairs with hosts. Builds the phone's catalog and the
/// desktop's richer list from the same rows, so both see one order and one answer to "is this unread".
/// <para>Scans run outside <see cref="_gate"/> and one at a time; every mutation and projection runs inside it.
/// <see cref="Changed"/> and <see cref="SettingsChanged"/> are raised after the lock is released.</para>
/// </summary>
internal sealed class DesktopStateService : IDisposable
{
    static readonly TimeSpan ReadLedgerKeep = TimeSpan.FromDays(30);
    static readonly JsonSerializerOptions SettingsFile = new() { WriteIndented = true };

    readonly object _gate = new();
    readonly object _scanGate = new();
    readonly object _saveGate = new();
    readonly string _settingsPath;
    readonly string _dataDir;
    readonly Func<bool, ScanResult> _scan;
    readonly bool _manageRegistry;
    readonly bool _mirrorPhoneRead;

    Settings _settings;
    readonly Dictionary<string, SessionRow> _rows = new(StringComparer.OrdinalIgnoreCase);
    readonly Dictionary<string, Succession> _successors = new(StringComparer.OrdinalIgnoreCase);
    readonly HashSet<string> _phoneEndsDone = new(StringComparer.OrdinalIgnoreCase);
    Dictionary<string, string> _chatSessions = new(StringComparer.OrdinalIgnoreCase);
    List<SessionInfo> _external = new();
    List<SessionInfo> _unowned = new();
    HashSet<SessionInfo> _insideDeck = new();
    volatile bool _owned;
    (DateTime WriteUtc, long Length) _settingsStamp;
    (DateTime WriteUtc, long Length) _settledStamp;
    Dictionary<string, long> _settledFromFile = new(StringComparer.OrdinalIgnoreCase);

    IReadOnlyList<CatalogEntry> _mobile = Array.Empty<CatalogEntry>();
    DesktopSessionsPayload _desktop = DesktopSessionsPayload.Empty;
    IReadOnlyDictionary<string, HostRecord> _hostsById = new Dictionary<string, HostRecord>(StringComparer.OrdinalIgnoreCase);
    string _signature = "";

    long _saveSeq;
    long _savedSeq;
    int _wanted;

    readonly List<FileSystemWatcher> _watchers = new();
    RefreshDebouncer? _debouncer;
    Timer? _poll;
    readonly CancellationTokenSource _stop = new();
    Thread? _probe;
    ConsoleCtrlHandler? _ctrlHandler;
    volatile bool _disposed;

    sealed record Succession(string GroupedAs, DateTime LastChanged, int SortPriority);

    /// <param name="settingsPath">Defaults to <c>settings.json</c> in <paramref name="dataDir"/>.</param>
    /// <param name="scan">Defaults to <see cref="SessionPipeline.Scan"/>.</param>
    /// <param name="manageRegistry">Writes <c>active-sessions.json</c> and carries out phone ends; false for tests, which must not touch the static registry.</param>
    /// <param name="dataDir">Where <c>phone-read.json</c>, <c>phone-ended.json</c> and <c>hosts\</c> are; defaults to <see cref="Settings.DataDir"/>.</param>
    /// <param name="mirrorPhoneRead">Also writes desktop read marks to <c>phone-read.json</c>, which the WPF window still folds in while both run.</param>
    /// <param name="phoneRead">The gateway's own store, so the two write that file through one map; see <see cref="PhoneRead"/>.</param>
    /// <param name="desktopOwned">False while the WPF window may still own <c>settings.json</c> and <c>active-sessions.json</c>; see <see cref="DesktopOwned"/>.</param>
    public DesktopStateService(string? settingsPath = null, Func<bool, ScanResult>? scan = null, bool manageRegistry = true, string? dataDir = null, bool mirrorPhoneRead = true, PhoneReadStore? phoneRead = null, bool desktopOwned = true)
    {
        _dataDir = dataDir ?? Settings.DataDir;
        _settingsPath = settingsPath ?? Path.Combine(_dataDir, "settings.json");
        _scan = scan ?? SessionPipeline.Scan;
        _manageRegistry = manageRegistry;
        _owned = desktopOwned;
        if (manageRegistry)
        {
            SettledAt = SessionRegistry.SettledAt;
            ForgetSession = SessionRegistry.Forget;
            KillHost = HostManager.Kill;
            ForgetHost = HostManager.Forget;
        }

        // Load fills in new defaults and saves them, and sets aside a file that does not parse: both are writes.
        _settings = desktopOwned ? Settings.Load(_settingsPath) : PeekSettings();
        var phoneMarks = PhoneReadStore.Read(PhoneReadPath);
        if (_settings.ReadAt != null && phoneMarks.Count > 0 && new ReadLedger(_settings.ReadAt).Merge(phoneMarks)) SaveSettings();
        _mirrorPhoneRead = mirrorPhoneRead;
        PhoneRead = phoneRead;
    }

    /// <summary>
    /// Whether this service owns <c>settings.json</c>, <c>active-sessions.json</c> and the phone-end cleanup. Until a
    /// desktop client claims it (<see cref="TakeOwnership"/>), the WPF window may be running and writing those files, so
    /// this service only reads them: settings are re-read from disk when they change, nothing is saved, no record is
    /// pruned, and the crash-recovery registry is left alone.
    /// </summary>
    public bool DesktopOwned => _owned;

    /// <summary>Raised outside the lock each time <see cref="TakeOwnership"/> succeeds.</summary>
    public event Action? OwnershipTaken;

    /// <summary>Raised outside the lock each time <see cref="ReleaseOwnership"/> succeeds.</summary>
    public event Action? OwnershipReleased;

    /// <summary>Become the single writer, starting from the settings and the registry on disk now. Returns false when already the owner.</summary>
    public bool TakeOwnership()
    {
        if (_owned) return false;
        var fresh = Settings.Load(_settingsPath);
        bool changed;
        lock (_gate)
        {
            if (_owned) return false;
            _settings = fresh;
            if (_manageRegistry) SessionRegistry.Reload();
            _owned = true;
            changed = Project();
        }
        try { OwnershipTaken?.Invoke(); }
        catch (Exception ex) { App.LogError(ex); }
        SettingsChanged?.Invoke();
        if (changed) Changed?.Invoke();
        return true;
    }

    /// <summary>
    /// Go back to reading: the WPF window may own the files again. Once this returns, no settings save is in flight
    /// and none starts, and the next scan re-reads <c>settings.json</c>. Returns false when not the owner.
    /// </summary>
    public bool ReleaseOwnership()
    {
        if (!_owned) return false;
        lock (_saveGate)
        lock (_gate)
        {
            if (!_owned) return false;
            _owned = false;
            _settingsStamp = default;
            _savedSeq = _saveSeq;
        }
        try { OwnershipReleased?.Invoke(); }
        catch (Exception ex) { App.LogError(ex); }
        return true;
    }

    Settings PeekSettings()
    {
        _settingsStamp = Stamp(_settingsPath);
        return Settings.Peek(_settingsPath);
    }

    static (DateTime, long) Stamp(string path)
    {
        try
        {
            var fi = new FileInfo(path);
            return fi.Exists ? (fi.LastWriteTimeUtc, fi.Length) : default;
        }
        catch (IOException) { return default; }
    }

    /// <summary>Not owned: the settings as the window last saved them, or null when the file has not changed.</summary>
    Settings? ReloadIfChanged()
    {
        if (_owned) return null;
        var stamp = Stamp(_settingsPath);
        if (stamp == _settingsStamp) return null;
        _settingsStamp = stamp;
        return Settings.Peek(_settingsPath);
    }

    /// <summary>Not owned: settled times as the window last wrote them, re-read when the file changes, like the old gateway.</summary>
    DateTime SettledFromFile(string sessionId)
    {
        string path = Path.Combine(_dataDir, "active-sessions.json");
        var stamp = Stamp(path);
        if (stamp != _settledStamp)
        {
            _settledFromFile = stamp == default ? new(StringComparer.OrdinalIgnoreCase) : SessionRegistry.ReadSettled(path);
            _settledStamp = stamp;
        }
        return sessionId.Length > 0 && _settledFromFile.TryGetValue(sessionId, out var ms) && ms > 0
            ? DateTimeOffset.FromUnixTimeMilliseconds(ms).LocalDateTime
            : DateTime.MinValue;
    }

    /// <summary>
    /// The store desktop marks are mirrored through when one was handed in. A <see cref="PhoneReadStore"/> rewrites the
    /// whole file from the map it holds, so two stores over one file erase each other's marks.
    /// </summary>
    public PhoneReadStore? PhoneRead { get; }

    string PhoneReadPath => Path.Combine(_dataDir, PhoneReadStore.FileName);
    string PhoneEndPath => Path.Combine(_dataDir, PhoneEndStore.FileName);
    internal string HostsDir => Path.Combine(_dataDir, "hosts");

    internal Func<DateTime> UtcNow { get; set; } = () => DateTime.UtcNow;
    internal Func<string, DateTime>? SettledAt { get; set; }
    internal Action<string>? ForgetSession { get; set; }
    internal Action<HostRecord>? KillHost { get; set; }
    internal Action<HostRecord>? ForgetHost { get; set; }

    /// <summary>The mobile catalog or the desktop list differs from the last build.</summary>
    public event Action? Changed;

    /// <summary>A setting changed through <see cref="PatchSettings"/>, <see cref="MutateSettings"/> or <see cref="UpdateGroups"/>.</summary>
    public event Action? SettingsChanged;

    /// <summary>For phones and the LAN: no port, no token.</summary>
    public IReadOnlyList<CatalogEntry> MobileCatalog { get { lock (_gate) return _mobile; } }

    /// <summary>For the loopback desktop only: carries each host's port and token.</summary>
    public DesktopSessionsPayload DesktopSessions { get { lock (_gate) return _desktop; } }

    public IReadOnlyDictionary<string, HostRecord> HostsById { get { lock (_gate) return _hostsById; } }

    /// <summary>A copy: the live instance is this service's alone to write.</summary>
    public Settings SettingsSnapshot()
    {
        lock (_gate) return Clone(_settings);
    }

    // ---------------- scanning ----------------

    /// <summary>
    /// Scan, pair, and rebuild both lists. One scan runs at a time; a call that arrives while one runs
    /// returns at once and the running one scans again after it, so a burst of requests costs two scans.
    /// </summary>
    public void Rebuild(bool prune = true)
    {
        Interlocked.Exchange(ref _wanted, 1);
        while (true)
        {
            if (!Monitor.TryEnter(_scanGate)) return;
            try
            {
                while (Interlocked.Exchange(ref _wanted, 0) == 1 && !_disposed) Apply(_scan(prune && _owned));
            }
            finally { Monitor.Exit(_scanGate); }
            if (Volatile.Read(ref _wanted) == 0 || _disposed) return;
        }
    }

    void SafeRebuild()
    {
        try { Rebuild(); }
        catch (Exception ex) { App.LogError(ex); }
    }

    void Apply(ScanResult scan)
    {
        var claimed = new HashSet<SessionInfo>();
        var pairs = SessionPipeline.Pair(scan, claimed);
        var external = scan.Sessions.Where(s => !claimed.Contains(s)).ToList();
        var insideDeck = InsideDeck(external, scan.Hosts, scan.Parents);
        var phoneRead = PhoneReadStore.Read(PhoneReadPath);
        var now = UtcNow();
        var reloaded = ReloadIfChanged();
        bool owned = _owned;
        var settledAt = owned || !_manageRegistry ? SettledAt : SettledFromFile;

        bool save = false;
        bool changed;
        List<SessionInfo> restorable;
        var settled = new Dictionary<SessionInfo, DateTime?>();
        var profileOf = new Dictionary<SessionInfo, string>();
        var kindOf = new Dictionary<SessionInfo, string>();
        Dictionary<string, string> chatsBefore, chatsNow;
        List<HostRecord> hosts;
        lock (_gate)
        {
            if (reloaded != null && !_owned) _settings = reloaded;
            var seen = new HashSet<string>(StringComparer.OrdinalIgnoreCase);
            foreach (var (host, info) in pairs)
            {
                seen.Add(host.Id);
                if (_rows.TryGetValue(host.Id, out var row)) { row.Update(info, host); continue; }
                row = new SessionRow(host, info);
                if (_successors.Remove(host.Id, out var from)) row.Inherit(from.GroupedAs, from.LastChanged, from.SortPriority);
                else if (settledAt != null && row.LiveSessionId.Length > 0) row.Hold(settledAt(row.LiveSessionId));
                _rows[host.Id] = row;
            }
            foreach (var gone in _rows.Keys.Where(k => !seen.Contains(k)).ToList()) _rows.Remove(gone);
            _external = external;
            _insideDeck = insideDeck;
            _unowned = scan.Unowned;

            if (SessionGroup.Apply(_settings.SessionGroups, _rows.Values)) save = true;

            if (_settings.ReadAt == null && _rows.Count > 0)
            {
                _settings.ReadAt = new();
                var seed = new ReadLedger(_settings.ReadAt);
                foreach (var row in _rows.Values) seed.MarkRead(row.LiveSessionId, now);
                save = true;
            }
            if (_settings.ReadAt != null)
            {
                var ledger = new ReadLedger(_settings.ReadAt);
                if (phoneRead.Count > 0 && ledger.Merge(phoneRead)) save = true;
                if (ledger.Prune(_rows.Values.Select(r => r.LiveSessionId), now, ReadLedgerKeep) > 0) save = true;
            }

            restorable = new List<SessionInfo>();
            foreach (var row in _rows.Values)
            {
                var h = row.Host;
                var info = row.Info;
                if ((h.HasExited && !h.WasKilled) || h.AgentStatus == "ended" || info.SessionId.Length == 0 || !(h.IsChat || IsRestorable(info))) continue;
                if (settled.ContainsKey(info)) continue;
                restorable.Add(info);
                settled[info] = row.State is SessionState.Completed or SessionState.Idle ? row.LastChanged : null;
                profileOf[info] = h.Profile;
                kindOf[info] = h.Kind;
            }
            chatsBefore = _chatSessions;
            chatsNow = _rows.Values.Where(r => r.Host.IsChat && !r.Host.HasExited)
                .ToDictionary(r => r.Host.Id, r => r.LiveSessionId, StringComparer.OrdinalIgnoreCase);
            _chatSessions = chatsNow;
            hosts = _rows.Values.Select(r => r.Host).ToList();

            changed = Project();
        }

        if (save) SaveSettings();
        if (owned)
        {
            bool again = false;
            // Ownership can be released while the scan ran; ReleaseOwnership holds _saveGate, so it waits for these writes.
            lock (_saveGate)
            {
                if (_owned)
                {
                    if (_manageRegistry)
                    {
                        SessionRegistry.Snapshot(restorable, s => settled.GetValueOrDefault(s), s => profileOf.GetValueOrDefault(s) ?? "", s => kindOf.GetValueOrDefault(s) ?? "");
                        foreach (string left in SessionRegistry.LeftBehind(chatsBefore, chatsNow)) SessionRegistry.Forget(left);
                    }
                    again = ApplyPhoneEnds(hosts);
                }
            }
            if (again) Interlocked.Exchange(ref _wanted, 1);
        }
        if (changed) Changed?.Invoke();
    }

    /// <summary>
    /// External sessions that run inside a deck host's process tree (a Codex exec under an AGY pane, a second CLI in a
    /// shell tab). Their nearest window is a deck window, so they are never focused or adopted as "elsewhere".
    /// </summary>
    static HashSet<SessionInfo> InsideDeck(List<SessionInfo> external, List<HostRecord> hosts, Dictionary<int, int> parents)
    {
        var inside = new HashSet<SessionInfo>();
        var roots = hosts.SelectMany(h => new[] { h.HostPid, h.ChildPid }).Where(p => p > 0).Append(Environment.ProcessId).Distinct().ToList();
        foreach (var s in external)
            if (s.Pid > 0 && roots.Any(root => SessionPipeline.DescendsFrom(s.Pid, root, parents))) inside.Add(s);
        return inside;
    }

    /// <summary>Is this a session a human sits in front of, and could therefore want back after a reboot? Matches the window's rule.</summary>
    internal static bool IsRestorable(SessionInfo s) => s.Provider switch
    {
        SessionProvider.Codex => s.Kind == "tui",
        SessionProvider.Agy => true,
        _ => s.Kind == "interactive",
    };

    /// <summary>
    /// A session a phone ended is finished here as the window finishes it: forgotten so a reboot does not
    /// bring it back, its host ended again if it still runs, and its record removed once it has stopped.
    /// Returns whether a record was removed, which needs another scan to drop the row.
    /// </summary>
    bool ApplyPhoneEnds(List<HostRecord> hosts)
    {
        if (ForgetSession == null && KillHost == null && ForgetHost == null) return false;
        var ended = PhoneEndStore.Read(PhoneEndPath);
        if (ended.Count == 0) return false;
        bool removed = false;
        List<PhoneEndStore.Step> steps;
        lock (_gate) steps = PhoneEndStore.Plan(ended, hosts, _phoneEndsDone);
        foreach (var step in steps)
        {
            ForgetSession?.Invoke(step.SessionId);
            if (step.Kill) KillHost?.Invoke(step.Host);
            if (!step.Remove) continue;
            ForgetHost?.Invoke(step.Host);
            lock (_gate) _phoneEndsDone.Add(step.Host.Id);
            removed = true;
        }
        return removed;
    }

    /// <summary>
    /// The row that replaces <paramref name="oldHostId"/> (a restart) keeps its group and its place until
    /// it takes a turn, as the window's restart does. Returns false when there is no such row.
    /// </summary>
    public bool RegisterSuccessor(string oldHostId, string newHostId)
    {
        lock (_gate)
        {
            if (!_rows.TryGetValue(oldHostId, out var row)) return false;
            _successors[newHostId] = new Succession(row.GroupedAs, row.LastChanged, row.SortPriority);
            return true;
        }
    }

    /// <summary>A deck host's record, its scanned session, and the conversation it runs now (which follows <c>/resume</c>; the record's id does not).</summary>
    public (HostRecord Host, SessionInfo Info, string LiveSessionId)? HostDetail(string hostId)
    {
        lock (_gate)
            return _rows.TryGetValue(hostId ?? "", out var row) ? (row.Host, row.Info, row.LiveSessionId) : null;
    }

    /// <summary>
    /// A live session outside the deck by id, as the last scan found it, or null. Never a deck host's session and never
    /// one running inside a deck host's process tree, so its process id is safe to kill or to look up a window for.
    /// </summary>
    public SessionInfo? ExternalSession(string sessionId)
    {
        if (string.IsNullOrEmpty(sessionId)) return null;
        lock (_gate)
            return _external.FirstOrDefault(s => !_insideDeck.Contains(s) && s.Pid > 0 && string.Equals(s.SessionId, sessionId, StringComparison.OrdinalIgnoreCase));
    }

    /// <summary>Every session the pull requests board may attribute work to: deck rows, sessions elsewhere, and headless threads no session claimed.</summary>
    public IReadOnlyList<SessionInfo> PrSessions()
    {
        lock (_gate) return _rows.Values.Select(r => r.Info).Concat(_external).Concat(_unowned).ToList();
    }

    /// <summary>How the pull requests board names a session, as the window's <c>DescribeSession</c> does.</summary>
    public AgentView? DescribeSession(string sessionId)
    {
        lock (_gate)
        {
            var row = _rows.Values.FirstOrDefault(r => string.Equals(r.LiveSessionId, sessionId, StringComparison.OrdinalIgnoreCase));
            if (row != null) return new AgentView(row.Name, row.Info.Provider.ToString(), PrSessionView.StateToken(row.State));
            if (_external.FirstOrDefault(s => string.Equals(s.SessionId, sessionId, StringComparison.OrdinalIgnoreCase)) is { } external)
                return new AgentView(external.DisplayName, external.Provider.ToString(),
                    PrSessionView.StateToken(external.ApiError ? SessionState.Error : SessionStateMap.FromStatus(external.Status)));
            return _unowned.FirstOrDefault(s => string.Equals(s.SessionId, sessionId, StringComparison.OrdinalIgnoreCase)) is { } unowned
                ? PrSessionView.DescribeUnowned(unowned) : null;
        }
    }

    // ---------------- projection ----------------

    /// <summary>Rebuild both lists from the rows as they are. Call under <see cref="_gate"/>. Returns whether either differs from the last.</summary>
    bool Project()
    {
        foreach (var row in _rows.Values) row.SetReadAt(ReadAtOf(row));
        bool byName = _settings.RowOrder == Settings.RowOrderName;
        var ordered = (byName
            ? _rows.Values.OrderBy(r => r.GroupOrder).ThenBy(r => r.HostExited).ThenBy(r => r.Name, StringComparer.CurrentCulture)
            : _rows.Values.OrderBy(r => r.GroupOrder).ThenBy(r => r.SortPriority).ThenBy(r => r.Name, StringComparer.CurrentCulture)).ToList();

        var mobile = ordered.Select(r => CatalogEntryOf(r, ReadAtMs(r))).ToList();
        var sessions = ordered.Select(r => DesktopEntryOf(r, ReadAtMs(r))).ToList();
        var external = _external.Select(ExternalEntryOf).ToList();
        var desktop = new DesktopSessionsPayload(sessions, external, _external.Count(s => s.Kind != "companion"));

        _mobile = mobile;
        _desktop = desktop;
        _hostsById = ordered.ToDictionary(r => r.Host.Id, r => r.Host, StringComparer.OrdinalIgnoreCase);

        string signature = SessionCatalog.ToJson(mobile) + "\n" + DesktopJson.ToJson(desktop);
        if (signature == _signature) return false;
        _signature = signature;
        return true;
    }

    long ReadAtMs(SessionRow row) =>
        row.LiveSessionId.Length > 0 && _settings.ReadAt != null && _settings.ReadAt.TryGetValue(row.LiveSessionId, out var ms) ? ms : 0;

    DateTime ReadAtOf(SessionRow row) =>
        ReadAtMs(row) is > 0 and var ms ? DateTimeOffset.FromUnixTimeMilliseconds(ms).UtcDateTime : DateTime.MinValue;

    static long Ms(DateTime at) => at == default || at == DateTime.MinValue ? 0 : new DateTimeOffset(at.ToUniversalTime()).ToUnixTimeMilliseconds();

    static string ProviderOf(SessionRow r) =>
        string.Equals(r.Host.Provider, "Shell", StringComparison.OrdinalIgnoreCase) ? "Shell" : r.Provider.ToString();

    /// <summary>Must stay field-for-field what <see cref="SessionCatalog"/> builds: phones read the same list from either.</summary>
    static CatalogEntry CatalogEntryOf(SessionRow r, long readAtMs) => new(
        r.Host.Id,
        r.LiveSessionId,
        ProviderOf(r),
        r.Name,
        r.ModelChip,
        r.Effort,
        r.State.ToString(),
        r.StateSince == default ? 0 : new DateTimeOffset(r.StateSince.ToUniversalTime()).ToUnixTimeMilliseconds(),
        r.SubagentsActive,
        r.GroupName,
        r.GroupOrder,
        r.SortPriority,
        r.Cwd,
        r.HostExited,
        r.Host.Protocol >= 4 && !r.Host.HasExited && !r.Host.IsChat,
        readAtMs,
        r.Host.Kind,
        r.Host.IsChat && !r.Host.HasExited);

    static DesktopSessionEntry DesktopEntryOf(SessionRow r, long readAtMs)
    {
        var c = CatalogEntryOf(r, readAtMs);
        var info = r.Info;
        return new DesktopSessionEntry
        {
            HostId = c.HostId,
            SessionId = c.SessionId,
            Provider = c.Provider,
            Name = c.Name,
            ModelChip = c.ModelChip,
            Effort = c.Effort,
            State = c.State,
            StateSinceMs = c.StateSinceMs,
            Subagents = c.Subagents,
            Group = c.Group,
            GroupOrder = c.GroupOrder,
            SortPriority = c.SortPriority,
            Cwd = c.Cwd,
            HostExited = c.HostExited,
            MobileReady = c.MobileReady,
            ReadAtMs = c.ReadAtMs,
            Kind = c.Kind,
            ChatReady = c.ChatReady,
            Port = r.Host.Port,
            Token = r.Host.Token,
            Protocol = r.Host.Protocol,
            ChatRevision = r.Host.ChatRevision,
            Pid = r.Pid,
            Version = r.Version,
            RawStatus = r.Status,
            ContextPct = r.ContextPct,
            ContextTokens = info.ContextTokens,
            ContextWindow = info.ContextWindow > 0 ? info.ContextWindow : SessionRow.ContextWindow,
            LastTool = r.LastTool,
            ApiError = r.ApiError,
            ErrorText = info.ErrorText,
            SubagentsTotal = info.SubagentsTotal,
            BackgroundTasks = info.BackgroundTasks,
            BackgroundWork = info.BackgroundWork,
            BackgroundShells = info.BackgroundShells,
            IsBackgroundAgent = r.IsBackgroundAgent,
            IsUnread = r.IsUnread,
            UpdatePending = r.UpdatePending,
            InstalledVersion = InstalledVersions.For(r.Provider),
            HostBehind = r.HostBehind,
            EnvBehind = r.EnvBehind,
            CanRestart = r.CanRestart,
            Profile = r.Host.Profile,
            TranscriptPath = r.TranscriptPath,
            Title = TitleMarks.Strip(info.Title.Length > 0 ? info.Title : r.Host.Title),
            RowTooltip = r.RowTooltip,
            StateTooltip = r.StateTooltip,
            ModelTooltip = r.ModelTooltip,
            SubagentTooltip = r.SubagentTooltip,
            HostPid = r.Host.HostPid,
            ChildPid = r.Host.ChildPid,
            StateUpdatedAtMs = Ms(r.LastChanged),
        };
    }

    static ExternalSessionEntry ExternalEntryOf(SessionInfo s) => new(
        s.SessionId,
        s.Provider.ToString(),
        s.Pid,
        s.DisplayName,
        s.Cwd,
        (s.ApiError ? SessionState.Error : SessionStateMap.FromStatus(s.Status)).ToString(),
        new SessionRow(s).ModelChip,
        s.Kind,
        s.TranscriptPath);

    // ---------------- read ledger ----------------

    /// <summary>The session is being looked at now. Returns whether its mark moved forward.</summary>
    public bool MarkRead(string sessionId, DateTime? nowUtc = null)
    {
        if (string.IsNullOrEmpty(sessionId)) return false;
        var now = nowUtc ?? UtcNow();
        bool changed;
        lock (_gate)
        {
            // Before the first scan seeds the ledger there is nothing to mark against; the seed marks everything read.
            if (_settings.ReadAt == null) return false;
            if (!new ReadLedger(_settings.ReadAt).MarkRead(sessionId, now)) return false;
            changed = Project();
        }
        MirrorToPhone(new[] { sessionId }, now);
        SaveSettings();
        if (changed) Changed?.Invoke();
        return true;
    }

    /// <summary>Every live session that finished a turn out of sight is read now. Returns how many were unread.</summary>
    public int MarkAllRead(DateTime? nowUtc = null)
    {
        var now = nowUtc ?? UtcNow();
        var marked = new List<string>();
        bool changed;
        lock (_gate)
        {
            if (_settings.ReadAt == null) return 0;
            var ledger = new ReadLedger(_settings.ReadAt);
            foreach (var row in _rows.Values)
                if (row.IsUnread && ledger.MarkRead(row.LiveSessionId, now)) marked.Add(row.LiveSessionId);
            if (marked.Count == 0) return 0;
            changed = Project();
        }
        MirrorToPhone(marked, now);
        SaveSettings();
        if (changed) Changed?.Invoke();
        return marked.Count;
    }

    void MirrorToPhone(IEnumerable<string> sessionIds, DateTime now)
    {
        if (!_mirrorPhoneRead) return;
        try
        {
            // Without the gateway's store, one is opened per write so it starts from the file as it is now.
            var store = PhoneRead ?? new PhoneReadStore(PhoneReadPath);
            foreach (var id in sessionIds) store.Mark(id, now);
        }
        catch (Exception ex) { App.LogError(ex); }
    }

    // ---------------- settings ----------------

    /// <summary>Replace the groups (order, names, members, collapsed). Returns the groups as saved.</summary>
    /// <exception cref="ArgumentException">A group has no name, or two share one: rows find their group by name.</exception>
    public List<SessionGroup> UpdateGroups(List<SessionGroup> groups)
    {
        ArgumentNullException.ThrowIfNull(groups);
        var copy = groups.Select(g => new SessionGroup { Name = g.Name ?? "", Collapsed = g.Collapsed, Members = new List<string>(g.Members ?? new()), Unknown = g.Unknown }).ToList();
        if (copy.Any(g => g.Name.Trim().Length == 0)) throw new ArgumentException("Every group needs a name.");
        if (copy.Select(g => g.Name).Distinct(StringComparer.Ordinal).Count() != copy.Count) throw new ArgumentException("Group names must be unique.");
        bool changed;
        List<SessionGroup> saved;
        lock (_gate)
        {
            _settings.SessionGroups = copy;
            SessionGroup.Apply(_settings.SessionGroups, _rows.Values);
            changed = Project();
            saved = Clone(_settings).SessionGroups;
        }
        SaveSettings();
        SettingsChanged?.Invoke();
        if (changed) Changed?.Invoke();
        return saved;
    }

    public void UpdateLayout(DeckLayout layout)
    {
        ArgumentNullException.ThrowIfNull(layout);
        var copy = JsonSerializer.Deserialize<DeckLayout>(JsonSerializer.Serialize(layout)) ?? new DeckLayout();
        lock (_gate) _settings.Deck = copy;
        SaveSettings();
    }

    /// <summary>Apply a partial update (see <see cref="DesktopSettingsPatch"/>) and save it.</summary>
    /// <returns>The settings now (a copy), and whether the gateway's settings changed, which needs its listener or relay restarted.</returns>
    /// <exception cref="ArgumentException">The patch is malformed; nothing is changed.</exception>
    public (Settings Updated, bool GatewayChanged) PatchSettings(JsonElement patch)
    {
        bool gatewayChanged;
        bool changed;
        Settings result;
        lock (_gate)
        {
            (var updated, gatewayChanged) = DesktopSettingsPatch.Apply(_settings, patch);
            _settings = updated;
            changed = Project();
            result = Clone(_settings);
        }
        SaveSettings();
        SettingsChanged?.Invoke();
        if (changed) Changed?.Invoke();
        return (result, gatewayChanged);
    }

    /// <summary>For the daemon's other services (PR sections, remembered folders): edit the live settings under the lock, then save.</summary>
    public void MutateSettings(Action<Settings> edit)
    {
        ArgumentNullException.ThrowIfNull(edit);
        bool changed;
        lock (_gate)
        {
            edit(_settings);
            changed = Project();
        }
        SaveSettings();
        SettingsChanged?.Invoke();
        if (changed) Changed?.Invoke();
    }

    static Settings Clone(Settings s) => JsonSerializer.Deserialize<Settings>(JsonSerializer.Serialize(s))!;

    /// <summary>
    /// The text is taken under the lock and written outside it; a sequence number keeps a slow write from
    /// replacing a newer one.
    /// </summary>
    void SaveSettings()
    {
        if (!_owned) return;
        string json;
        long seq;
        lock (_gate)
        {
            json = JsonSerializer.Serialize(_settings, SettingsFile);
            seq = ++_saveSeq;
        }
        lock (_saveGate)
        {
            if (!_owned || seq <= _savedSeq) return;
            try { AtomicFile.Write(_settingsPath, json); }
            catch (Exception ex) { App.LogError(ex); }
            _savedSeq = seq;
        }
    }

    // ---------------- shutdown freeze ----------------

    const int CtrlLogoffEvent = 5;
    const int CtrlShutdownEvent = 6;

    delegate bool ConsoleCtrlHandler(int ctrlType);

    [DllImport("kernel32.dll", SetLastError = true)]
    static extern bool SetConsoleCtrlHandler(ConsoleCtrlHandler? handler, bool add);

    /// <summary>
    /// Windows ends the CLI processes before it ends this one; a scan in between would save an empty live
    /// set over the one a reboot needs. Returns whether the handler was registered.
    /// </summary>
    public bool RegisterShutdownHandler()
    {
        _ctrlHandler ??= type => OnConsoleCtrl(type);
        return SetConsoleCtrlHandler(_ctrlHandler, true);
    }

    /// <summary>Returns false so the default handling (and any other handler) still runs.</summary>
    internal static bool OnConsoleCtrl(int ctrlType, Action? freeze = null)
    {
        if (ctrlType is CtrlLogoffEvent or CtrlShutdownEvent) (freeze ?? FreezeForShutdown)();
        return false;
    }

    public static void FreezeForShutdown() => SessionRegistry.Frozen = true;

    // ---------------- watchers and background work ----------------

    /// <summary>
    /// Rebuild soon after a CLI's session record or a host record changes. Debounced (200 ms of quiet, at
    /// most 500 ms after the first event) and spaced at least 500 ms apart, because a busy session rewrites
    /// its record continuously.
    /// </summary>
    public void StartWatchers(string? claudeSessionsDir = null, string? hostsDir = null, IEnumerable<string>? wrapperSessionDirs = null)
    {
        lock (_watchers) if (_watchers.Count > 0) return;
        _debouncer ??= new RefreshDebouncer(SafeRebuild);
        claudeSessionsDir ??= Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.UserProfile), ".claude", "sessions");
        hostsDir ??= HostsDir;
        wrapperSessionDirs ??= ClaudeProfiles.WrapperConfigDirs().Select(d => Path.Combine(d, "sessions"));
        try { Directory.CreateDirectory(hostsDir); }
        catch (Exception ex) { App.LogError(ex); }
        foreach (var dir in new[] { claudeSessionsDir, hostsDir }.Concat(wrapperSessionDirs).Distinct(StringComparer.OrdinalIgnoreCase))
        {
            if (!Directory.Exists(dir)) continue;
            try
            {
                var watcher = new FileSystemWatcher(dir, "*.json") { NotifyFilter = NotifyFilters.LastWrite | NotifyFilters.FileName | NotifyFilters.Size };
                watcher.Changed += (_, _) => DebouncedRefresh();
                watcher.Created += (_, _) => DebouncedRefresh();
                watcher.Deleted += (_, _) => DebouncedRefresh();
                watcher.Renamed += (_, _) => DebouncedRefresh();
                watcher.EnableRaisingEvents = true;
                lock (_watchers) _watchers.Add(watcher);
            }
            catch (Exception ex) { App.LogError(ex); }
        }
    }

    /// <summary>Ask for a rebuild through the watchers' debounce.</summary>
    public void DebouncedRefresh()
    {
        if (_disposed) return;
        (_debouncer ??= new RefreshDebouncer(SafeRebuild)).Kick();
    }

    /// <summary>The steady rebuild the watchers cannot replace: subagents, transcripts and Codex rollouts change with no session record written.</summary>
    public void StartPolling(TimeSpan? interval = null)
    {
        var every = interval ?? TimeSpan.FromSeconds(5);
        _poll ??= new Timer(_ => SafeRebuild(), null, every, every);
    }

    /// <summary>
    /// Keep <see cref="CodexScanner"/>'s rollout-to-process map current on a thread of its own: each Restart
    /// Manager query takes about 50 ms, too slow for a scan.
    /// </summary>
    public void StartCodexProbe(TimeSpan? interval = null, Action? probe = null)
    {
        if (_probe != null) return;
        var every = interval ?? TimeSpan.FromSeconds(5);
        probe ??= () => CodexScanner.Probe();
        var token = _stop.Token;
        _probe = new Thread(() =>
        {
            while (!token.IsCancellationRequested)
            {
                try { probe(); }
                catch (Exception ex) { DwmDiagnostics.Mark("codex-probe-error", ex.GetType().Name + ": " + ex.Message); }
                if (token.WaitHandle.WaitOne(every)) return;
            }
        }) { IsBackground = true, Name = "codex-probe" };
        _probe.Start();
    }

    public void Dispose()
    {
        if (_disposed) return;
        _disposed = true;
        _stop.Cancel();
        lock (_watchers)
        {
            foreach (var w in _watchers) { w.EnableRaisingEvents = false; w.Dispose(); }
            _watchers.Clear();
        }
        _debouncer?.Dispose();
        _poll?.Dispose();
        _probe?.Join(TimeSpan.FromSeconds(2));
        if (_ctrlHandler != null) SetConsoleCtrlHandler(_ctrlHandler, false);
    }
}

/// <summary>
/// Collapses a stream of kicks into callbacks: one after <see cref="Quiet"/> without a kick, or
/// <see cref="MaxWait"/> after the first pending kick if they keep coming, and never sooner than
/// <see cref="MinSpacing"/> after the last. The window's version restarted on every kick, so a steady
/// heartbeat could hold it off indefinitely.
/// </summary>
internal sealed class RefreshDebouncer : IDisposable
{
    public static readonly TimeSpan Quiet = TimeSpan.FromMilliseconds(200);
    public static readonly TimeSpan MaxWait = TimeSpan.FromMilliseconds(500);
    public static readonly TimeSpan MinSpacing = TimeSpan.FromMilliseconds(500);

    readonly Action _fire;
    readonly TimeSpan _quiet, _maxWait, _minSpacing;
    readonly object _lock = new();
    readonly Timer _timer;
    DateTime? _pendingSince;
    DateTime _due;
    DateTime _lastFired = DateTime.MinValue;
    bool _disposed;

    public RefreshDebouncer(Action fire, TimeSpan? quiet = null, TimeSpan? maxWait = null, TimeSpan? minSpacing = null)
    {
        _fire = fire;
        _quiet = quiet ?? Quiet;
        _maxWait = maxWait ?? MaxWait;
        _minSpacing = minSpacing ?? MinSpacing;
        _timer = new Timer(_ => OnTimer(), null, Timeout.Infinite, Timeout.Infinite);
    }

    internal static DateTime NextDue(DateTime now, DateTime pendingSince, DateTime lastFired, TimeSpan quiet, TimeSpan maxWait, TimeSpan minSpacing)
    {
        var quietAt = now + quiet;
        var capAt = pendingSince + maxWait;
        var due = quietAt < capAt ? quietAt : capAt;
        var spaced = lastFired == DateTime.MinValue ? DateTime.MinValue : lastFired + minSpacing;
        return due > spaced ? due : spaced;
    }

    public void Kick()
    {
        lock (_lock)
        {
            if (_disposed) return;
            var now = DateTime.UtcNow;
            _pendingSince ??= now;
            _due = NextDue(now, _pendingSince.Value, _lastFired, _quiet, _maxWait, _minSpacing);
            Schedule(now);
        }
    }

    void Schedule(DateTime now)
    {
        var wait = _due - now;
        _timer.Change(wait > TimeSpan.Zero ? wait : TimeSpan.Zero, Timeout.InfiniteTimeSpan);
    }

    void OnTimer()
    {
        lock (_lock)
        {
            if (_disposed || _pendingSince == null) return;
            var now = DateTime.UtcNow;
            if (now < _due) { Schedule(now); return; }
            _pendingSince = null;
            _lastFired = now;
        }
        try { _fire(); }
        catch (Exception ex) { App.LogError(ex); }
    }

    public void Dispose()
    {
        lock (_lock)
        {
            if (_disposed) return;
            _disposed = true;
        }
        _timer.Dispose();
    }
}
