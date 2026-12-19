using System.Diagnostics;
using System.Text.Json;

namespace SessionDeck.Daemon;

/// <summary>How live sessions feed the pull requests board; shared by the window's controller and the daemon.</summary>
internal static class PrSessionView
{
    internal static string StateToken(SessionState state) => state switch
    {
        SessionState.Working => "working",
        SessionState.Awaiting => "awaiting",
        SessionState.Error => "error",
        SessionState.Scheduled => "scheduled",
        _ => "idle",
    };

    internal static List<SessionSource> SourcesFrom(IEnumerable<SessionInfo> sessions) =>
        sessions.Where(s => s.SessionId.Length > 0 && s.TranscriptPath.Length > 0)
            .GroupBy(s => s.SessionId, StringComparer.OrdinalIgnoreCase)
            .Select(g => g.First())
            .Select(s => new SessionSource(s.SessionId, s.Provider, s.Kind, s.Cwd, s.UpdatedAt, s.TranscriptPath,
                s.FoldedThreads.Select(f => new FoldedSource(f.TranscriptPath, f.Provider, f.Kind, f.Cwd, f.UpdatedAt)).ToList()))
            .ToList();

    internal static AgentView DescribeUnowned(SessionInfo s) =>
        new(s.Provider == SessionProvider.Codex ? $"Codex {s.Kind} {s.ShortId}" : s.DisplayName, s.Provider.ToString(), "working", Clickable: false);
}

/// <summary>A board to show. <see cref="FullChange"/> is false when only <see cref="Board.FetchedAt"/> or
/// <see cref="Board.Error"/> moved, which a client updates in place (the page's <c>prsFetched</c>).</summary>
internal sealed record PrBoardUpdate(Board Board, bool FullChange, string Signature);

/// <summary>
/// Headless counterpart of <c>PrPaneController</c>: GitHub every minute while a client shows the deck (five while hidden),
/// worktrees every five minutes (fifteen hidden), attribution every 15 s (60 s hidden), each single-flight on the thread
/// pool. Nothing is polled while no client has a pull requests column.
/// </summary>
internal sealed class PrBoardService : IDisposable
{
    static readonly TimeSpan VisibleInterval = TimeSpan.FromSeconds(60);
    static readonly TimeSpan HiddenInterval = TimeSpan.FromMinutes(5);
    internal static readonly TimeSpan MinGap = TimeSpan.FromSeconds(15);
    static readonly TimeSpan VisibleAttributionInterval = TimeSpan.FromSeconds(15);
    static readonly TimeSpan HiddenAttributionInterval = TimeSpan.FromSeconds(60);
    static readonly TimeSpan VisibleWorktreeInterval = TimeSpan.FromMinutes(5);
    static readonly TimeSpan HiddenWorktreeInterval = TimeSpan.FromMinutes(15);
    static readonly TimeSpan GhTimeout = TimeSpan.FromSeconds(60);
    static readonly TimeSpan MergeabilityRetry = TimeSpan.FromSeconds(3);
    internal static readonly JsonSerializerOptions BoardJson = new() { PropertyNamingPolicy = JsonNamingPolicy.CamelCase };

    readonly Func<Settings> _getSettings;
    readonly Action<Action<Settings>> _mutateSettings;
    readonly Func<IReadOnlyList<SessionSource>> _getSources;
    readonly Func<string, AgentView?> _describe;
    readonly Func<CancellationToken, Task<PrSnapshot>> _fetchGithub;
    readonly Func<IReadOnlyList<PullRequest>, IReadOnlyList<string>, (List<Worktree>, Dictionary<string, LocalState>)> _scanWorktrees;
    readonly Func<DateTime> _utcNow;
    readonly SingleFlight _github;
    readonly SingleFlight _worktreePass;
    readonly SingleFlight _attributionPass;
    readonly ToolCallCache _calls = new();
    readonly CancellationTokenSource _cts = new();
    readonly object _gate = new();
    readonly object _publishGate = new();

    Timer? _githubTimer;
    Timer? _attributionTimer;
    Timer? _worktreeTimer;
    bool _disposed;
    bool _visible;
    bool _hasPrPane;
    DateTime _lastGithubStart = DateTime.MinValue;
    PrSnapshot? _shown;
    string _error = "";
    string _heads = "";
    IReadOnlyList<Worktree> _worktrees = Array.Empty<Worktree>();
    IReadOnlyDictionary<string, LocalState> _local = new Dictionary<string, LocalState>();
    IReadOnlyList<AgentLink> _links = Array.Empty<AgentLink>();
    Board _current;
    string _posted;
    string _postedFetch;

    public event Action<PrBoardUpdate>? Changed;

    public PrBoardService(
        Func<Settings> getSettings,
        Action<Action<Settings>> mutateSettings,
        Func<IReadOnlyList<SessionSource>> getSources,
        Func<string, AgentView?> describeSession,
        Func<CancellationToken, Task<PrSnapshot>>? fetchGithub = null,
        Func<IReadOnlyList<PullRequest>, IReadOnlyList<string>, (List<Worktree>, Dictionary<string, LocalState>)>? scanWorktrees = null,
        Func<DateTime>? utcNow = null,
        bool visible = false,
        bool hasPrPane = false)
    {
        _getSettings = getSettings;
        _mutateSettings = mutateSettings;
        _getSources = getSources;
        _describe = describeSession;
        _fetchGithub = fetchGithub ?? (_ => PrSource.FetchAsync(a => GhCli.RunAsync(a, GhTimeout), DateTime.UtcNow, MergeabilityRetry));
        _scanWorktrees = scanWorktrees ?? ((prs, roots) => WorktreeIndex.Scan(prs, roots));
        _utcNow = utcNow ?? (() => DateTime.UtcNow);
        _visible = visible;
        _hasPrPane = hasPrPane;
        _github = new SingleFlight(FetchGithubAsync);
        _worktreePass = new SingleFlight(RefreshWorktreesAsync);
        _attributionPass = new SingleFlight(RefreshAttributionAsync);
        _current = Build(_shown, _error, _worktrees, _local, _links);
        _posted = Signature(_current);
        _postedFetch = FetchToken(_current);
    }

    public Board Current { get { lock (_gate) return _current; } }

    internal (TimeSpan Github, TimeSpan Attribution, TimeSpan Worktree) CurrentIntervals { get { lock (_gate) return IntervalsFor(_visible); } }

    internal static (TimeSpan Github, TimeSpan Attribution, TimeSpan Worktree) IntervalsFor(bool visible) =>
        visible
            ? (VisibleInterval, VisibleAttributionInterval, VisibleWorktreeInterval)
            : (HiddenInterval, HiddenAttributionInterval, HiddenWorktreeInterval);

    internal static bool PastMinGap(DateTime lastStartUtc, DateTime nowUtc) => nowUtc - lastStartUtc >= MinGap;

    /// <summary>What decides a full re-render: everything but when it was fetched and the last error.</summary>
    internal static string Signature(Board board) => JsonSerializer.Serialize(board with { FetchedAt = null, Error = "" }, BoardJson);

    static string FetchToken(Board board) => $"{board.FetchedAt:o}|{board.Error}";

    public void Start()
    {
        lock (_gate)
        {
            if (_disposed || _githubTimer != null) return;
            var (github, attribution, worktree) = IntervalsFor(_visible);
            _githubTimer = new Timer(_ => RequestGithub(force: false), null, github, github);
            _attributionTimer = new Timer(_ => _ = _attributionPass.RunAsync(), null, attribution, attribution);
            _worktreeTimer = new Timer(_ => _ = _worktreePass.RunAsync(), null, worktree, worktree);
        }
        RequestGithub(force: false);
    }

    /// <summary>A client reports whether the deck is on screen and whether it holds a pull requests column.</summary>
    public void SetVisibility(bool visible, bool hasPrPane)
    {
        bool becameVisible;
        bool needsFirstFetch;
        lock (_gate)
        {
            if (_disposed) return;
            bool visibilityChanged = visible != _visible;
            becameVisible = visibilityChanged && visible;
            _visible = visible;
            _hasPrPane = hasPrPane;
            needsFirstFetch = hasPrPane && _shown == null;
            if (visibilityChanged && _githubTimer != null)
            {
                var (github, attribution, worktree) = IntervalsFor(visible);
                _githubTimer.Change(github, github);
                _attributionTimer!.Change(attribution, attribution);
                _worktreeTimer!.Change(worktree, worktree);
            }
        }
        if (becameVisible || needsFirstFetch) RequestGithub(force: false);
    }

    /// <summary>The page's "Refresh now": GitHub (past the minimum gap when <paramref name="force"/>) and worktrees.</summary>
    public Task RequestRefreshAsync(bool force = true) => Task.WhenAll(RequestGithub(force), _worktreePass.RunAsync());

    public void NotifySessionsChanged() => _ = _attributionPass.RunAsync();

    public Board ToggleSection(string name)
    {
        if (string.IsNullOrEmpty(name)) return Current;
        lock (_publishGate)
        {
            _mutateSettings(s => { if (!s.PrCollapsedSections.Remove(name)) s.PrCollapsedSections.Add(name); });
            return Publish();
        }
    }

    public Board ToggleSeries(string key)
    {
        if (string.IsNullOrEmpty(key)) return Current;
        lock (_publishGate)
        {
            _mutateSettings(s => { if (!s.PrExpandedSeries.Remove(key)) s.PrExpandedSeries.Add(key); });
            return Publish();
        }
    }

    Task RequestGithub(bool force)
    {
        lock (_gate)
        {
            if (_disposed || !_hasPrPane || (!force && !PastMinGap(_lastGithubStart, _utcNow()))) return Task.CompletedTask;
        }
        return _github.RunAsync();
    }

    async Task FetchGithubAsync()
    {
        var ct = _cts.Token;
        lock (_gate)
        {
            if (_disposed) return;
            _lastGithubStart = _utcNow();
        }
        var sw = Stopwatch.StartNew();
        var snap = await Task.Run(() => _fetchGithub(ct), ct).ConfigureAwait(false);
        if (sw.ElapsedMilliseconds >= 5000) PerformanceLog.Write($"pr-github {sw.ElapsedMilliseconds}ms prs={snap.Prs.Count} status={snap.Status}");
        bool ok = snap.Status == PrSourceStatus.Ok;
        if (ok) PruneExpandedSeries(snap.Prs);
        bool moved;
        lock (_gate)
        {
            _error = ok ? "" : snap.Error;
            var current = ok || _shown is not { Status: PrSourceStatus.Ok } ? snap : _shown;
            _shown = current;
            string heads = string.Join("|", current.Prs.Select(p => $"{p.Key.Repo}#{p.Key.Number}={p.HeadOid}").Order(StringComparer.Ordinal));
            moved = heads != _heads;
            _heads = heads;
        }
        if (moved) _ = _worktreePass.RunAsync();
        Publish();
    }

    /// <summary>Series that no longer exist are forgotten; settings are written only when one actually goes. Settings
    /// lists are only read and changed under <c>_publishGate</c>, so a build never enumerates one mid-change.</summary>
    void PruneExpandedSeries(IReadOnlyList<PullRequest> prs)
    {
        var live = PrBoardBuilder.SeriesKeys(prs);
        lock (_publishGate)
        {
            if (!_getSettings().PrExpandedSeries.Any(k => !live.Contains(k))) return;
            _mutateSettings(s => s.PrExpandedSeries.RemoveAll(k => !live.Contains(k)));
        }
    }

    async Task RefreshWorktreesAsync()
    {
        PrSnapshot shown;
        lock (_gate)
        {
            if (_disposed || !_hasPrPane || _shown is not { Status: PrSourceStatus.Ok } s) return;
            shown = s;
        }
        var roots = _getSettings().PrRepoRoots.ToList();
        var sw = Stopwatch.StartNew();
        var (worktrees, local) = await Task.Run(() => _scanWorktrees(shown.Prs, roots)).ConfigureAwait(false);
        if (sw.ElapsedMilliseconds >= 2000) PerformanceLog.Write($"pr-worktrees {sw.ElapsedMilliseconds}ms worktrees={worktrees.Count} local={local.Count}");
        lock (_gate)
        {
            _worktrees = worktrees;
            _local = local;
        }
        Publish();
        _ = _attributionPass.RunAsync();
    }

    async Task RefreshAttributionAsync()
    {
        PrSnapshot shown;
        IReadOnlyList<Worktree> worktrees;
        lock (_gate)
        {
            if (_disposed || !_hasPrPane || _shown is not { Status: PrSourceStatus.Ok } s) return;
            shown = s;
            worktrees = _worktrees;
        }
        var sessions = _getSources();
        var targets = PrTargets.From(shown.Prs, worktrees);
        var sw = Stopwatch.StartNew();
        var now = _utcNow();
        var links = await Task.Run(() => PrAttribution.Attribute(sessions, targets, _calls, now)).ConfigureAwait(false);
        if (sw.ElapsedMilliseconds >= 1000) PerformanceLog.Write($"pr-attribution {sw.ElapsedMilliseconds}ms sessions={sessions.Count} links={links.Count}");
        lock (_gate) _links = links;
        Publish();
    }

    /// <summary>Rebuilds the board and raises <see cref="Changed"/> only when its value moved, so an unchanged refresh
    /// neither re-renders nor closes an open tooltip. Builds are serialized so updates arrive in order; callbacks run
    /// outside <c>_gate</c>, so a caller holding its own lock can always read <see cref="Current"/>.</summary>
    Board Publish()
    {
        lock (_publishGate)
        {
            PrSnapshot? shown;
            string error;
            IReadOnlyList<Worktree> worktrees;
            IReadOnlyDictionary<string, LocalState> local;
            IReadOnlyList<AgentLink> links;
            lock (_gate)
            {
                shown = _shown; error = _error; worktrees = _worktrees; local = _local; links = _links;
            }
            var board = Build(shown, error, worktrees, local, links);
            string signature = Signature(board);
            string fetch = FetchToken(board);
            PrBoardUpdate? update = null;
            bool disposed;
            lock (_gate)
            {
                _current = board;
                disposed = _disposed;
                if (signature != _posted)
                {
                    _posted = signature;
                    _postedFetch = fetch;
                    update = new PrBoardUpdate(board, true, signature);
                }
                else if (fetch != _postedFetch)
                {
                    _postedFetch = fetch;
                    update = new PrBoardUpdate(board, false, signature);
                }
            }
            if (update != null && !disposed)
            {
                try { Changed?.Invoke(update); }
                catch (Exception ex) { PerformanceLog.Write($"pr-board Changed handler threw: {ex.GetType().Name}: {ex.Message}"); }
            }
            return board;
        }
    }

    Board Build(PrSnapshot? shown, string error, IReadOnlyList<Worktree> worktrees, IReadOnlyDictionary<string, LocalState> local, IReadOnlyList<AgentLink> links)
    {
        var settings = _getSettings();
        return PrBoardBuilder.Build(shown, error, worktrees, local, links, _describe,
            new HashSet<string>(settings.PrExpandedSeries, StringComparer.Ordinal),
            new HashSet<string>(settings.PrCollapsedSections, StringComparer.Ordinal));
    }

    public void Dispose()
    {
        Timer? github, attribution, worktree;
        lock (_gate)
        {
            if (_disposed) return;
            _disposed = true;
            github = _githubTimer; attribution = _attributionTimer; worktree = _worktreeTimer;
            _githubTimer = _attributionTimer = _worktreeTimer = null;
        }
        github?.Dispose();
        attribution?.Dispose();
        worktree?.Dispose();
        _cts.Cancel();
    }
}
