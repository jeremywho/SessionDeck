namespace SessionDeck.Gateway;

/// <summary>
/// Rebuilds the catalog on the deck's own cadence while a phone is listening and slowly otherwise,
/// and announces only a list that differs from the one last announced.
/// </summary>
internal sealed class CatalogLoop
{
    readonly Func<List<CatalogEntry>> _build;
    readonly Action<List<CatalogEntry>> _changed;
    readonly Func<int> _subscribers;
    readonly TimeSpan _busy;
    readonly TimeSpan _idle;
    readonly Func<TimeSpan, CancellationToken, Task> _delay;
    readonly Func<string> _alsoWatch;
    readonly object _gate = new();
    readonly object _wakeGate = new();
    string _lastJson = "";
    CancellationTokenSource? _wake;

    public CatalogLoop(Func<List<CatalogEntry>> build, Action<List<CatalogEntry>> changed, Func<int> subscribers, TimeSpan? busy = null, TimeSpan? idle = null,
                       Func<TimeSpan, CancellationToken, Task>? delay = null, Func<string>? alsoWatch = null)
    {
        _build = build;
        _changed = changed;
        _subscribers = subscribers;
        _busy = busy ?? TimeSpan.FromSeconds(5);
        _idle = idle ?? TimeSpan.FromSeconds(30);
        _delay = delay ?? Task.Delay;
        _alsoWatch = alsoWatch ?? (() => "");
    }

    public List<CatalogEntry> Current { get; private set; } = new();

    /// <summary>Cut the current wait short so the next scan runs at once (e.g. a phone just connected).</summary>
    public void Wake()
    {
        CancellationTokenSource? wake;
        lock (_wakeGate) wake = _wake;
        try { wake?.Cancel(); } catch (ObjectDisposedException) { }
    }

    /// <summary>One rebuild now, serialized against the running loop; true when the list (or what else is watched) changed.</summary>
    public bool Tick()
    {
        lock (_gate)
        {
            var entries = _build();
            Current = entries;
            string json = SessionCatalog.ToJson(entries) + "|" + _alsoWatch();
            if (json == _lastJson) return false;
            _lastJson = json;
            _changed(entries);
            return true;
        }
    }

    public async Task RunAsync(CancellationToken ct)
    {
        while (!ct.IsCancellationRequested)
        {
            try { Tick(); }
            catch (Exception ex) { App.LogError(ex); }
            using var wake = CancellationTokenSource.CreateLinkedTokenSource(ct);
            lock (_wakeGate) _wake = wake;
            try { await _delay(_subscribers() > 0 ? _busy : _idle, wake.Token); }
            catch (OperationCanceledException) { }
            finally { lock (_wakeGate) if (_wake == wake) _wake = null; }
        }
    }
}
