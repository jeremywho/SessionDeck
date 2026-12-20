using System.Diagnostics;
using System.IO;
using System.Net;
using System.Net.Http;
using System.Net.Sockets;
using System.Security.Cryptography;
using System.Text.Json;
using System.Text.Json.Serialization;
using SessionDeck.Daemon;
using SessionDeck.Host;

namespace SessionDeck.Gateway;

/// <summary>
/// What the running gateway wrote about itself: <c>gateway.json</c> under the data dir. <see cref="Port"/> is the phone
/// listener (0 while it is off); <see cref="DesktopPort"/> the loopback admin listener (0 in records from before it).
/// </summary>
internal sealed record GatewayRecord(int Pid, long StartTicks, int Port, string Exe, string AdminToken, int DesktopPort = 0)
{
    /// <summary>Where this machine's own admin requests go: the loopback listener when there is one.</summary>
    [JsonIgnore] public int AdminPort => DesktopPort > 0 ? DesktopPort : Port;
}

/// <summary>
/// The gateway runs as <c>SessionDeck.exe --gateway</c> (or <c>--daemon</c>) from a stamped copy, like a host, so an app
/// update never finds its exe in use. The deck starts it when none is alive and replaces one that runs an older copy;
/// the gateway itself outlives the deck window.
/// </summary>
internal static class GatewayProcess
{
    public static string RecordPath => Path.Combine(Settings.DataDir, "gateway.json");
    public static string LogPath => Path.Combine(Path.GetTempPath(), "sessiondeck-gateway.log");
    public static string MutexName => Settings.InstanceMutexName + "_Gateway";

    public static GatewayRecord? ReadRecord() => ReadRecord(RecordPath);

    internal static GatewayRecord? ReadRecord(string path)
    {
        try { return File.Exists(path) ? JsonSerializer.Deserialize<GatewayRecord>(File.ReadAllText(path)) : null; }
        catch (Exception ex) when (ex is JsonException or IOException) { return null; }
    }

    public static void WriteRecord(GatewayRecord r) => WriteRecord(RecordPath, r);

    internal static void WriteRecord(string path, GatewayRecord r) => AtomicFile.Write(path, JsonSerializer.Serialize(r, new JsonSerializerOptions { WriteIndented = true }));

    public static bool IsAlive(GatewayRecord r)
    {
        Process p;
        try { p = Process.GetProcessById(r.Pid); }
        catch { return false; }
        using (p)
        {
            try { if (p.HasExited) return false; } catch { }
            long? start = null;
            try { start = p.StartTime.ToUniversalTime().Ticks; } catch { }
            string name = "";
            try { name = p.ProcessName; } catch { }
            return HostLiveness.Alive(r.StartTicks, start, name, HostLiveness.BootTicksUtc());
        }
    }

    /// <summary>A live gateway from another copy of the exe is one an update left behind.</summary>
    public static bool ShouldReplace(GatewayRecord r, string currentExe) =>
        !string.Equals(Path.GetFullPath(r.Exe), Path.GetFullPath(currentExe), StringComparison.OrdinalIgnoreCase);

    public static string Spawnable() => HostManager.HostExe();

    static readonly object _ensureGate = new();

    public static bool IsMutexHeld()
    {
        if (!Mutex.TryOpenExisting(MutexName, out var existing)) return false;
        using (existing) return true;
    }

    public enum Outcome { Kept, Started, Replaced }

    /// <summary>Called by the deck at startup and by the periodic watchdog: start a gateway when none runs; replace one from an older exe.</summary>
    public static Outcome EnsureRunning(string? logOnStart = null)
    {
        lock (_ensureGate)
        {
            try
            {
                var outcome = EnsureRunning(ReadRecord(), Spawnable(), IsAlive, IsMutexHeld, AskToQuit, exe => { Spawn(exe); }, TimeSpan.FromSeconds(5));
                if (outcome == Outcome.Started && !string.IsNullOrEmpty(logOnStart)) Log(logOnStart);
                return outcome;
            }
            catch (Exception ex) { App.LogError(ex); return Outcome.Kept; }
        }
    }

    /// <summary>Called when gateway settings change: stops any live gateway and, when enabled, starts a fresh one under the same gate as the watchdog.</summary>
    public static void Restart(bool enabled)
    {
        lock (_ensureGate)
        {
            var record = ReadRecord();
            if (record != null && IsAlive(record))
            {
                AskToQuit(record);
                var deadline = DateTime.UtcNow + TimeSpan.FromSeconds(5);
                while (DateTime.UtcNow < deadline && IsAlive(record)) Thread.Sleep(100);
            }
            if (enabled)
            {
                try { EnsureRunning(ReadRecord(), Spawnable(), IsAlive, IsMutexHeld, AskToQuit, exe => { Spawn(exe); }, TimeSpan.FromSeconds(5)); }
                catch (Exception ex) { App.LogError(ex); }
            }
        }
    }

    internal static Outcome EnsureRunning(GatewayRecord? record, string exe, Func<GatewayRecord, bool> isAlive, Action<GatewayRecord> askToQuit, Action<string> spawn, TimeSpan quitWait) =>
        EnsureRunning(record, exe, isAlive, () => false, askToQuit, spawn, quitWait);

    internal static Outcome EnsureRunning(GatewayRecord? record, string exe, Func<GatewayRecord, bool> isAlive, Func<bool> isMutexHeld, Action<GatewayRecord> askToQuit, Action<string> spawn, TimeSpan quitWait)
    {
        if (record != null && isAlive(record))
        {
            if (!ShouldReplace(record, exe)) return Outcome.Kept;
            askToQuit(record);
            var deadline = DateTime.UtcNow + quitWait;
            while (DateTime.UtcNow < deadline && isAlive(record)) Thread.Sleep(20);
            spawn(exe);
            return Outcome.Replaced;
        }
        if (isMutexHeld()) return Outcome.Kept;
        spawn(exe);
        return Outcome.Started;
    }

    public static void AskToQuit(GatewayRecord r)
    {
        if (r.AdminPort <= 0) return;
        try
        {
            using var http = new HttpClient { Timeout = TimeSpan.FromSeconds(2) };
            using var req = new HttpRequestMessage(HttpMethod.Post, $"http://127.0.0.1:{r.AdminPort}/admin/quit") { Content = new StringContent("") };
            req.Headers.Add("X-Admin-Token", r.AdminToken);
            http.Send(req);
        }
        catch { }
    }

    public static Process Spawn(string exe)
    {
        var psi = new ProcessStartInfo(exe) { UseShellExecute = false, CreateNoWindow = true, WorkingDirectory = Environment.GetFolderPath(Environment.SpecialFolder.UserProfile) };
        psi.ArgumentList.Add("--gateway");
        SessionLauncher.StripFromChild(psi, HostManager.InheritedSessionMarkers(psi.Environment.Keys));
        return Process.Start(psi) ?? throw new InvalidOperationException("could not start the gateway");
    }

    public static void Log(string line)
    {
        try { File.AppendAllText(LogPath, $"{DateTime.Now:O} [{Environment.ProcessId}] {line}{Environment.NewLine}"); } catch { }
    }

    /// <summary>
    /// The <c>--gateway</c> / <c>--daemon</c> entry point: serve until asked to quit. Returns the exit code. The loopback
    /// desktop listener always runs; the phone listener and the relay run while the settings turn the gateway on.
    /// </summary>
    public static int Run(bool daemon = false)
    {
        using var mutex = new Mutex(true, MutexName, out bool isNew);
        if (!isNew) { Log("another gateway holds the mutex; exiting"); return 0; }
        // Read before anything scans: the first owned scan rewrites active-sessions.json without what a reboot took.
        var orphans = OrphansToResume(daemon);
        var settings = Settings.Peek();
        string dataDir = Settings.DataDir;

        var devices = new DeviceStore(Path.Combine(dataDir, "devices.json"));
        string adminToken = Convert.ToHexString(RandomNumberGenerator.GetBytes(16));
        var phoneRead = new PhoneReadStore(Path.Combine(dataDir, PhoneReadStore.FileName));
        var phoneEnded = new PhoneEndStore(Path.Combine(dataDir, PhoneEndStore.FileName));
        var machine = new MachineLoadMonitor();
        var quit = new TaskCompletionSource();

        // Not owned until a desktop client claims it: the WPF window may be running and writing the same files.
        var state = new DesktopStateService(phoneRead: phoneRead, desktopOwned: false);
        var actions = new DesktopActionService();
        var usage = new UsageService();
        var prs = new PrBoardService(state.SettingsSnapshot, state.MutateSettings, () => PrSessionView.SourcesFrom(state.PrSessions()), state.DescribeSession);
        GatewayServer server = null!;
        DesktopDaemonContext context = null!;
        var upkeep = new UpkeepService(
            d => context.AutoRestartAsync(d),
            () => server.DesktopSubscribers > 0 && state.SettingsSnapshot().AutoRestartOnUpdate,
            () => context.UpkeepCandidates());
        upkeep.VersionsChanged += state.DebouncedRefresh;
        ShutdownFreeze? freeze = null;
        Timer? machineWatch = null;
        MobileSide? mobile = null;
        var self = Process.GetCurrentProcess();

        try
        {
            server = new GatewayServer(IPAddress.Any, -1, devices,
                () => state.MobileCatalog,
                id => state.HostsById.GetValueOrDefault(id),
                name => typeof(GatewayServer).Assembly.GetManifestResourceStream("www/" + name),
                adminToken, settings.Gateway.Relay.Key, desktopPort: 0);
            mobile = new MobileSide(server, dataDir, (s, port, onStatus) => StartRelay(s, port, dataDir, onStatus),
                (mobilePort, desktopPort) => WriteRecord(new GatewayRecord(self.Id, self.StartTime.ToUniversalTime().Ticks, mobilePort, Environment.ProcessPath ?? "", adminToken, desktopPort)));
            var side = mobile;
            context = new DesktopDaemonContext(state, actions, usage, prs, upkeep, devices)
            {
                Machine = () => machine.Latest,
                Relay = () => side.RelayStatus,
                MobilePort = () => server.Port,
                ApplyGateway = side.ApplyAsync,
            };
            context.Attach(server);
            WirePhone(server, state, phoneRead, phoneEnded, dataDir);
            server.Machine = () => machine.Latest;
            server.QuitRequested += () => quit.TrySetResult();
            Console.CancelKeyPress += (_, e) => { e.Cancel = true; quit.TrySetResult(); };
            state.OwnershipTaken += () =>
            {
                Log("a desktop client took ownership of settings and the session registry");
                freeze ??= new ShutdownFreeze();
                if (!freeze.Start()) Log("shutdown listener did not start");
            };
            state.OwnershipReleased += () => Log("all desktop clients disconnected; releasing ownership of settings and the session registry");

            // A fast first list from host records, without waiting on the slow Codex handle probe, so both listeners answer at once.
            try { state.Rebuild(prune: false); }
            catch (Exception ex) { App.LogError(ex); Log($"initial fast catalog build failed: {ex.Message}"); }
            try { server.StartAsync().GetAwaiter().GetResult(); }
            catch (Exception ex)
            {
                Log($"desktop listen failed: {ex.Message}");
                return 1;
            }
            mobile.ApplyAsync(settings).GetAwaiter().GetResult();
            Log($"listening: desktop 127.0.0.1:{server.DesktopPort}, phones {(server.Port > 0 ? $"port {server.Port}" : "off")}");
            if (orphans.Count > 0) ResumeOrphansInBackground(orphans, state);

            state.RegisterShutdownHandler();
            state.StartWatchers();
            state.StartPolling();
            state.StartCodexProbe();
            usage.Start();
            prs.Start();
            upkeep.Start();
            string lastMachine = "";
            machineWatch = new Timer(_ =>
            {
                string signature = machine.Signature;
                if (signature == lastMachine) return;
                lastMachine = signature;
                server.CatalogChanged();
                server.MachineChanged();
            }, null, TimeSpan.FromSeconds(5), TimeSpan.FromSeconds(5));

            quit.Task.GetAwaiter().GetResult();
            Log("quit requested");
            return 0;
        }
        finally
        {
            machineWatch?.Dispose();
            upkeep.Dispose();
            prs.Dispose();
            usage.Dispose();
            freeze?.Dispose();
            try { mobile?.StopRelayAsync().GetAwaiter().GetResult(); } catch (Exception ex) { App.LogError(ex); }
            try { server?.DisposeAsync().AsTask().GetAwaiter().GetResult(); } catch (Exception ex) { App.LogError(ex); }
            state.Dispose();
            try { if (ReadRecord()?.Pid == self.Id) File.Delete(RecordPath); } catch { }
        }
    }

    /// <summary>Sessions a reboot or crash took, when this process is the one to bring them back (see <see cref="OrphanRestore.DaemonShouldResume"/>).</summary>
    static List<SavedSession> OrphansToResume(bool daemon)
    {
        try
        {
            bool wpf = daemon && OrphanRestore.WpfDeckRunning(OrphanRestore.MutexExists);
            string? disable = Environment.GetEnvironmentVariable(OrphanRestore.DisableVariable);
            if (!OrphanRestore.DaemonShouldResume(daemon, disable, wpf))
            {
                if (daemon) Log($"auto-resume off ({(disable == "1" ? OrphanRestore.DisableVariable + "=1" : "the WPF deck is running and resumes its own")})");
                return new();
            }
            var orphans = OrphanRestore.ComputeOrphaned();
            Log($"auto-resume: {orphans.Count} saved session(s) not live");
            return orphans;
        }
        catch (Exception ex)
        {
            App.LogError(ex);
            Log($"auto-resume: could not read the saved sessions: {ex.Message}");
            return new();
        }
    }

    /// <summary>After the listener answers: each spawn waits on its host, and the deck gives up on a daemon silent for 10 s.</summary>
    static void ResumeOrphansInBackground(List<SavedSession> orphans, DesktopStateService state) => Task.Run(() =>
    {
        try
        {
            string home = Environment.GetFolderPath(Environment.SpecialFolder.UserProfile);
            var settings = state.SettingsSnapshot();
            OrphanRestore.ResumeAll(orphans, s => OrphanRestore.PlanResume(s, settings, home), SessionStarter.Start, OrphanRestore.HostedNow,
                line => { Log(line); PerformanceLog.Write(line); },
                (s, ex) => { App.LogError(ex); Log($"auto-resume failed session={s.Id}: {ex.Message}"); });
            state.Rebuild();
        }
        catch (Exception ex) { App.LogError(ex); Log($"auto-resume failed: {ex.Message}"); }
    });

    /// <summary>What a phone can ask of the daemon beyond reading: mark read, end, start. Unchanged from the gateway's own.</summary>
    static void WirePhone(GatewayServer server, DesktopStateService state, PhoneReadStore phoneRead, PhoneEndStore phoneEnded, string dataDir)
    {
        void RebuildAfter(TimeSpan wait) => Task.Run(() =>
        {
            if (wait > TimeSpan.Zero) Thread.Sleep(wait);
            try { state.Rebuild(); } catch (Exception ex) { App.LogError(ex); }
        });

        server.SubscriberConnected += state.DebouncedRefresh;
        server.Folders = () => SessionStarter.Folders(state.SettingsSnapshot());
        // Read when asked, so naming a page (or taking it away) needs no restart.
        string pageFile = Path.Combine(dataDir, PhonePage.FileName);
        server.Pages = () => PhonePage.LoadAll(pageFile);
        server.MarkRead = sessionId =>
        {
            // Through the shared store, not the ledger: the window folds the file in, and the ledger is the window's until a desktop client claims it.
            if (phoneRead.Mark(sessionId, DateTime.UtcNow)) RebuildAfter(TimeSpan.Zero);
            return true;
        };
        server.EndSession = hostId =>
        {
            var host = state.HostsById.GetValueOrDefault(hostId);
            if (host == null) return false;
            // Written before the host is told: the deck forgets the session even if the gateway goes away now.
            phoneEnded.Mark(host.Id, host.SessionId, DateTime.UtcNow);
            if (!host.HasExited) HostManager.Kill(host);
            Log($"a phone ended host {host.Id}");
            RebuildAfter(TimeSpan.FromMilliseconds(1500));
            return true;
        };
        server.StartSession = request =>
        {
            StartPlan? plan;
            // A chat needs claude.exe itself; without it there is nothing to start and the phone is told so.
            try { plan = SessionStarter.Plan(request, state.SettingsSnapshot()); }
            catch (InvalidOperationException ex) { Log($"a phone asked for a session that cannot be started: {ex.Message}"); return null; }
            if (plan == null) return null;
            var host = SessionStarter.Start(plan);
            Log($"started {plan.Provider} host {host.Id} in {plan.Cwd} for a phone");
            RebuildAfter(TimeSpan.FromMilliseconds(1500));
            return host.Id;
        };
    }

    /// <summary>The tunnel to the VPS, when the settings turn it on and hold a key; its status lands in <c>relay.json</c> and in the log when it changes.</summary>
    internal static RelayTunnel? StartRelay(Settings settings, int gatewayPort, string dataDir, Action<RelayStatus>? onStatus = null)
    {
        var relay = settings.Gateway.Relay;
        if (!relay.Enabled || relay.Key.Trim().Length == 0) { Log("relay off"); return null; }
        string last = "";
        try
        {
            return new RelayTunnel(relay, gatewayPort, dataDir, RelayTunnel.StartSsh, RelayTunnel.HttpProbe(relay.PublicUrl, relay.Key), status =>
            {
                try { RelayTunnel.WriteStatus(dataDir, status); } catch (Exception ex) { App.LogError(ex); }
                string line = status.Reason == null ? status.State : $"{status.State}: {status.Reason}";
                if (line != last) { last = line; Log($"relay {line}"); }
                onStatus?.Invoke(status);
            });
        }
        catch (Exception ex)
        {
            // The relay must never take the LAN gateway down with it.
            Log($"relay not started: {ex.Message}");
            App.LogError(ex);
            return null;
        }
    }
}

/// <summary>
/// The phone side of the daemon: its listener, the relay that fronts it, and the record that says where both are.
/// Applied at startup and again whenever the gateway settings change, one change at a time, without touching the
/// desktop listener.
/// </summary>
internal sealed class MobileSide
{
    readonly GatewayServer _server;
    readonly string _dataDir;
    readonly Func<Settings, int, Action<RelayStatus>, RelayTunnel?> _startRelay;
    readonly Action<int, int> _writeRecord;
    readonly SemaphoreSlim _switch = new(1, 1);
    RelayTunnel? _relay;
    CancellationTokenSource? _relayStop;
    Task? _relayRun;
    volatile RelayStatus? _status;

    public MobileSide(GatewayServer server, string dataDir, Func<Settings, int, Action<RelayStatus>, RelayTunnel?> startRelay, Action<int, int> writeRecord)
    {
        _server = server;
        _dataDir = dataDir;
        _startRelay = startRelay;
        _writeRecord = writeRecord;
    }

    public RelayStatus? RelayStatus => _status;

    /// <summary>A port that cannot be bound leaves phones off, logged, rather than taking the desktop listener down too.</summary>
    public async Task ApplyAsync(Settings settings)
    {
        await _switch.WaitAsync();
        try
        {
            await StopRelayCoreAsync();
            var gateway = settings.Gateway;
            try { await _server.SetMobileListenerAsync(gateway.Enabled, gateway.Port, gateway.Relay.Key); }
            catch (Exception ex) when (ex is SocketException or IOException) { GatewayProcess.Log($"listen failed on port {gateway.Port}: {ex.Message}"); }
            _writeRecord(_server.Port, _server.DesktopPort);
            if (_server.Port > 0 && _startRelay(settings, _server.Port, Publish) is { } relay)
            {
                var stop = new CancellationTokenSource();
                _relay = relay;
                _relayStop = stop;
                _relayRun = Task.Run(() => relay.RunAsync(stop.Token));
            }
        }
        finally { _switch.Release(); }
    }

    void Publish(RelayStatus status)
    {
        _status = status;
        _server.RelayChanged(status);
    }

    public async Task StopRelayAsync()
    {
        await _switch.WaitAsync();
        try { await StopRelayCoreAsync(); }
        finally { _switch.Release(); }
    }

    async Task StopRelayCoreAsync()
    {
        var relay = _relay;
        var stop = _relayStop;
        var run = _relayRun;
        _relay = null;
        _relayStop = null;
        _relayRun = null;
        if (relay == null) return;
        stop?.Cancel();
        if (run != null) { try { await run.WaitAsync(TimeSpan.FromSeconds(5)); } catch { } }
        await relay.DisposeAsync();
        stop?.Dispose();
        try { File.Delete(RelayTunnel.StatusPath(_dataDir)); } catch { }
        _status = null;
        _server.RelayChanged(null);
    }
}
