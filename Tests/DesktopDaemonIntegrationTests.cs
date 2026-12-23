using System.Collections.Concurrent;
using System.Diagnostics;
using System.IO;
using System.Net;
using System.Net.Http;
using System.Net.Http.Headers;
using System.Net.Sockets;
using System.Net.WebSockets;
using System.Runtime.InteropServices;
using System.Text;
using System.Text.Json;
using SessionDeck.Daemon;
using SessionDeck.Gateway;
using SessionDeck.Host;
using Xunit;

namespace SessionDeck.Tests;

/// <summary>
/// The daemon's two listeners end to end: real <see cref="DesktopStateService"/>, <see cref="DesktopDaemonContext"/> and
/// <see cref="GatewayServer"/> over a fake scan, with every process, window and network side effect faked.
/// </summary>
[Collection("HostManager exe locators")]
public class DesktopDaemonIntegrationTests : IAsyncDisposable
{
    const string Admin = "ADMINSECRET0123456789";
    const string External = "11111111-1111-4111-8111-111111111111";
    const string InsidePane = "22222222-2222-4222-8222-222222222222";
    const string Companion = "33333333-3333-4333-8333-333333333333";
    static readonly DateTime T0 = new(2026, 12, 18, 12, 0, 0, DateTimeKind.Utc);

    readonly Func<string?> _claude = HostManager.ClaudeExeLocator;
    readonly Func<string?> _codex = HostManager.CodexExeLocator;
    readonly List<Rig> _rigs = new();

    public DesktopDaemonIntegrationTests()
    {
        HostManager.ClaudeExeLocator = () => @"C:\Tools\claude.exe";
        HostManager.CodexExeLocator = () => @"C:\Tools\codex.exe";
    }

    public async ValueTask DisposeAsync()
    {
        foreach (var rig in _rigs) await rig.DisposeAsync();
        HostManager.ClaudeExeLocator = _claude;
        HostManager.CodexExeLocator = _codex;
    }

    sealed class Rig : IAsyncDisposable
    {
        public readonly string Dir = Path.Combine(Path.GetTempPath(), "sd-daemon-" + Guid.NewGuid().ToString("N"));
        readonly object _lock = new();
        readonly List<HostRecord> _hosts = new();
        readonly List<SessionInfo> _sessions = new();
        readonly Dictionary<int, int> _parents = new();
        int _spawns;

        public AccountInfo Account = new() { Email = "a@example.com", Organization = "Org", AccountUuid = "u1" };
        public DateTime PrFetchedAt = T0;
        public int PrFetches;
        public bool HostsAlive = true;
        public Func<TimeSpan, Task> KillWait = _ => Task.CompletedTask;
        public Func<TimeSpan, Task> ContextWait = _ => Task.CompletedTask;
        public readonly ConcurrentQueue<StartPlan> Spawned = new();
        public readonly ConcurrentQueue<string> Calls = new();
        public readonly ConcurrentQueue<int> KilledTrees = new();
        public readonly ConcurrentQueue<ProcessStartInfo> Launched = new();
        public readonly ConcurrentQueue<SessionInfo> Activated = new();

        public readonly DesktopStateService State;
        public readonly DesktopActionService Actions;
        public readonly UsageService Usage;
        public readonly PrBoardService Prs;
        public readonly UpkeepService Upkeep;
        public readonly DeviceStore Devices;
        public readonly DesktopDaemonContext Context;
        public readonly GatewayServer Server;

        public string SettingsPath => Path.Combine(Dir, "settings.json");

        public Rig(bool owned, int mobilePort, string settingsJson = "{\"ReadAt\":{}}")
        {
            Directory.CreateDirectory(Dir);
            Directory.CreateDirectory(Path.Combine(Dir, "accounts"));
            File.WriteAllText(SettingsPath, settingsJson);
            State = new DesktopStateService(SettingsPath, Scan, manageRegistry: false, dataDir: Dir, desktopOwned: owned);
            Actions = new DesktopActionService
            {
                Spawn = plan =>
                {
                    int n = Interlocked.Increment(ref _spawns);
                    var host = new HostRecord
                    {
                        Id = "new" + n, Port = 41000 + n, Token = "NEWTOKEN" + n, Kind = plan.Kind, Provider = plan.Provider,
                        SessionId = plan.SessionId, Cwd = plan.Cwd, Protocol = HostRecord.CurrentProtocol, StartedAt = T0,
                    };
                    lock (_lock) _hosts.Add(host);
                    Spawned.Enqueue(plan);
                    return host;
                },
                KillHost = h => Calls.Enqueue("kill:" + h.Id),
                ForgetHost = h =>
                {
                    Calls.Enqueue("forget-host:" + h.Id);
                    lock (_lock) _hosts.RemoveAll(x => x.Id == h.Id);
                },
                ReloadHost = _ => null,
                HostAlive = _ => HostsAlive,
                ForgetSession = id => Calls.Enqueue("forget-session:" + id),
                EnsureCodexCurrent = () => Task.FromResult(true),
                CanResume = (_, _) => true,
                HasTranscript = (_, _, _, _) => true,
                WrapperConfigDirs = () => Array.Empty<string>(),
                ProfileOfConfigDir = _ => "",
                ConfigDirFor = _ => "",
                HereticAvailable = () => false,
                AccountsRoot = Path.Combine(Dir, "accounts"),
                ReadScript = _ => "",
                KillProcessTree = pid => KilledTrees.Enqueue(pid),
                FileExists = _ => true,
                FolderExists = _ => false,
                Launch = psi => Launched.Enqueue(psi),
                Activate = s => { Activated.Enqueue(s); return true; },
                Delay = t => KillWait(t),
                Log = _ => { },
                LogError = _ => { },
                HomeDir = Dir,
            };
            Usage = new UsageService(
                isCpaConfigured: () => false,
                fetchCpa: _ => Task.FromResult<CpaUsageSnapshot?>(null),
                fetchApi: _ => Task.FromResult<List<UsageMeter>?>(null),
                readAccount: () => Account,
                readCodexMeters: () => Array.Empty<UsageMeter>(),
                utcNow: () => T0,
                startWatcher: false);
            Prs = new PrBoardService(State.SettingsSnapshot, State.MutateSettings, () => Array.Empty<SessionSource>(), State.DescribeSession,
                fetchGithub: _ =>
                {
                    Interlocked.Increment(ref PrFetches);
                    return Task.FromResult(new PrSnapshot(PrSourceStatus.Ok, Array.Empty<PullRequest>(), Array.Empty<string>(), "", PrFetchedAt));
                },
                scanWorktrees: (_, _) => (new List<Worktree>(), new Dictionary<string, LocalState>()),
                utcNow: () => T0);
            Upkeep = new UpkeepService(_ => Task.FromResult(true), () => false, null, new AutoRestartLedger(Path.Combine(Dir, "auto-restarts.json")),
                installedVersionOf: _ => "", envTargetOf: _ => "env-none", versionsCheckedAt: () => T0, refreshVersions: () => { },
                codexNeedsUpdate: () => false, ensureCodexCurrent: () => Task.FromResult(true), refreshEnvironment: () => { }, utcNow: () => T0);
            Devices = new DeviceStore(Path.Combine(Dir, "devices.json"));
            Server = new GatewayServer(IPAddress.Loopback, mobilePort, Devices, () => State.MobileCatalog, id => State.HostsById.GetValueOrDefault(id),
                name => typeof(GatewayServer).Assembly.GetManifestResourceStream("www/" + name), Admin, "", desktopPort: 0);
            Context = new DesktopDaemonContext(State, Actions, Usage, Prs, Upkeep, Devices)
            {
                Machine = () => new MachineLoad(12, 40, 51.2, 128.0, 3, T0),
                Relay = () => new RelayStatus("connected", null, T0, T0),
                MobilePort = () => Server.Port,
                LanAddress = () => "192.0.2.10",
                Folders = _ => new List<string> { @"C:\work" },
                ApplyGateway = s => Server.SetMobileListenerAsync(s.Gateway.Enabled, s.Gateway.Port, s.Gateway.Relay.Key),
                Delay = t => ContextWait(t),
            };
            Context.Attach(Server);
            Server.Machine = () => new MachineLoad(12, 40, 51.2, 128.0, 3, T0);
            State.Rebuild();
            Server.StartAsync().GetAwaiter().GetResult();
        }

        ScanResult Scan(bool prune)
        {
            lock (_lock) return new ScanResult(new List<SessionInfo>(_sessions), new List<HostRecord>(_hosts), new Dictionary<int, int>(_parents), new List<SessionInfo>(), 0, 0, 0);
        }

        public void Live(IEnumerable<HostRecord> hosts, IEnumerable<SessionInfo> sessions, Dictionary<int, int>? parents = null)
        {
            lock (_lock)
            {
                _hosts.Clear(); _hosts.AddRange(hosts);
                _sessions.Clear(); _sessions.AddRange(sessions);
                _parents.Clear();
                foreach (var (k, v) in parents ?? new()) _parents[k] = v;
            }
            State.Rebuild();
        }

        /// <summary>The host's process is gone and its record pruned, with no rebuild: only the next scan sees it.</summary>
        public void Exit(string hostId)
        {
            lock (_lock) _hosts.RemoveAll(h => h.Id == hostId);
        }

        public HttpClient Desktop(string? token = Admin)
        {
            var c = new HttpClient { BaseAddress = new Uri($"http://127.0.0.1:{Server.DesktopPort}"), Timeout = TimeSpan.FromSeconds(10) };
            if (token != null) c.DefaultRequestHeaders.Add("X-Admin-Token", token);
            return c;
        }

        public HttpClient Mobile(string? bearer = null, string? adminToken = null)
        {
            var c = new HttpClient { BaseAddress = new Uri($"http://127.0.0.1:{Server.Port}"), Timeout = TimeSpan.FromSeconds(10) };
            if (bearer != null) c.DefaultRequestHeaders.Authorization = new AuthenticationHeaderValue("Bearer", bearer);
            if (adminToken != null) c.DefaultRequestHeaders.Add("X-Admin-Token", adminToken);
            return c;
        }

        public async Task<ClientWebSocket> EventsAsync()
        {
            var ws = new ClientWebSocket();
            await ws.ConnectAsync(new Uri($"ws://127.0.0.1:{Server.DesktopPort}/desktop/events?adminToken={Admin}"), CancellationToken.None).WaitAsync(TimeSpan.FromSeconds(10));
            return ws;
        }

        public async Task<string> PairAsync()
        {
            string code = Devices.IssuePairingCode(DateTime.UtcNow);
            using var c = Mobile();
            var res = await c.PostAsync("/pair", Json(new { code, deviceName = "Test phone" }));
            Assert.Equal(HttpStatusCode.OK, res.StatusCode);
            using var doc = JsonDocument.Parse(await res.Content.ReadAsStringAsync());
            return doc.RootElement.GetProperty("token").GetString()!;
        }

        public async ValueTask DisposeAsync()
        {
            await Server.DisposeAsync();
            Upkeep.Dispose();
            Prs.Dispose();
            Usage.Dispose();
            State.Dispose();
            try { Directory.Delete(Dir, true); } catch { }
        }
    }

    Rig NewRig(bool owned = false, int mobilePort = 0, string settingsJson = "{\"ReadAt\":{}}")
    {
        var rig = new Rig(owned, mobilePort, settingsJson);
        _rigs.Add(rig);
        return rig;
    }

    static StringContent Json(object value) => new(JsonSerializer.Serialize(value), Encoding.UTF8, "application/json");

    static HostRecord Host(string id, string sessionId, string provider = "Claude", int hostPid = 0, int childPid = 0, string status = "idle") => new()
    {
        Id = id, SessionId = sessionId, Provider = provider, Port = 5555, Token = "HOSTTOKEN" + id, AgentStatus = status, LastEvent = "Stop",
        StatusAt = T0, Protocol = HostRecord.CurrentProtocol, StartedAt = T0.AddMinutes(-60), HostPid = hostPid, ChildPid = childPid, Cwd = @"C:\work",
    };

    static SessionInfo Info(string sessionId, string name, int pid = 0, SessionProvider provider = SessionProvider.Claude, string kind = "interactive") => new()
    {
        SessionId = sessionId, Status = "idle", Kind = kind, Name = name, Provider = provider, Pid = pid, Cwd = @"C:\work",
        StatusUpdatedAt = T0.ToLocalTime(), UpdatedAt = T0.ToLocalTime(), Model = "claude-opus-5", TranscriptPath = @"C:\work\t.jsonl",
    };

    /// <summary>One deck host (h1 running s1 as pid 501 under its pane 500), a terminal elsewhere, a CLI inside the deck's pane, and a headless companion.</summary>
    static void Standard(Rig rig) => rig.Live(
        new[] { Host("h1", "s1", hostPid: 400, childPid: 500) },
        new[]
        {
            Info("s1", "deck one", pid: 501),
            Info(External, "elsewhere", pid: 900),
            Info(InsidePane, "inside a pane", pid: 502),
            Info(Companion, "companion", pid: 950, provider: SessionProvider.Codex, kind: "companion"),
        },
        new Dictionary<int, int> { [501] = 500, [502] = 500, [500] = 400 });

    static async Task<JsonElement> NextFrame(ClientWebSocket ws)
    {
        var buf = new byte[1 << 16];
        var ms = new MemoryStream();
        WebSocketReceiveResult r;
        do
        {
            r = await ws.ReceiveAsync(buf, CancellationToken.None).WaitAsync(TimeSpan.FromSeconds(10));
            ms.Write(buf, 0, r.Count);
        } while (!r.EndOfMessage);
        Assert.NotEqual(WebSocketMessageType.Close, r.MessageType);
        return JsonDocument.Parse(ms.ToArray()).RootElement.Clone();
    }

    static async Task<JsonElement> FrameOf(ClientWebSocket ws, string type, Func<JsonElement, bool>? match = null)
    {
        var deadline = DateTime.UtcNow.AddSeconds(10);
        while (DateTime.UtcNow < deadline)
        {
            var frame = await NextFrame(ws);
            if (frame.GetProperty("type").GetString() == type && (match == null || match(frame))) return frame;
        }
        throw new TimeoutException($"no {type} frame");
    }

    static async Task<JsonElement> JsonOf(HttpResponseMessage res) => JsonDocument.Parse(await res.Content.ReadAsStringAsync()).RootElement.Clone();

    static async Task WaitUntil(Func<bool> condition)
    {
        var deadline = DateTime.UtcNow.AddSeconds(10);
        while (!condition())
        {
            if (DateTime.UtcNow > deadline) throw new TimeoutException("condition not met within 10 s");
            await Task.Delay(20);
        }
    }

    static int FreePort()
    {
        var l = new TcpListener(IPAddress.Loopback, 0);
        l.Start();
        int port = ((IPEndPoint)l.LocalEndpoint).Port;
        l.Stop();
        return port;
    }

    // ---------------- listeners ----------------

    [Fact]
    public async Task The_desktop_listener_needs_the_admin_token_and_the_phone_listener_never_serves_desktop_routes()
    {
        var rig = NewRig();
        Standard(rig);
        Assert.True(rig.Server.Port > 0);
        Assert.True(rig.Server.DesktopPort > 0);
        Assert.NotEqual(rig.Server.Port, rig.Server.DesktopPort);

        using (var anon = rig.Desktop(token: null))
        {
            Assert.Equal(HttpStatusCode.NoContent, (await anon.GetAsync("/health")).StatusCode);
            Assert.Equal(HttpStatusCode.Unauthorized, (await anon.GetAsync("/desktop/snapshot")).StatusCode);
            Assert.Equal(HttpStatusCode.Unauthorized, (await anon.GetAsync($"/desktop/snapshot?adminToken={Admin}")).StatusCode);
            Assert.Equal(HttpStatusCode.Unauthorized, (await anon.GetAsync("/devices")).StatusCode);
        }
        using (var wrong = rig.Desktop(token: "WRONG"))
            Assert.Equal(HttpStatusCode.Unauthorized, (await wrong.GetAsync("/desktop/snapshot")).StatusCode);
        using (var proxied = rig.Desktop())
        {
            proxied.DefaultRequestHeaders.Add("X-Forwarded-For", "203.0.113.9");
            Assert.Equal(HttpStatusCode.Forbidden, (await proxied.GetAsync("/desktop/snapshot")).StatusCode);
        }

        using var desktop = rig.Desktop();
        var snapshot = await JsonOf(await desktop.GetAsync("/desktop/snapshot"));
        foreach (var key in new[] { "sessions", "external", "externalCount", "groups", "deck", "settings", "usage", "prs", "machine", "relay", "profiles", "folders", "devices" })
            Assert.True(snapshot.TryGetProperty(key, out _), key);
        var h1 = snapshot.GetProperty("sessions").EnumerateArray().Single(e => e.GetProperty("hostId").GetString() == "h1");
        Assert.Equal("HOSTTOKENh1", h1.GetProperty("token").GetString());
        Assert.Equal(5555, h1.GetProperty("port").GetInt32());
        Assert.Equal(2, snapshot.GetProperty("externalCount").GetInt32());
        Assert.Equal(HttpStatusCode.OK, (await desktop.GetAsync("/devices")).StatusCode);
        Assert.Equal(HttpStatusCode.OK, (await desktop.PostAsync("/admin/pair-code", new StringContent(""))).StatusCode);
        Assert.Equal(HttpStatusCode.NotFound, (await desktop.GetAsync("/desktop/nope")).StatusCode);
        Assert.Equal(HttpStatusCode.MethodNotAllowed, (await desktop.DeleteAsync("/desktop/snapshot")).StatusCode);

        using (var phoneAdmin = rig.Mobile(adminToken: Admin))
        {
            foreach (var path in new[] { "/desktop/snapshot", "/desktop", "/desktop/profiles", "/DESKTOP/snapshot" })
                Assert.Equal(HttpStatusCode.NotFound, (await phoneAdmin.GetAsync(path)).StatusCode);
            Assert.Equal(HttpStatusCode.NotFound, (await phoneAdmin.PostAsync("/desktop/read-all", new StringContent(""))).StatusCode);
            var list = await phoneAdmin.GetStringAsync("/sessions");
            Assert.Contains("\"hostId\":\"h1\"", list);
            Assert.DoesNotContain("HOSTTOKEN", list);
        }
        using (var ws = new ClientWebSocket())
            await Assert.ThrowsAsync<WebSocketException>(() => ws.ConnectAsync(new Uri($"ws://127.0.0.1:{rig.Server.Port}/desktop/events?adminToken={Admin}"), CancellationToken.None));
        using (var ws = new ClientWebSocket())
            await Assert.ThrowsAsync<WebSocketException>(() => ws.ConnectAsync(new Uri($"ws://127.0.0.1:{rig.Server.DesktopPort}/desktop/events?adminToken=WRONG"), CancellationToken.None));
        using (var ws = new ClientWebSocket())
        {
            ws.Options.SetRequestHeader("Origin", $"http://127.0.0.1:{rig.Server.DesktopPort}");
            await Assert.ThrowsAsync<WebSocketException>(() => ws.ConnectAsync(new Uri($"ws://127.0.0.1:{rig.Server.DesktopPort}/desktop/events?adminToken={Admin}"), CancellationToken.None));
        }
        Assert.Equal(0, rig.Server.DesktopSubscribers);
        Assert.False(rig.State.DesktopOwned);
    }

    [Fact]
    public async Task With_phones_off_only_the_loopback_listener_runs_and_serves_the_desktop()
    {
        var rig = NewRig(mobilePort: -1);
        Standard(rig);
        Assert.Equal(0, rig.Server.Port);
        Assert.True(rig.Server.DesktopPort > 0);

        using var desktop = rig.Desktop();
        var snapshot = await JsonOf(await desktop.GetAsync("/desktop/snapshot"));
        Assert.Equal("h1", snapshot.GetProperty("sessions")[0].GetProperty("hostId").GetString());

        using var ws = await rig.EventsAsync();
        var first = await NextFrame(ws);
        Assert.Equal("sessions", first.GetProperty("type").GetString());
        Assert.Equal(1, rig.Server.DesktopSubscribers);
        Assert.Equal(0, rig.Server.Subscribers);

        var code = await JsonOf(await desktop.PostAsync("/desktop/pair-code", new StringContent("")));
        Assert.Equal(8, code.GetProperty("code").GetString()!.Length);
        Assert.Equal(JsonValueKind.Null, code.GetProperty("qrPayload").ValueKind);
        Assert.Equal(JsonValueKind.Null, code.GetProperty("lanBase").ValueKind);
        await ws.CloseAsync(WebSocketCloseStatus.NormalClosure, "", CancellationToken.None);
    }

    // ---------------- events ----------------

    [Fact]
    public async Task Desktop_events_send_the_state_at_once_and_then_every_change()
    {
        var rig = NewRig();
        Standard(rig);
        using var ws = await rig.EventsAsync();
        var types = new List<string>();
        for (int i = 0; i < 6; i++) types.Add((await NextFrame(ws)).GetProperty("type").GetString()!);
        Assert.Equal(new[] { "sessions", "usage", "prs", "machine", "relay", "settings" }, types);
        Assert.True(rig.State.DesktopOwned);

        rig.Live(new[] { Host("h1", "s1", hostPid: 400, childPid: 500), Host("h2", "s2") }, new[] { Info("s1", "deck one", pid: 501), Info("s2", "deck two") },
            new Dictionary<int, int> { [501] = 500 });
        var sessions = await FrameOf(ws, "sessions", f => f.GetProperty("sessions").GetArrayLength() == 2);
        Assert.Contains(sessions.GetProperty("sessions").EnumerateArray(), e => e.GetProperty("hostId").GetString() == "h2");

        rig.Account = new AccountInfo { Email = "b@example.com", Organization = "Org", AccountUuid = "u1" };
        await rig.Usage.RefreshAsync();
        var usage = await FrameOf(ws, "usage");
        Assert.Equal("b@example.com", usage.GetProperty("usage").GetProperty("email").GetString());

        using var desktop = rig.Desktop();
        Assert.Equal(HttpStatusCode.NoContent, (await desktop.PostAsync("/desktop/visibility", Json(new { visible = true, focused = true, activeHostId = "h1", hasPrPane = true }))).StatusCode);
        var prs = await FrameOf(ws, "prs", f => f.GetProperty("board").GetProperty("status").GetString() == "ok");
        Assert.Equal(0, prs.GetProperty("board").GetProperty("total").GetInt32());

        rig.PrFetchedAt = T0.AddMinutes(1);
        Assert.Equal(HttpStatusCode.Accepted, (await desktop.PostAsync("/desktop/prs/refresh", new StringContent(""))).StatusCode);
        var fetched = await FrameOf(ws, "prsFetched");
        Assert.Equal(T0.AddMinutes(1), fetched.GetProperty("fetchedAt").GetDateTime().ToUniversalTime());

        Assert.Equal(HttpStatusCode.OK, (await desktop.PatchAsync("/desktop/settings", Json(new { theme = "Light" }))).StatusCode);
        var settings = await FrameOf(ws, "settings", f => f.GetProperty("settings").GetProperty("theme").GetString() == "Light");
        Assert.Equal("Light", settings.GetProperty("settings").GetProperty("theme").GetString());

        var restart = await desktop.PostAsync("/desktop/sessions/h2/restart", Json(new { }));
        Assert.Equal(HttpStatusCode.OK, restart.StatusCode);
        var result = await JsonOf(restart);
        string newId = result.GetProperty("newHostId").GetString()!;
        Assert.Equal("h2", result.GetProperty("oldHostId").GetString());
        var replaced = await FrameOf(ws, "hostReplaced");
        Assert.Equal("h2", replaced.GetProperty("oldHostId").GetString());
        Assert.Equal(newId, replaced.GetProperty("newHostId").GetString());
        Assert.Equal(newId, replaced.GetProperty("host").GetProperty("hostId").GetString());
        Assert.Contains("kill:h2", rig.Calls);
        Assert.Contains("forget-host:h2", rig.Calls);

        await ws.CloseAsync(WebSocketCloseStatus.NormalClosure, "", CancellationToken.None);
        await WaitUntil(() => rig.Server.DesktopSubscribers == 0);
    }

    [Fact]
    public async Task Machine_and_relay_changes_reach_desktop_subscribers()
    {
        var rig = NewRig();
        using var ws = await rig.EventsAsync();
        for (int i = 0; i < 6; i++) await NextFrame(ws);
        rig.Server.MachineChanged();
        Assert.Equal(12, (await FrameOf(ws, "machine")).GetProperty("machine").GetProperty("cpuPercent").GetInt32());
        rig.Server.RelayChanged(new RelayStatus("down", "no key file", null, null));
        Assert.Equal("down", (await FrameOf(ws, "relay")).GetProperty("relay").GetProperty("state").GetString());
        rig.Server.RelayChanged(null);
        Assert.Equal(JsonValueKind.Null, (await FrameOf(ws, "relay")).GetProperty("relay").ValueKind);
    }

    // ---------------- security ----------------

    [Fact]
    public async Task Adopt_acts_only_on_a_session_the_daemon_found_outside_the_deck_by_its_own_pid()
    {
        var rig = NewRig();
        Standard(rig);
        using var desktop = rig.Desktop();
        foreach (var id in new[] { "s1", InsidePane, "44444444-4444-4444-8444-444444444444", "" })
            Assert.Equal(HttpStatusCode.NotFound, (await desktop.PostAsync("/desktop/sessions/adopt", Json(new { sessionId = id, pid = 501, provider = "Claude", cwd = @"C:\" }))).StatusCode);
        Assert.Equal(HttpStatusCode.Conflict, (await desktop.PostAsync("/desktop/sessions/adopt", Json(new { sessionId = Companion }))).StatusCode);
        Assert.Equal(HttpStatusCode.BadRequest, (await desktop.PostAsync("/desktop/sessions/adopt", new StringContent("nope"))).StatusCode);
        Assert.Empty(rig.KilledTrees);
        Assert.Empty(rig.Spawned);

        var adopted = await desktop.PostAsync("/desktop/sessions/adopt", Json(new { sessionId = External, pid = 4, provider = "Codex", cwd = @"C:\Windows" }));
        Assert.Equal(HttpStatusCode.Created, adopted.StatusCode);
        var body = await JsonOf(adopted);
        Assert.StartsWith("new", body.GetProperty("hostId").GetString());
        Assert.Equal(new[] { 900 }, rig.KilledTrees);
        var plan = rig.Spawned.Single();
        Assert.Equal(External, plan.SessionId);
        Assert.Equal("Claude", plan.Provider);
        Assert.Equal(@"C:\work", plan.Cwd);
    }

    [Fact]
    public async Task Focus_external_never_reaches_a_deck_hosted_session_or_one_inside_a_deck_pane()
    {
        var rig = NewRig();
        Standard(rig);
        using var desktop = rig.Desktop();
        foreach (var id in new[] { "s1", InsidePane, "nope" })
            Assert.Equal(HttpStatusCode.NotFound, (await desktop.PostAsync("/desktop/focus-external", Json(new { sessionId = id }))).StatusCode);
        Assert.Empty(rig.Activated);

        var res = await desktop.PostAsync("/desktop/focus-external", Json(new { sessionId = External, pid = 501 }));
        Assert.Equal(HttpStatusCode.OK, res.StatusCode);
        Assert.True((await JsonOf(res)).GetProperty("focused").GetBoolean());
        Assert.Equal(900, rig.Activated.Single().Pid);
    }

    // ---------------- ownership ----------------

    [Fact]
    public async Task Until_a_desktop_client_claims_it_the_daemon_writes_no_settings_and_follows_the_file()
    {
        var rig = NewRig();
        Standard(rig);
        byte[] before = File.ReadAllBytes(rig.SettingsPath);
        new PhoneReadStore(Path.Combine(rig.Dir, PhoneReadStore.FileName)).Mark("s1", DateTime.UtcNow);
        rig.State.Rebuild();
        Assert.True(rig.State.MobileCatalog.Single().ReadAtMs > 0);
        using (var desktop = rig.Desktop())
        {
            Assert.Equal(HttpStatusCode.OK, (await desktop.GetAsync("/desktop/snapshot")).StatusCode);
            Assert.Equal(HttpStatusCode.OK, (await desktop.GetAsync("/desktop/profiles")).StatusCode);
        }
        Assert.False(rig.State.DesktopOwned);
        Assert.Equal(before, File.ReadAllBytes(rig.SettingsPath));

        File.WriteAllText(rig.SettingsPath, "{\"ReadAt\":{},\"SessionGroups\":[{\"Name\":\"Window group\",\"Members\":[\"s1\"]}]}");
        rig.State.Rebuild();
        Assert.Equal("Window group", rig.State.MobileCatalog.Single().Group);

        using (var desktop = rig.Desktop())
            Assert.Equal(HttpStatusCode.NoContent, (await desktop.PostAsync("/desktop/read", Json(new { sessionId = "s1" }))).StatusCode);
        Assert.True(rig.State.DesktopOwned);
        string saved = File.ReadAllText(rig.SettingsPath);
        Assert.Contains("\"s1\"", saved);
        Assert.Contains("Window group", saved);
    }

    [Fact]
    public async Task Connecting_to_desktop_events_claims_the_files()
    {
        var rig = NewRig();
        Assert.False(rig.State.DesktopOwned);
        using var ws = await rig.EventsAsync();
        await NextFrame(ws);
        Assert.True(rig.State.DesktopOwned);
    }

    [Fact]
    public async Task The_last_desktop_socket_to_close_releases_the_files_and_the_next_one_claims_them_as_they_are_on_disk()
    {
        var rig = NewRig();
        Standard(rig);
        var first = await rig.EventsAsync();
        await NextFrame(first);
        Assert.True(rig.State.DesktopOwned);

        using var second = await rig.EventsAsync();
        await NextFrame(second);
        await WaitUntil(() => rig.Server.DesktopClaimants == 2);

        first.Abort();
        first.Dispose();
        await WaitUntil(() => rig.Server.DesktopClaimants == 1);
        Assert.True(rig.State.DesktopOwned);

        await second.CloseAsync(WebSocketCloseStatus.NormalClosure, "", CancellationToken.None);
        await WaitUntil(() => !rig.State.DesktopOwned);
        Assert.Equal(0, rig.Server.DesktopClaimants);

        byte[] before = File.ReadAllBytes(rig.SettingsPath);
        Assert.True(rig.State.MarkRead("s1", DateTime.UtcNow.AddMinutes(1)));
        Assert.Equal(before, File.ReadAllBytes(rig.SettingsPath));
        File.WriteAllText(rig.SettingsPath, "{\"ReadAt\":{},\"SessionGroups\":[{\"Name\":\"Window group\",\"Members\":[\"s1\"]}]}");
        rig.State.Rebuild();
        Assert.Equal("Window group", rig.State.MobileCatalog.Single().Group);

        File.WriteAllText(rig.SettingsPath, "{\"ReadAt\":{},\"Theme\":\"Light\",\"SessionGroups\":[{\"Name\":\"Later group\",\"Members\":[\"s1\"]}]}");
        using var third = await rig.EventsAsync();
        var settings = await FrameOf(third, "settings");
        Assert.True(rig.State.DesktopOwned);
        Assert.Equal("Later group", settings.GetProperty("settings").GetProperty("sessionGroups")[0].GetProperty("name").GetString());
        Assert.Equal("Light", settings.GetProperty("settings").GetProperty("theme").GetString());
    }

    // ---------------- routes ----------------

    [Fact]
    public async Task Read_marks_groups_and_layout_round_trip()
    {
        var rig = NewRig();
        rig.Live(new[] { Host("h1", "s1", status: "idle"), Host("h2", "s2", status: "idle") }, new[] { Info("s1", "one"), Info("s2", "two") });
        using var desktop = rig.Desktop();

        Assert.Equal(HttpStatusCode.BadRequest, (await desktop.PostAsync("/desktop/read", Json(new { }))).StatusCode);
        Assert.Equal(HttpStatusCode.NoContent, (await desktop.PostAsync("/desktop/read", Json(new { sessionId = "s1" }))).StatusCode);
        Assert.True(rig.State.DesktopSessions.Sessions.Single(e => e.HostId == "h1").ReadAtMs > 0);
        var all = await JsonOf(await desktop.PostAsync("/desktop/read-all", new StringContent("")));
        Assert.Equal(1, all.GetProperty("count").GetInt32());
        Assert.True(rig.State.DesktopSessions.Sessions.Single(e => e.HostId == "h2").ReadAtMs > 0);
        var again = await JsonOf(await desktop.PostAsync("/desktop/read-all", new StringContent("")));
        Assert.Equal(0, again.GetProperty("count").GetInt32());

        var groups = await desktop.PutAsync("/desktop/groups", Json(new { groups = new[] { new { name = "Work", collapsed = true, members = new[] { "s2" } } } }));
        Assert.Equal(HttpStatusCode.OK, groups.StatusCode);
        Assert.Equal("Work", (await JsonOf(groups)).GetProperty("groups")[0].GetProperty("name").GetString());
        Assert.Equal("Work", rig.State.DesktopSessions.Sessions.Single(e => e.HostId == "h2").Group);
        Assert.Equal(HttpStatusCode.BadRequest, (await desktop.PutAsync("/desktop/groups", Json(new { groups = new[] { new { name = "A" }, new { name = "A" } } }))).StatusCode);
        Assert.Equal(HttpStatusCode.BadRequest, (await desktop.PutAsync("/desktop/groups", Json(new { nope = 1 }))).StatusCode);

        var layout = new { columns = new[] { new { hosts = new[] { "h1", "h2" }, sessions = new[] { "s1", "s2" }, active = "h2", fraction = 0.5 } }, focused = 0 };
        Assert.Equal(HttpStatusCode.NoContent, (await desktop.PutAsync("/desktop/layout", Json(layout))).StatusCode);
        var deck = (await JsonOf(await desktop.GetAsync("/desktop/snapshot"))).GetProperty("deck");
        Assert.Equal("h2", deck.GetProperty("columns")[0].GetProperty("active").GetString());
        Assert.Contains("\"h2\"", File.ReadAllText(rig.SettingsPath));
    }

    [Fact]
    public async Task Patching_the_gateway_settings_starts_and_stops_the_phone_listener_without_dropping_the_desktop_socket()
    {
        var rig = NewRig(mobilePort: -1);
        using var desktop = rig.Desktop();
        using var ws = await rig.EventsAsync();
        for (int i = 0; i < 6; i++) await NextFrame(ws);
        Assert.Equal(0, rig.Server.Port);

        Assert.Equal(HttpStatusCode.BadRequest, (await desktop.PatchAsync("/desktop/settings", Json(new { theme = 5 }))).StatusCode);

        int port = FreePort();
        var on = await desktop.PatchAsync("/desktop/settings", Json(new { gateway = new { enabled = true, port } }));
        Assert.Equal(HttpStatusCode.OK, on.StatusCode);
        Assert.True((await JsonOf(on)).GetProperty("gateway").GetProperty("enabled").GetBoolean());
        Assert.Equal(port, rig.Server.Port);
        using (var phone = rig.Mobile())
            Assert.Equal(HttpStatusCode.NoContent, (await phone.GetAsync("/health")).StatusCode);
        string token = await rig.PairAsync();
        using (var phone = rig.Mobile(bearer: token))
            Assert.Equal(HttpStatusCode.NotFound, (await phone.GetAsync("/desktop/snapshot")).StatusCode);

        var code = await JsonOf(await desktop.PostAsync("/desktop/pair-code", new StringContent("")));
        string issued = code.GetProperty("code").GetString()!;
        Assert.Equal($"sessiondeck://pair?host=192.0.2.10&port={port}&code={issued}", code.GetProperty("qrPayload").GetString());
        Assert.Equal($"http://192.0.2.10:{port}", code.GetProperty("lanBase").GetString());

        Assert.Equal(HttpStatusCode.OK, (await desktop.PatchAsync("/desktop/settings", Json(new { gateway = new { enabled = false } }))).StatusCode);
        Assert.Equal(0, rig.Server.Port);
        using (var gone = new HttpClient { Timeout = TimeSpan.FromSeconds(5) })
            await Assert.ThrowsAsync<HttpRequestException>(() => gone.GetAsync($"http://127.0.0.1:{port}/health"));

        Assert.Equal(WebSocketState.Open, ws.State);
        Assert.Equal(HttpStatusCode.OK, (await desktop.PatchAsync("/desktop/settings", Json(new { theme = "Light" }))).StatusCode);
        await FrameOf(ws, "settings", f => f.GetProperty("settings").GetProperty("theme").GetString() == "Light");
        Assert.Equal(1, rig.Server.DesktopSubscribers);
    }

    [Fact]
    public async Task Patching_the_desktop_layout_fields_saves_and_broadcasts_them_and_null_clears_the_chat_column_width()
    {
        var rig = NewRig();
        using var ws = await rig.EventsAsync();
        var first = new List<JsonElement>();
        for (int i = 0; i < 6; i++) first.Add(await NextFrame(ws));
        Assert.True(rig.State.DesktopOwned);
        var initial = first.Single(f => f.GetProperty("type").GetString() == "settings").GetProperty("settings");
        Assert.Equal(0, initial.GetProperty("sidebarWidth").GetDouble());
        Assert.Equal(1.0, initial.GetProperty("chatZoom").GetDouble());
        Assert.Equal(JsonValueKind.Null, initial.GetProperty("chatColumnWidth").ValueKind);

        using var desktop = rig.Desktop();
        var set = await desktop.PatchAsync("/desktop/settings", Json(new { sidebarWidth = 288.5, chatZoom = 1.15, chatColumnWidth = 1024 }));
        Assert.Equal(HttpStatusCode.OK, set.StatusCode);
        var body = await JsonOf(set);
        Assert.Equal((288.5, 1.15, 1024.0), (body.GetProperty("sidebarWidth").GetDouble(), body.GetProperty("chatZoom").GetDouble(), body.GetProperty("chatColumnWidth").GetDouble()));
        var frame = (await FrameOf(ws, "settings", f => f.GetProperty("settings").GetProperty("chatColumnWidth").ValueKind == JsonValueKind.Number)).GetProperty("settings");
        Assert.Equal((288.5, 1.15, 1024.0), (frame.GetProperty("sidebarWidth").GetDouble(), frame.GetProperty("chatZoom").GetDouble(), frame.GetProperty("chatColumnWidth").GetDouble()));
        var saved = Settings.Peek(rig.SettingsPath);
        Assert.Equal((288.5, 1.15, (double?)1024), (saved.SidebarWidth, saved.ChatZoom, saved.ChatColumnWidth));

        var reset = await desktop.PatchAsync("/desktop/settings", Json(new { chatColumnWidth = (double?)null }));
        Assert.Equal(HttpStatusCode.OK, reset.StatusCode);
        Assert.Equal(JsonValueKind.Null, (await JsonOf(reset)).GetProperty("chatColumnWidth").ValueKind);
        var cleared = (await FrameOf(ws, "settings", f => f.GetProperty("settings").GetProperty("chatColumnWidth").ValueKind == JsonValueKind.Null)).GetProperty("settings");
        Assert.Equal((288.5, 1.15), (cleared.GetProperty("sidebarWidth").GetDouble(), cleared.GetProperty("chatZoom").GetDouble()));
        saved = Settings.Peek(rig.SettingsPath);
        Assert.Null(saved.ChatColumnWidth);
        Assert.Equal((288.5, 1.15), (saved.SidebarWidth, saved.ChatZoom));

        Assert.Equal(HttpStatusCode.BadRequest, (await desktop.PatchAsync("/desktop/settings", Json(new { chatZoom = (double?)null }))).StatusCode);
        Assert.Equal(1.15, Settings.Peek(rig.SettingsPath).ChatZoom);
    }

    [Fact]
    public async Task Visibility_and_pull_request_routes_drive_the_board()
    {
        var rig = NewRig();
        using var desktop = rig.Desktop();
        Assert.Equal(HttpStatusCode.NoContent, (await desktop.PostAsync("/desktop/visibility", Json(new { visible = false, focused = false, hasPrPane = true }))).StatusCode);
        Assert.Equal(PrBoardService.IntervalsFor(visible: false), rig.Prs.CurrentIntervals);
        await WaitUntil(() => rig.PrFetches >= 1);
        Assert.Equal(HttpStatusCode.NoContent, (await desktop.PostAsync("/desktop/visibility", Json(new { visible = true, focused = true, activeHostId = "h1", hasPrPane = true }))).StatusCode);
        Assert.Equal(PrBoardService.IntervalsFor(visible: true), rig.Prs.CurrentIntervals);

        int before = rig.PrFetches;
        Assert.Equal(HttpStatusCode.Accepted, (await desktop.PostAsync("/desktop/prs/refresh", new StringContent(""))).StatusCode);
        await WaitUntil(() => rig.PrFetches > before);

        var section = await desktop.PostAsync("/desktop/prs/toggle-section", Json(new { name = "Draft" }));
        Assert.Equal(HttpStatusCode.OK, section.StatusCode);
        Assert.True((await JsonOf(section)).TryGetProperty("board", out _));
        Assert.Contains("Draft", rig.State.SettingsSnapshot().PrCollapsedSections);
        var series = await desktop.PostAsync("/desktop/prs/toggle-series", Json(new { key = "owner/repo:ship" }));
        Assert.Equal(HttpStatusCode.OK, series.StatusCode);
        Assert.Contains("owner/repo:ship", rig.State.SettingsSnapshot().PrExpandedSeries);
        Assert.Equal(HttpStatusCode.BadRequest, (await desktop.PostAsync("/desktop/prs/toggle-series", Json(new { }))).StatusCode);
    }

    [Fact]
    public async Task Sessions_start_end_and_are_removed_through_the_desktop_routes()
    {
        var rig = NewRig();
        Standard(rig);
        using var desktop = rig.Desktop();

        Assert.Equal(HttpStatusCode.BadRequest, (await desktop.PostAsync("/desktop/sessions", Json(new { cwd = rig.Dir }))).StatusCode);
        Assert.Equal(HttpStatusCode.BadRequest, (await desktop.PostAsync("/desktop/sessions", Json(new { provider = "vim", cwd = rig.Dir }))).StatusCode);
        var started = await desktop.PostAsync("/desktop/sessions", Json(new { provider = "Claude", cwd = rig.Dir, name = "fresh" }));
        Assert.Equal(HttpStatusCode.Created, started.StatusCode);
        var launched = await JsonOf(started);
        Assert.StartsWith("new", launched.GetProperty("hostId").GetString());
        Assert.StartsWith("NEWTOKEN", launched.GetProperty("token").GetString());
        Assert.Equal(rig.Dir, rig.State.SettingsSnapshot().RecentFolders.First());

        Assert.Equal(HttpStatusCode.NotFound, (await desktop.PostAsync("/desktop/sessions/nohost/end", new StringContent(""))).StatusCode);
        Assert.Equal(HttpStatusCode.NoContent, (await desktop.PostAsync("/desktop/sessions/h1/end", new StringContent(""))).StatusCode);
        Assert.Contains("forget-session:s1", rig.Calls);
        Assert.Contains("kill:h1", rig.Calls);

        Assert.Equal(HttpStatusCode.Conflict, (await desktop.DeleteAsync("/desktop/sessions/h1")).StatusCode);
        rig.HostsAlive = false;
        Assert.Equal(HttpStatusCode.NoContent, (await desktop.DeleteAsync("/desktop/sessions/h1")).StatusCode);
        Assert.Contains("forget-host:h1", rig.Calls);
        Assert.Equal(HttpStatusCode.NotFound, (await desktop.PostAsync("/desktop/sessions/nohost/restart", new StringContent(""))).StatusCode);
        Assert.Equal(HttpStatusCode.MethodNotAllowed, (await desktop.GetAsync("/desktop/sessions/h1/end")).StatusCode);
    }

    [Fact]
    public async Task Ending_an_exited_host_forgets_its_record_and_drops_it_from_the_list()
    {
        var rig = NewRig();
        var host = Host("h1", "s1");
        host.ExitCode = 1;
        rig.Live(new[] { host }, new[] { Info("s1", "deck one") });
        Assert.Contains(rig.State.DesktopSessions.Sessions, e => e.HostId == "h1");
        using var desktop = rig.Desktop();

        Assert.Equal(HttpStatusCode.NoContent, (await desktop.PostAsync("/desktop/sessions/h1/end", new StringContent(""))).StatusCode);
        Assert.Contains("forget-session:s1", rig.Calls);
        Assert.Contains("forget-host:h1", rig.Calls);
        Assert.DoesNotContain("kill:h1", rig.Calls);
        await WaitUntil(() => rig.State.DesktopSessions.Sessions.All(e => e.HostId != "h1"));
    }

    [Fact]
    public async Task Ending_a_live_host_rebuilds_the_list_once_the_host_has_exited()
    {
        var rig = NewRig();
        Standard(rig);
        var exited = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);
        int waits = 0;
        rig.ContextWait = _ => { Interlocked.Increment(ref waits); return exited.Task; };
        using var desktop = rig.Desktop();

        Assert.Equal(HttpStatusCode.NoContent, (await desktop.PostAsync("/desktop/sessions/h1/end", new StringContent(""))).StatusCode);
        Assert.Contains("kill:h1", rig.Calls);
        await WaitUntil(() => Volatile.Read(ref waits) == 1);
        Assert.Contains(rig.State.DesktopSessions.Sessions, e => e.HostId == "h1");

        rig.Exit("h1");
        rig.HostsAlive = false;
        exited.SetResult();
        await WaitUntil(() => rig.State.DesktopSessions.Sessions.All(e => e.HostId != "h1"));
        Assert.Equal(1, Volatile.Read(ref waits));
    }

    [Fact]
    public async Task The_desktop_listener_serves_swarm_mcp_and_device_revocation_with_the_admin_token()
    {
        var rig = NewRig();
        rig.Live(new[] { Host("a1", "44444444-4444-4444-4444-444444444444", provider: "Agy") }, new[] { Info("44444444-4444-4444-4444-444444444444", "agy one", provider: SessionProvider.Agy) });
        rig.Server.SwarmDisk = new AgyDisk(Path.Combine(rig.Dir, "brain"));
        rig.Server.McpPaths = new AgyMcpPaths(Path.Combine(rig.Dir, "mcp.json"), Path.Combine(rig.Dir, "plugins"), Path.Combine(rig.Dir, "appdata"));
        rig.Server.McpCommandExists = (_, _) => false;
        using var desktop = rig.Desktop();
        using var anon = rig.Desktop(token: null);

        var board = await desktop.GetAsync("/sessions/a1/swarm");
        Assert.Equal(HttpStatusCode.OK, board.StatusCode);
        Assert.False((await JsonOf(board)).GetProperty("exists").GetBoolean());
        Assert.Equal(HttpStatusCode.Unauthorized, (await anon.GetAsync("/sessions/a1/swarm")).StatusCode);

        var mcp = await desktop.GetAsync("/sessions/a1/mcp?probe=0");
        Assert.Equal(HttpStatusCode.OK, mcp.StatusCode);
        Assert.Equal(JsonValueKind.Object, (await JsonOf(mcp)).ValueKind);
        Assert.Equal(HttpStatusCode.Unauthorized, (await anon.GetAsync("/sessions/a1/mcp?probe=0")).StatusCode);

        string code = rig.Devices.IssuePairingCode(DateTime.UtcNow);
        var paired = rig.Devices.Redeem(code, "phone", DateTime.UtcNow)!.Value.Device;
        Assert.Equal(HttpStatusCode.Unauthorized, (await anon.DeleteAsync($"/devices/{paired.Id}")).StatusCode);
        Assert.Equal(HttpStatusCode.NoContent, (await desktop.DeleteAsync($"/devices/{paired.Id}")).StatusCode);
        Assert.Empty(rig.Devices.Devices);
        Assert.Equal(HttpStatusCode.NotFound, (await desktop.DeleteAsync($"/devices/{paired.Id}")).StatusCode);
    }

    [Fact]
    public async Task Paired_devices_are_listed_and_each_pairing_and_revocation_reaches_desktop_subscribers()
    {
        var rig = NewRig();
        Standard(rig);
        using var desktop = rig.Desktop();
        Assert.Equal(0, (await JsonOf(await desktop.GetAsync("/desktop/devices"))).GetProperty("devices").GetArrayLength());
        Assert.Equal(HttpStatusCode.MethodNotAllowed, (await desktop.PostAsync("/desktop/devices", new StringContent(""))).StatusCode);
        using (var anon = rig.Desktop(token: null))
            Assert.Equal(HttpStatusCode.Unauthorized, (await anon.GetAsync("/desktop/devices")).StatusCode);
        using (var phoneAdmin = rig.Mobile(adminToken: Admin))
            Assert.Equal(HttpStatusCode.NotFound, (await phoneAdmin.GetAsync("/desktop/devices")).StatusCode);

        using var ws = await rig.EventsAsync();
        var initial = new List<string>();
        for (int i = 0; i < 6; i++) initial.Add((await NextFrame(ws)).GetProperty("type").GetString()!);
        Assert.DoesNotContain("devices", initial);

        using (var phone = rig.Mobile())
            Assert.Equal(HttpStatusCode.Forbidden, (await phone.PostAsync("/pair", Json(new { code = "WRONGCODE", deviceName = "Intruder" }))).StatusCode);
        await rig.PairAsync();
        var paired = await FrameOf(ws, "devices");
        var device = paired.GetProperty("devices").EnumerateArray().Single();
        Assert.Equal("Test phone", device.GetProperty("name").GetString());
        Assert.True(device.TryGetProperty("pairedAtUtc", out _));
        Assert.True(device.TryGetProperty("lastSeenUtc", out _));
        Assert.False(device.TryGetProperty("tokenHash", out _));
        string id = device.GetProperty("id").GetString()!;

        var listed = (await JsonOf(await desktop.GetAsync("/desktop/devices"))).GetProperty("devices");
        Assert.Equal(id, listed.EnumerateArray().Single().GetProperty("id").GetString());

        Assert.Equal(HttpStatusCode.NoContent, (await desktop.DeleteAsync($"/devices/{id}")).StatusCode);
        Assert.Equal(0, (await FrameOf(ws, "devices")).GetProperty("devices").GetArrayLength());
        Assert.Equal(0, (await JsonOf(await desktop.GetAsync("/desktop/devices"))).GetProperty("devices").GetArrayLength());

        Assert.Equal(HttpStatusCode.NotFound, (await desktop.DeleteAsync($"/devices/{id}")).StatusCode);
        Assert.Equal(HttpStatusCode.OK, (await desktop.PatchAsync("/desktop/settings", Json(new { theme = "Light" }))).StatusCode);
        var seen = new List<string>();
        while (seen.LastOrDefault() != "settings") seen.Add((await NextFrame(ws)).GetProperty("type").GetString()!);
        Assert.DoesNotContain("devices", seen);
    }

    [Fact]
    public async Task A_second_restart_of_a_host_mid_restart_is_a_conflict()
    {
        var rig = NewRig();
        Standard(rig);
        var killing = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);
        var release = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);
        rig.KillWait = _ => { killing.TrySetResult(); return release.Task; };
        using var desktop = rig.Desktop();

        var first = desktop.PostAsync("/desktop/sessions/h1/restart", new StringContent(""));
        await killing.Task.WaitAsync(TimeSpan.FromSeconds(5));
        var second = await desktop.PostAsync("/desktop/sessions/h1/restart", new StringContent(""));
        Assert.Equal(HttpStatusCode.Conflict, second.StatusCode);
        Assert.Contains("already restarting", (await JsonOf(second)).GetProperty("error").GetString());

        release.SetResult();
        Assert.Equal(HttpStatusCode.OK, (await first).StatusCode);
        Assert.Single(rig.Spawned);
    }

    [Fact]
    public async Task Mcp_auth_starts_an_agy_terminal_only_for_an_agy_host()
    {
        var rig = NewRig();
        rig.Live(new[] { Host("agy1", "c1", provider: "Agy"), Host("cl1", "c2") }, Array.Empty<SessionInfo>());
        using var desktop = rig.Desktop();
        Assert.Equal(HttpStatusCode.NotFound, (await desktop.PostAsync("/desktop/sessions/mcp-auth", Json(new { hostId = "cl1" }))).StatusCode);
        Assert.Equal(HttpStatusCode.NotFound, (await desktop.PostAsync("/desktop/sessions/mcp-auth", Json(new { hostId = "missing" }))).StatusCode);
        var res = await desktop.PostAsync("/desktop/sessions/mcp-auth", Json(new { hostId = "agy1", server = "suno" }));
        Assert.Equal(HttpStatusCode.Created, res.StatusCode);
        var plan = rig.Spawned.Single();
        Assert.Equal("Agy", plan.Provider);
        Assert.Equal("/mcp", plan.Prompt);
    }

    [Fact]
    public async Task Links_profiles_and_the_firewall_go_through_the_action_service()
    {
        var rig = NewRig();
        using var desktop = rig.Desktop();
        var link = await JsonOf(await desktop.PostAsync("/desktop/open-link", Json(new { uri = "https://example.com/x" })));
        Assert.Equal("web", link.GetProperty("action").GetString());
        Assert.True(link.GetProperty("opened").GetBoolean());
        Assert.Equal(HttpStatusCode.BadRequest, (await desktop.PostAsync("/desktop/open-link", Json(new { }))).StatusCode);

        var profiles = await JsonOf(await desktop.GetAsync("/desktop/profiles"));
        Assert.False(profiles.GetProperty("hereticAvailable").GetBoolean());
        Assert.Equal(0, profiles.GetProperty("accounts").GetArrayLength());

        var firewall = await JsonOf(await desktop.PostAsync("/desktop/firewall", Json(new { port = 7421 })));
        Assert.True(firewall.GetProperty("ok").GetBoolean());
        Assert.Equal(2, rig.Launched.Count);
        Assert.Contains("runas", rig.Launched.Last().Verb);
    }

    // ---------------- phones through the daemon ----------------

    [Fact]
    public async Task Phones_keep_their_list_events_read_marks_and_relayed_chat_controls()
    {
        var rig = NewRig();
        await using var host = new FakeHost();
        host.Record.Kind = ChatStream.Kind;
        host.Record.SessionId = "s1";
        rig.Live(new[] { host.Record }, new[] { Info("s1", "phone chat") });
        string token = await rig.PairAsync();
        using var phone = rig.Mobile(bearer: token);

        var list = await phone.GetStringAsync("/sessions");
        Assert.Contains($"\"hostId\":\"{host.Record.Id}\"", list);
        Assert.DoesNotContain("FAKETOKEN", list);

        using var events = new ClientWebSocket();
        await events.ConnectAsync(new Uri($"ws://127.0.0.1:{rig.Server.Port}/events?token={token}"), CancellationToken.None).WaitAsync(TimeSpan.FromSeconds(10));
        var first = await NextFrame(events);
        Assert.Equal("sessions", first.GetProperty("type").GetString());
        Assert.Equal(1, rig.Server.Subscribers);
        Assert.Equal(0, rig.Server.DesktopSubscribers);

        bool marked = false;
        rig.Server.MarkRead = id => { marked = id == "s1"; return true; };
        Assert.Equal(HttpStatusCode.NoContent, (await phone.PostAsync("/read", Json(new { sessionId = "s1" }))).StatusCode);
        Assert.True(marked);

        rig.Live(new[] { host.Record }, new[] { Info("s1", "renamed chat") });
        var second = await FrameOf(events, "sessions", f => f.GetProperty("sessions")[0].GetProperty("name").GetString() == "renamed chat");
        Assert.Equal("renamed chat", second.GetProperty("sessions")[0].GetProperty("name").GetString());

        using var attach = new ClientWebSocket();
        await attach.ConnectAsync(new Uri($"ws://127.0.0.1:{rig.Server.Port}/sessions/{host.Record.Id}/attach?token={token}&after=0"), CancellationToken.None).WaitAsync(TimeSpan.FromSeconds(10));
        Assert.Equal("snapshot", (await NextFrame(attach)).GetProperty("type").GetString());
        string btw = "{\"type\":\"btw\",\"request\":\"b1\",\"question\":\"what changed?\"}";
        await attach.SendAsync(Encoding.UTF8.GetBytes("{\"type\":\"resize\",\"cols\":1,\"rows\":1}"), WebSocketMessageType.Text, true, CancellationToken.None);
        await attach.SendAsync(Encoding.UTF8.GetBytes(btw), WebSocketMessageType.Text, true, CancellationToken.None);
        await WaitUntil(() => !host.Received.IsEmpty);
        Assert.Equal(btw, host.Received.Single());
    }

    // ---------------- upkeep and shutdown ----------------

    [Fact]
    public void Upkeep_restarts_only_idle_resumable_hosts_with_no_subagent_running()
    {
        var rig = NewRig();
        var busyAgents = Info("s2", "agents");
        busyAgents.SubagentsActive = 1;
        rig.Live(
            new[] { Host("h1", "s1"), Host("h2", "s2"), Host("h3", "s3"), Host("sh1", "", provider: "Shell") },
            new[] { Info("s1", "idle"), busyAgents, Info("s3", "no transcript") });
        var seen = new List<string>();
        var candidates = rig.Context.UpkeepCandidates((_, id, _, _) => { seen.Add(id); return id != "s3"; });
        Assert.True(candidates.Single(c => c.HostId == "h1").CanRestart);
        Assert.False(candidates.Single(c => c.HostId == "h2").CanRestart);
        Assert.False(candidates.Single(c => c.HostId == "h3").CanRestart);
        Assert.DoesNotContain(candidates, c => c.HostId == "sh1");
        Assert.DoesNotContain("s2", seen);
    }

    [DllImport("user32.dll")]
    static extern IntPtr SendMessageW(IntPtr hwnd, uint msg, IntPtr wParam, IntPtr lParam);

    [Fact]
    public void The_hidden_window_freezes_the_registry_when_windows_asks_to_end_the_session()
    {
        int frozen = 0;
        using var freeze = new ShutdownFreeze(() => Interlocked.Increment(ref frozen));
        Assert.True(freeze.Start());
        Assert.NotEqual(IntPtr.Zero, freeze.Window);
        Assert.Equal(1, (long)SendMessageW(freeze.Window, 0x0011, IntPtr.Zero, IntPtr.Zero));
        Assert.Equal(1, frozen);
        SendMessageW(freeze.Window, 0x0016, IntPtr.Zero, IntPtr.Zero);
        Assert.Equal(1, frozen);
        SendMessageW(freeze.Window, 0x0016, (IntPtr)1, IntPtr.Zero);
        Assert.Equal(2, frozen);
    }

    [Fact]
    public async Task Mobile_side_writes_where_both_listeners_are_and_turns_phones_on_and_off()
    {
        var rig = NewRig(mobilePort: -1);
        var records = new List<(int Mobile, int Desktop)>();
        var relayAsked = new List<int>();
        var side = new MobileSide(rig.Server, rig.Dir, (_, port, _) => { relayAsked.Add(port); return null; }, (m, d) => records.Add((m, d)));

        var on = new Settings();
        on.Gateway.Enabled = true;
        on.Gateway.Port = FreePort();
        await side.ApplyAsync(on);
        Assert.True(rig.Server.RelayPort > 0);
        Assert.NotEqual(on.Gateway.Port, rig.Server.RelayPort);
        Assert.Equal((on.Gateway.Port, rig.Server.DesktopPort), records.Last());
        Assert.Equal(new[] { rig.Server.RelayPort }, relayAsked);

        var off = new Settings();
        off.Gateway.Enabled = false;
        await side.ApplyAsync(off);
        Assert.Equal(0, rig.Server.RelayPort);
        Assert.Equal((0, rig.Server.DesktopPort), records.Last());
        Assert.Single(relayAsked);
        Assert.Null(side.RelayStatus);
    }
}
