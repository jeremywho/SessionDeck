using SessionDeck.Host;

namespace SessionDeck.Daemon;

/// <summary>
/// One deck host as upkeep sees it. <see cref="CanRestart"/> is the caller's whole "may this be restarted unattended"
/// answer: a live session id AND a provably resumable conversation (<c>SessionsWindow.CanAutoResume</c>) AND no
/// subagent of its own still running. <see cref="StateSince"/> is UTC.
/// </summary>
internal sealed record UpkeepCandidate(string HostId, string SessionId, SessionProvider Provider, string RunningVersion, int HostProtocol, int ChatRevision,
    bool IsChat, bool HasExited, SessionState State, DateTime StateSince, bool EnvBehind, bool CanRestart);

/// <summary>One reason to restart one host, and what the restart is recorded against in <see cref="AutoRestartLedger"/>.
/// A host behind on several counts gets one decision per count, adjacent in the list.</summary>
internal sealed record UpkeepDecision(string HostId, string SessionId, string Reason, string LedgerKind, string LedgerTarget);

/// <summary>
/// Headless owner of CLI version checks, the Codex update, the process environment's freshness, and the unattended
/// restart of idle sessions an update left behind (a CLI, a host protocol, a chat host revision, or proxy routing).
/// One restart at a time, never the tab in front of a focused desktop, at most once per session per target.
/// </summary>
internal sealed class UpkeepService : IDisposable
{
    public static readonly TimeSpan IdleBeforeRestart = TimeSpan.FromMinutes(2);
    public static readonly TimeSpan VersionsMaxAge = TimeSpan.FromMinutes(10);
    public static readonly TimeSpan TickInterval = TimeSpan.FromMinutes(1);
    /// <summary>A host whose restart did not complete waits this long before it is tried again, like a failed Codex update.</summary>
    public static readonly TimeSpan RetryFailedAfter = TimeSpan.FromHours(1);

    public const string ReasonCli = "cli";
    public const string ReasonHost = "host";
    public const string ReasonChat = "chat";
    public const string ReasonEnv = "env";

    readonly AutoRestartLedger _ledger;
    readonly Func<UpkeepDecision, Task<bool>> _onRestart;
    readonly Func<bool> _autoRestartEnabled;
    readonly Func<IReadOnlyList<UpkeepCandidate>>? _getCandidates;
    readonly Func<SessionProvider, string> _installedVersionOf;
    readonly Func<SessionProvider, string> _envTargetOf;
    readonly Func<DateTime> _versionsCheckedAt;
    readonly Action _refreshVersions;
    readonly Func<bool> _codexNeedsUpdate;
    readonly Func<Task<bool>> _ensureCodexCurrent;
    readonly Action _refreshEnvironment;
    readonly Func<DateTime> _utcNow;
    readonly object _gate = new();
    readonly Action _onVersionsChanged;
    readonly Dictionary<string, DateTime> _failedAt = new(StringComparer.Ordinal);

    Timer? _timer;
    Task _restart = Task.CompletedTask;
    string? _activeHostId;
    bool _desktopFocused;
    bool _disposed;
    bool _subscribed;

    /// <summary>Raised off any thread when the installed CLI versions changed, so the owner can rescan and re-derive
    /// which sessions are behind.</summary>
    public event Action? VersionsChanged;

    public UpkeepService(
        Func<UpkeepDecision, Task<bool>> onRestart,
        Func<bool> autoRestartEnabled,
        Func<IReadOnlyList<UpkeepCandidate>>? getCandidates = null,
        AutoRestartLedger? ledger = null,
        Func<SessionProvider, string>? installedVersionOf = null,
        Func<SessionProvider, string>? envTargetOf = null,
        Func<DateTime>? versionsCheckedAt = null,
        Action? refreshVersions = null,
        Func<bool>? codexNeedsUpdate = null,
        Func<Task<bool>>? ensureCodexCurrent = null,
        Action? refreshEnvironment = null,
        Func<DateTime>? utcNow = null)
    {
        _onRestart = onRestart;
        _autoRestartEnabled = autoRestartEnabled;
        _getCandidates = getCandidates;
        _ledger = ledger ?? new AutoRestartLedger(AutoRestartLedger.DefaultPath);
        _installedVersionOf = installedVersionOf ?? (p => InstalledVersions.For(p));
        _envTargetOf = envTargetOf ?? (p => EnvTargetFor(p));
        _versionsCheckedAt = versionsCheckedAt ?? (() => InstalledVersions.CheckedAt);
        _refreshVersions = refreshVersions ?? (() => InstalledVersions.Refresh());
        _codexNeedsUpdate = codexNeedsUpdate ?? (() => CodexUpdater.NeedsUpdate());
        _ensureCodexCurrent = ensureCodexCurrent ?? (() => CodexUpdater.EnsureCurrentAsync());
        _refreshEnvironment = refreshEnvironment ?? (() => FreshEnvironment.RefreshProcess());
        _utcNow = utcNow ?? (() => DateTime.UtcNow);
        _onVersionsChanged = () => { try { VersionsChanged?.Invoke(); } catch (Exception ex) { Log("VersionsChanged handler threw", ex); } };
    }

    /// <summary>The host whose tab is in front, and whether the desktop window has the focus; that host is never
    /// restarted under the person looking at it.</summary>
    public void SetDesktopFocus(string? activeHostId, bool focused)
    {
        lock (_gate) { _activeHostId = activeHostId; _desktopFocused = focused; }
    }

    public void Start()
    {
        lock (_gate)
        {
            if (_disposed || _timer != null) return;
            _timer = new Timer(_ => Tick(), null, TickInterval, TickInterval);
            _subscribed = true;
        }
        InstalledVersions.Changed += _onVersionsChanged;
        _refreshVersions();
    }

    void Tick()
    {
        if (IsDisposed) return;
        try
        {
            // No window here to hear WM_SETTINGCHANGE, so the registry is re-read on the tick instead.
            _refreshEnvironment();
            if (_utcNow() - _versionsCheckedAt() > VersionsMaxAge)
            {
                _refreshVersions();
                // Codex only announces a release; the binary stays old until `codex update` runs.
                if (_autoRestartEnabled() && _codexNeedsUpdate()) _ = _ensureCodexCurrent();
            }
            if (_getCandidates != null) _ = RunCheckAsync(_getCandidates());
        }
        catch (Exception ex) { Log("tick failed", ex); }
    }

    /// <summary>
    /// Restarts the first eligible host, if no restart is already running. Every reason that host was behind on is
    /// recorded in the ledger once the restart succeeds, so a CLI that still reports its old version afterwards cannot
    /// loop; a restart that does not complete records nothing and holds that host back for <see cref="RetryFailedAfter"/>
    /// so it cannot block the hosts behind it.
    /// </summary>
    public Task RunCheckAsync(IReadOnlyList<UpkeepCandidate> candidates)
    {
        Task run;
        lock (_gate)
        {
            if (_disposed || !_restart.IsCompleted) return Task.CompletedTask;
            var now = _utcNow();
            var decisions = SelectAutoRestarts(candidates, _ledger, _activeHostId, _desktopFocused, _autoRestartEnabled(),
                _installedVersionOf, now, null, _envTargetOf);
            var first = decisions.FirstOrDefault(d => !_failedAt.TryGetValue(d.HostId, out var at) || now - at >= RetryFailedAfter);
            if (first == null) return Task.CompletedTask;
            var chosen = decisions.Where(d => d.HostId == first.HostId).ToList();
            PerformanceLog.Write($"auto-restart host={first.HostId} session={first.SessionId} {string.Join(" ", chosen.Select(d => $"{d.Reason}={d.LedgerTarget}"))}");
            run = Restart(chosen);
            _restart = run;
        }
        return run;
    }

    async Task Restart(List<UpkeepDecision> chosen)
    {
        await Task.Yield();
        var decision = chosen[0];
        bool ok = false;
        try { ok = await _onRestart(decision).ConfigureAwait(false); }
        catch (Exception ex) { Log($"auto-restart host={decision.HostId} failed", ex); }
        lock (_gate)
        {
            if (ok)
            {
                _failedAt.Remove(decision.HostId);
                foreach (var d in chosen) _ledger.Record(d.SessionId, d.LedgerTarget, d.LedgerKind);
            }
            else
            {
                _failedAt[decision.HostId] = _utcNow();
                PerformanceLog.Write($"auto-restart host={decision.HostId} did not complete; retry after {RetryFailedAfter.TotalMinutes:0}m");
            }
        }
    }

    /// <summary>
    /// The hosts to restart, in candidate order, one decision per thing each is behind on. Matches the desktop's
    /// <c>RestartUpdatedIdleSessions</c>: only a <see cref="SessionState.Completed"/> session idle past the grace, never an
    /// exited or unrestartable host, never the active tab of a focused desktop, and never a target already in the ledger.
    /// </summary>
    internal static List<UpkeepDecision> SelectAutoRestarts(IReadOnlyList<UpkeepCandidate> candidates, AutoRestartLedger ledger, string? activeHostId,
        bool desktopFocused, bool autoRestartEnabled, Func<SessionProvider, string> installedVersionOf, DateTime nowUtc, TimeSpan? idleGrace = null,
        Func<SessionProvider, string>? envTargetOf = null)
    {
        var result = new List<UpkeepDecision>();
        if (!autoRestartEnabled) return result;
        var grace = idleGrace ?? IdleBeforeRestart;
        var envTarget = envTargetOf ?? (p => EnvTargetFor(p));
        foreach (var c in candidates)
        {
            if (c.HasExited || !c.CanRestart || c.SessionId.Length == 0) continue;
            if (c.State != SessionState.Completed) continue;
            if (nowUtc - c.StateSince < grace) continue;
            if (desktopFocused && activeHostId != null && string.Equals(c.HostId, activeHostId, StringComparison.Ordinal)) continue;

            string installed = installedVersionOf(c.Provider);
            if (InstalledVersions.Compare(c.RunningVersion, installed) && !ledger.Done(c.SessionId, installed, AutoRestartLedger.Cli))
                result.Add(new UpkeepDecision(c.HostId, c.SessionId, ReasonCli, AutoRestartLedger.Cli, installed));

            if (IsHostBehind(c.HostProtocol, c.ChatRevision, c.IsChat))
            {
                var (kind, target) = HostTarget(c.HostProtocol, c.IsChat);
                if (!ledger.Done(c.SessionId, target, kind))
                    result.Add(new UpkeepDecision(c.HostId, c.SessionId, kind == AutoRestartLedger.ChatHost ? ReasonChat : ReasonHost, kind, target));
            }

            if (c.EnvBehind)
            {
                string kind = AutoRestartLedger.EnvKind(c.Provider);
                string target = envTarget(c.Provider);
                if (!ledger.Done(c.SessionId, target, kind))
                    result.Add(new UpkeepDecision(c.HostId, c.SessionId, ReasonEnv, kind, target));
            }
        }
        return result;
    }

    /// <summary>Same rule as <c>SessionsWindow.CanAutoResume</c>: only a session whose live conversation is provably
    /// resumable is restarted unattended. Part of what a caller folds into <see cref="UpkeepCandidate.CanRestart"/>.</summary>
    internal static bool CanAutoResume(SessionProvider provider, string sessionId, string transcriptPath, bool isChat, Func<string, bool>? agyHasTranscript = null) =>
        provider == SessionProvider.Agy
            ? (agyHasTranscript ?? AgyDisk.DefaultHasTranscript)(sessionId)
            : SessionScanner.CanResume(transcriptPath, isChat);

    /// <summary>Same rule as <c>SessionRow.IsBehind</c>: a terminal by its protocol, a chat also by its chat revision.</summary>
    internal static bool IsHostBehind(int protocol, int chatRevision, bool isChat) =>
        protocol < HostRecord.CurrentProtocol || isChat && chatRevision < ChatStream.Revision;

    /// <summary>Same strings as <c>SessionRow.UpkeepTarget</c>: the desktop and the daemon share <c>auto-restarts.json</c>.</summary>
    internal static (string Kind, string Target) HostTarget(int protocol, bool isChat) =>
        isChat && protocol >= HostRecord.CurrentProtocol
            ? (AutoRestartLedger.ChatHost, $"chat-host-{ChatStream.Revision}")
            : (AutoRestartLedger.HostProtocol, $"host-protocol-{HostRecord.CurrentProtocol}");

    /// <summary>Same string as <c>SessionRow.EnvTarget</c>, read from the current registry.</summary>
    internal static string EnvTargetFor(SessionProvider provider) => EnvTargetFor(provider, FreshEnvironment.ReadCurrent);

    internal static string EnvTargetFor(SessionProvider provider, Func<string, string?> read)
    {
        string desired = FreshEnvironment.RoutingEnvFor(provider.ToString(), read);
        return $"env-{(desired.Length > 0 ? desired : "none")}";
    }

    bool IsDisposed { get { lock (_gate) return _disposed; } }

    static void Log(string what, Exception ex) => PerformanceLog.Write($"upkeep {what}: {ex.GetType().Name}: {ex.Message}");

    public void Dispose()
    {
        Timer? timer;
        bool subscribed;
        lock (_gate)
        {
            if (_disposed) return;
            _disposed = true;
            timer = _timer;
            _timer = null;
            subscribed = _subscribed;
        }
        timer?.Dispose();
        if (subscribed) InstalledVersions.Changed -= _onVersionsChanged;
    }
}
