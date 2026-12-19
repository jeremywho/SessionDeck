namespace SessionDeck.Daemon;

internal sealed record UsageMeterDto(string Label, int Percent, string Severity, DateTime? ResetsAtUtc, string Note, DateTime? ReadAtUtc, string Tooltip);

internal sealed record UsageSnapshot(string Source, string Email, string Organization, string AccountUuid, string StateLabel, bool IsStale, bool ProxyUp,
    DateTime? FetchedAtUtc, List<UsageMeterDto> Meters)
{
    public static readonly UsageSnapshot Empty = new("none", "", "", "", "", false, false, null, new List<UsageMeterDto>());
}

/// <summary>
/// Headless owner of the footer's account and plan-usage meters: CPA mode (sanitized loopback dashboard every 20 s) or
/// direct mode (the usage API every 15 min, the config's cache when that fails, an immediate re-poll on an account switch),
/// with the Codex plan meters appended in both. <see cref="Changed"/> fires only when what the footer shows changes.
/// </summary>
internal sealed class UsageService : IDisposable
{
    public static readonly TimeSpan DirectStaleAfter = UsageApi.PollInterval * 2.5;
    public static readonly TimeSpan ReprojectInterval = TimeSpan.FromSeconds(5);

    readonly Func<bool> _isCpaConfigured;
    readonly Func<CancellationToken, Task<CpaUsageSnapshot?>> _fetchCpa;
    readonly Func<CancellationToken, Task<List<UsageMeter>?>> _fetchApi;
    readonly Func<AccountInfo> _readAccount;
    readonly Func<IReadOnlyList<UsageMeter>> _readCodexMeters;
    readonly Func<DateTime> _utcNow;
    readonly bool _startWatcher;
    readonly SingleFlight _poll;
    readonly CancellationTokenSource _cts = new();
    readonly object _gate = new();
    readonly object _publishGate = new();

    Timer? _pollTimer;
    Timer? _reprojectTimer;
    CredentialsWatcher? _watcher;
    bool _disposed;

    List<UsageMeter>? _liveMeters;
    DateTime _liveAtUtc;
    CpaUsageSnapshot? _cpa;
    DateTime _cpaReadAtUtc;
    string? _accountUuid;
    int _switches;

    UsageSnapshot _latest = UsageSnapshot.Empty;
    string _signature = "";

    public event Action<UsageSnapshot>? Changed;

    public UsageService(
        Func<bool>? isCpaConfigured = null,
        Func<CancellationToken, Task<CpaUsageSnapshot?>>? fetchCpa = null,
        Func<CancellationToken, Task<List<UsageMeter>?>>? fetchApi = null,
        Func<AccountInfo>? readAccount = null,
        Func<IReadOnlyList<UsageMeter>>? readCodexMeters = null,
        Func<DateTime>? utcNow = null,
        bool startWatcher = true)
    {
        _isCpaConfigured = isCpaConfigured ?? (() => CpaUsageApi.IsConfigured);
        _fetchCpa = fetchCpa ?? (ct => CpaUsageApi.FetchAsync(ct));
        _fetchApi = fetchApi ?? (ct => UsageApi.FetchAsync(ct));
        _readAccount = readAccount ?? (() => AccountScanner.Read());
        _readCodexMeters = readCodexMeters ?? (() => CodexScanner.PlanMeters);
        _utcNow = utcNow ?? (() => DateTime.UtcNow);
        _startWatcher = startWatcher;
        _poll = new SingleFlight(PollAsync);
    }

    public UsageSnapshot Latest { get { lock (_gate) return _latest; } }

    public void Start()
    {
        bool cpa = _isCpaConfigured();
        var interval = cpa ? CpaUsageApi.PollInterval : UsageApi.PollInterval;
        lock (_gate)
        {
            if (_disposed || _pollTimer != null) return;
            _pollTimer = new Timer(_ => _ = _poll.RunAsync(), null, interval, interval);
            _reprojectTimer = new Timer(_ => Reproject(), null, ReprojectInterval, ReprojectInterval);
        }
        // CPA owns account selection; watching the unrelated direct-login credentials would only pair one identity with another account's limits.
        if (!cpa && _startWatcher)
        {
            var watcher = new CredentialsWatcher(UsageApi.CredentialsFile);
            watcher.Changed += () => { Reproject(); _ = _poll.RunAsync(); };
            lock (_gate)
            {
                if (_disposed) { watcher.Dispose(); return; }
                _watcher = watcher;
            }
            watcher.Start();
        }
        Reproject();
        _ = _poll.RunAsync();
    }

    /// <summary>With <paramref name="force"/>, polls the selected source now (coalesced with any poll in flight); otherwise
    /// re-reads the account and re-projects what is already in hand, which costs no network.</summary>
    public Task RefreshAsync(bool force = false)
    {
        if (force) return _poll.RunAsync();
        Reproject();
        return Task.CompletedTask;
    }

    async Task PollAsync()
    {
        if (IsDisposed) return;
        var ct = _cts.Token;
        if (_isCpaConfigured())
        {
            // A failed read keeps the last good snapshot; Reproject ages it rather than guessing an identity.
            var cpa = await _fetchCpa(ct).ConfigureAwait(false);
            if (cpa != null)
                lock (_gate) { _cpa = cpa; _cpaReadAtUtc = _utcNow(); }
            Reproject();
            return;
        }

        string before = _readAccount().AccountUuid;
        if (ObserveAccount(before, out int switchesBefore)) _ = _poll.RunAsync();
        var meters = await _fetchApi(ct).ConfigureAwait(false);
        string after = _readAccount().AccountUuid;
        if (ObserveAccount(after, out _)) _ = _poll.RunAsync();
        if (meters == null || meters.Count == 0) { Reproject(); return; }
        lock (_gate)
        {
            // The token was re-read from disk mid-switch, so whose numbers these are is unknowable; the switch queued a re-run.
            if (AccountScanner.AccountChanged(before, after) || _switches != switchesBefore) return;
            _liveMeters = meters;
            _liveAtUtc = _utcNow();
        }
        Reproject();
    }

    /// <summary>Records the signed-in account. A transition drops the previous account's live numbers; the caller then
    /// polls, since the identity change is the trigger wherever it was noticed.</summary>
    bool ObserveAccount(string uuid, out int switches)
    {
        lock (_gate)
        {
            bool switched = AccountScanner.AccountChanged(_accountUuid, uuid);
            _accountUuid = uuid;
            if (switched)
            {
                _liveMeters = null;
                _liveAtUtc = default;
                _switches++;
            }
            switches = _switches;
            return switched;
        }
    }

    void Reproject()
    {
        if (IsDisposed) return;
        bool switched = false;
        lock (_publishGate)
        {
            UsageSnapshot snapshot;
            try { snapshot = _isCpaConfigured() ? ProjectCpa() : ProjectDirect(out switched); }
            catch (Exception ex) { PerformanceLog.Write($"usage-service project failed: {ex.GetType().Name}: {ex.Message}"); return; }
            string signature = Signature(snapshot);
            bool changed;
            lock (_gate)
            {
                changed = !string.Equals(signature, _signature, StringComparison.Ordinal);
                _signature = signature;
                _latest = snapshot;
            }
            if (changed)
            {
                try { Changed?.Invoke(snapshot); }
                catch (Exception ex) { PerformanceLog.Write($"usage-service Changed handler threw: {ex.GetType().Name}: {ex.Message}"); }
            }
        }
        if (switched) _ = _poll.RunAsync();
    }

    UsageSnapshot ProjectDirect(out bool switched)
    {
        var acct = _readAccount();
        switched = ObserveAccount(acct.AccountUuid, out _);
        List<UsageMeter>? live;
        DateTime liveAt;
        lock (_gate) { live = _liveMeters; liveAt = _liveAtUtc; }

        var now = _utcNow();
        bool isLive = live != null;
        var age = now - liveAt;
        bool stale = isLive && age > DirectStaleAfter;
        var chosen = isLive ? live! : acct.Meters;
        string state = stale ? $"· {AccountInfo.AgeText(age)} old" : !isLive ? "· cached" : "";
        bool hasCache = acct.FetchedAt != DateTime.MinValue || acct.Meters.Count > 0;
        string source = isLive ? "api" : hasCache ? "cache" : "none";
        DateTime? fetchedAt = isLive ? liveAt : ToUtc(acct.FetchedAt);
        return new UsageSnapshot(source, acct.Email, acct.Organization, acct.AccountUuid, state, stale, true, fetchedAt, Combine(chosen));
    }

    UsageSnapshot ProjectCpa()
    {
        CpaUsageSnapshot? cpa;
        DateTime readAt;
        lock (_gate) { cpa = _cpa; readAt = _cpaReadAtUtc; _accountUuid = cpa?.AccountKey; }
        if (cpa == null)
            return new UsageSnapshot("cpa", "", "", "", "· connecting", false, false, null, Combine(Array.Empty<UsageMeter>()));

        var age = cpa.CacheAgeAtRead + (_utcNow() - readAt);
        bool stale = cpa.HasData && age > CpaUsageApi.StaleAfter;
        string state = !cpa.ProxyUp ? "· CPA offline" :
            !cpa.HasData ? "· no usage" :
            stale ? $"· CPA · {AccountInfo.AgeText(age)} old" : "· CPA";
        DateTime? fetchedAt = ToUtc(cpa.UsageFetchedAt);
        return new UsageSnapshot("cpa", cpa.Email, "", cpa.AccountKey, state, stale, cpa.ProxyUp, fetchedAt, Combine(cpa.Meters));
    }

    /// <summary>Codex meters come last so the Claude meters keep their established positions.</summary>
    List<UsageMeterDto> Combine(IReadOnlyList<UsageMeter> claude)
    {
        var combined = new List<UsageMeterDto>(claude.Count + 2);
        foreach (var m in claude) combined.Add(ToDto(m));
        foreach (var m in _readCodexMeters()) combined.Add(ToDto(m));
        return combined;
    }

    static UsageMeterDto ToDto(UsageMeter m) =>
        new(m.Label, m.Percent, m.Severity, ToUtc(m.ResetsAt), m.Note, ToUtc(m.ReadAt), m.Tooltip);

    /// <summary>MinValue means "absent" throughout the usage types; converting it would yield a real-looking date in
    /// time zones behind UTC.</summary>
    static DateTime? ToUtc(DateTime value) =>
        value == DateTime.MinValue ? null : value.Kind == DateTimeKind.Utc ? value : value.ToUniversalTime();

    /// <summary>Everything the footer shows except tooltips, which embed the current time and would change every minute.</summary>
    internal static string Signature(UsageSnapshot s) =>
        string.Join("\u001f", s.Source, s.Email, s.Organization, s.AccountUuid, s.StateLabel, s.IsStale, s.ProxyUp, s.FetchedAtUtc?.Ticks ?? 0) + "\u001e" +
        string.Join("|", s.Meters.Select(m => $"{m.Label}:{m.Percent}:{m.Severity}:{m.ResetsAtUtc?.Ticks ?? 0}:{m.Note}:{m.ReadAtUtc?.Ticks ?? 0}"));

    bool IsDisposed { get { lock (_gate) return _disposed; } }

    public void Dispose()
    {
        Timer? poll, reproject;
        CredentialsWatcher? watcher;
        lock (_gate)
        {
            if (_disposed) return;
            _disposed = true;
            poll = _pollTimer; reproject = _reprojectTimer; watcher = _watcher;
            _pollTimer = null; _reprojectTimer = null; _watcher = null;
        }
        poll?.Dispose();
        reproject?.Dispose();
        watcher?.Dispose();
        _cts.Cancel();
    }
}
