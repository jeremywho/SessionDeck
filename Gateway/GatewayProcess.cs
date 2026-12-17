using System.Diagnostics;
using System.IO;
using System.Net;
using System.Net.Http;
using System.Security.Cryptography;
using System.Text.Json;
using SessionDeck.Host;

namespace SessionDeck.Gateway;

/// <summary>What the running gateway wrote about itself: <c>gateway.json</c> under the data dir.</summary>
internal sealed record GatewayRecord(int Pid, long StartTicks, int Port, string Exe, string AdminToken);

/// <summary>
/// The gateway runs as <c>SessionDeck.exe --gateway</c> from a stamped copy, like a host, so an app
/// update never finds its exe in use. The deck starts it when none is alive and replaces one that
/// runs an older copy; the gateway itself outlives the deck window.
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

    public static void WriteRecord(GatewayRecord r) => AtomicFile.Write(RecordPath, JsonSerializer.Serialize(r, new JsonSerializerOptions { WriteIndented = true }));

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
        try
        {
            using var http = new HttpClient { Timeout = TimeSpan.FromSeconds(2) };
            using var req = new HttpRequestMessage(HttpMethod.Post, $"http://127.0.0.1:{r.Port}/admin/quit") { Content = new StringContent("") };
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

    /// <summary>The <c>--gateway</c> entry point: serve until asked to quit. Returns the exit code.</summary>
    public static int Run()
    {
        using var mutex = new Mutex(true, MutexName, out bool isNew);
        if (!isNew) { Log("another gateway holds the mutex; exiting"); return 0; }
        var settings = Settings.Peek();
        if (!settings.Gateway.Enabled) { Log("gateway disabled in settings; exiting"); return 0; }

        var devices = new DeviceStore(Path.Combine(Settings.DataDir, "devices.json"));
        string adminToken = Convert.ToHexString(RandomNumberGenerator.GetBytes(16));
        var catalog = new SessionCatalog();
        var phoneRead = new PhoneReadStore(Path.Combine(Settings.DataDir, PhoneReadStore.FileName));
        var phoneEnded = new PhoneEndStore(Path.Combine(Settings.DataDir, PhoneEndStore.FileName));
        var hosts = new Dictionary<string, HostRecord>(StringComparer.OrdinalIgnoreCase);
        var gate = new object();
        List<CatalogEntry> current = new();

        string activePath = Path.Combine(Settings.DataDir, "active-sessions.json");
        (DateTime WriteUtc, long Length) activeStamp = default;
        Dictionary<string, long> settledAt = new(StringComparer.OrdinalIgnoreCase);
        IReadOnlyDictionary<string, long> SettledSnapshot()
        {
            try
            {
                var fi = new FileInfo(activePath);
                var stamp = fi.Exists ? (fi.LastWriteTimeUtc, fi.Length) : default;
                if (stamp != activeStamp)
                {
                    settledAt = fi.Exists ? SessionRegistry.ReadSettled(activePath) : new(StringComparer.OrdinalIgnoreCase);
                    activeStamp = stamp;
                }
            }
            catch { }
            return settledAt;
        }

        List<CatalogEntry> BuildCatalog(bool probeCodex)
        {
            if (probeCodex) CodexScanner.Probe();
            var pairs = SessionPipeline.Pair(SessionPipeline.Scan(prune: false));
            var built = catalog.Build(pairs, Settings.Peek(), DateTime.UtcNow, phoneRead.Snapshot(), SettledSnapshot());
            lock (gate)
            {
                hosts.Clear();
                foreach (var (h, _) in pairs) hosts[h.Id] = h;
                current = built;
            }
            return built;
        }

        GatewayServer? server = null;
        var quit = new TaskCompletionSource();
        var machine = new MachineLoadMonitor();
        var loop = new CatalogLoop(
            () => BuildCatalog(probeCodex: true),
            _ => server?.CatalogChanged(),
            () => server?.Subscribers ?? 0,
            alsoWatch: () => machine.Signature);

        server = new GatewayServer(IPAddress.Any, settings.Gateway.Port, devices,
            () => { lock (gate) return current; },
            id => { lock (gate) return hosts.GetValueOrDefault(id); },
            name => typeof(GatewayServer).Assembly.GetManifestResourceStream("www/" + name),
            adminToken, settings.Gateway.Relay.Key);
        server.QuitRequested += () => quit.TrySetResult();
        server.SubscriberConnected += () => loop.Wake();
        server.Folders = () => SessionStarter.Folders(Settings.Peek());
        // Read when asked, so naming a page (or taking it away) needs no restart.
        string pageFile = Path.Combine(Settings.DataDir, PhonePage.FileName);
        server.Pages = () => PhonePage.LoadAll(pageFile);
        server.MarkRead = sessionId =>
        {
            // The other phones learn at once; the deck folds the file in on its next refresh.
            if (phoneRead.Mark(sessionId, DateTime.UtcNow)) Task.Run(() => { try { loop.Tick(); } catch (Exception ex) { App.LogError(ex); } });
            return true;
        };
        server.Machine = () => machine.Latest;
        server.EndSession = hostId =>
        {
            HostRecord? host;
            lock (gate) host = hosts.GetValueOrDefault(hostId);
            if (host == null) return false;
            // Written before the host is told: the deck forgets the session even if the gateway goes away now.
            phoneEnded.Mark(host.Id, host.SessionId, DateTime.UtcNow);
            if (!host.HasExited) HostManager.Kill(host);
            Log($"a phone ended host {host.Id}");
            Task.Run(() => { Thread.Sleep(1500); try { loop.Tick(); } catch (Exception ex) { App.LogError(ex); } });
            return true;
        };
        server.StartSession = request =>
        {
            StartPlan? plan;
            // A chat needs claude.exe itself; without it there is nothing to start and the phone is told so.
            try { plan = SessionStarter.Plan(request, Settings.Peek()); }
            catch (InvalidOperationException ex) { Log($"a phone asked for a session that cannot be started: {ex.Message}"); return null; }
            if (plan == null) return null;
            var host = SessionStarter.Start(plan);
            Log($"started {plan.Provider} host {host.Id} in {plan.Cwd} for a phone");
            Task.Run(() => { Thread.Sleep(1500); try { loop.Tick(); } catch (Exception ex) { App.LogError(ex); } });
            return host.Id;
        };
        Console.CancelKeyPress += (_, e) => { e.Cancel = true; quit.TrySetResult(); };

        // Seed immediately from host records without blocking on the slow Codex handle probe so
        // port 7420 and the relay come up right away; CatalogLoop enriches with CodexProbe in the background.
        try { BuildCatalog(probeCodex: false); }
        catch (Exception ex) { App.LogError(ex); Log($"initial fast catalog build failed: {ex.Message}"); }
        try
        {
            server.StartAsync().GetAwaiter().GetResult();
        }
        catch (Exception ex)
        {
            Log($"listen failed on port {settings.Gateway.Port}: {ex.Message}");
            return 1;
        }
        var self = Process.GetCurrentProcess();
        WriteRecord(new GatewayRecord(self.Id, self.StartTime.ToUniversalTime().Ticks, server.Port, Environment.ProcessPath ?? "", adminToken));
        Log($"listening on port {server.Port}");

        using var cts = new CancellationTokenSource();
        var relay = StartRelay(settings, server.Port, Settings.DataDir);
        var relayRunning = relay != null ? Task.Run(() => relay.RunAsync(cts.Token)) : null;
        var running = Task.Run(() => loop.RunAsync(cts.Token));
        quit.Task.GetAwaiter().GetResult();
        Log("quit requested");
        cts.Cancel();
        try { running.Wait(TimeSpan.FromSeconds(5)); } catch { }
        try { relayRunning?.Wait(TimeSpan.FromSeconds(5)); } catch { }
        relay?.DisposeAsync().AsTask().GetAwaiter().GetResult();
        server.DisposeAsync().AsTask().GetAwaiter().GetResult();
        try { if (ReadRecord()?.Pid == self.Id) File.Delete(RecordPath); } catch { }
        try { if (relay != null) File.Delete(RelayTunnel.StatusPath(Settings.DataDir)); } catch { }
        return 0;
    }

    /// <summary>The tunnel to the VPS, when the settings turn it on and hold a key; its status lands in <c>relay.json</c> and in the log when it changes.</summary>
    internal static RelayTunnel? StartRelay(Settings settings, int gatewayPort, string dataDir)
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
