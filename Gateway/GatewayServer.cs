using System.Collections.Concurrent;
using System.IO;
using System.IO.Compression;
using System.Net;
using System.Net.Sockets;
using System.Net.WebSockets;
using System.Security.Cryptography;
using System.Text;
using System.Text.Json;
using System.Text.RegularExpressions;
using System.Threading.Channels;
using SessionDeck.Daemon;
using SessionDeck.Host;

namespace SessionDeck.Gateway;

/// <summary>
/// What a paired phone talks to: the session list, a live feed of it, a relayed terminal per host,
/// and the terminal page itself. Same plain TcpListener dialect as a host, so it needs no URL
/// reservation and no elevation. Every request carries a device token; a WebSocket from a web view
/// cannot send a header, so upgrades take the token in the query and must come from no origin (a
/// native client) or this gateway's own.
/// </summary>
internal sealed class GatewayServer : IAsyncDisposable
{
    const int MaxBody = 64 * 1024;
    const int MaxShareBody = 30 * 1024 * 1024;
    const int MaxStagedShares = 8;
    static readonly TimeSpan ShareTtl = TimeSpan.FromMinutes(15);
    const int RevokedClose = 4401;
    static readonly Regex SafeFile = new(@"^[A-Za-z0-9._-]+$", RegexOptions.Compiled);
    static readonly JsonSerializerOptions Json = new(JsonSerializerDefaults.Web);

    sealed record StagedShareFile(string Name, string MediaType, string Data);
    sealed record StagedShare(string Id, DateTime CreatedUtc, string Text, List<StagedShareFile> Files);
    sealed record StaticAsset(string ContentType, string ETag, byte[] Raw, byte[] Gzip);
    readonly object _sharesLock = new();
    readonly List<StagedShare> _shares = new();
    readonly ConcurrentDictionary<string, StaticAsset> _staticCache = new(StringComparer.Ordinal);

    const int MaxDesktopBody = 4 * 1024 * 1024;
    internal const int MaxMobileConnections = 64;
    internal const int MaxRelayConnections = 64;

    enum ListenerKind { Mobile, Relay, Desktop }

    readonly IPAddress _bind;
    readonly int _requestedPort;
    readonly int _requestedDesktopPort;
    readonly DeviceStore _devices;
    readonly Func<IReadOnlyList<CatalogEntry>> _catalog;
    readonly Func<string, HostRecord?> _hostById;
    readonly Func<string, Stream?> _embedded;
    readonly string _adminToken;
    volatile string _relayKey;
    readonly ConcurrentDictionary<Connection, byte> _connections = new();
    readonly object _desktopFrames = new();
    readonly object _desktopClaims = new();
    readonly SemaphoreSlim _mobileSwitch = new(1, 1);
    readonly SemaphoreSlim _mobileSlots = new(MaxMobileConnections, MaxMobileConnections);
    readonly SemaphoreSlim _relaySlots = new(MaxRelayConnections, MaxRelayConnections);

    /// <summary>The one device that is a key in the settings rather than a row in devices.json: the phone build that comes in through the relay.</summary>
    internal const string RelayDeviceId = "relay";
    static readonly PairedDevice RelayDevice = new(RelayDeviceId, "Relay", "", DateTime.UnixEpoch, DateTime.UnixEpoch);

    /// <summary>Starts a session for a phone and returns its host id; null when the request cannot be honoured. Set by the process.</summary>
    public Func<StartRequest, string?>? StartSession;
    /// <summary>A phone has a session in view; false when the id means nothing. Set by the process.</summary>
    public Func<string, bool>? MarkRead;
    /// <summary>A phone closed a session and ended it, by host id; false when there is no such host. Set by the process.</summary>
    public Func<string, bool>? EndSession;
    /// <summary>Folders a phone may start a session in.</summary>
    public Func<List<string>> Folders = () => new();
    /// <summary>The latest machine load sample, or null before the first.</summary>
    public Func<MachineLoad?> Machine = () => null;
    /// <summary>The page of this machine a phone may read (<see cref="PhonePage"/>), or null when none is named.</summary>
    public Func<PhonePage?> Page = () => null;
    /// <summary>All dashboards a phone may open (loopback pages relayed here plus direct HTTPS pages). When null, falls back to <see cref="Page"/>.</summary>
    public Func<IReadOnlyList<PhonePage>>? Pages;
    /// <summary>Where Antigravity keeps swarm folders and member transcripts (overridden in tests).</summary>
    public AgyDisk SwarmDisk { get; set; } = AgySwarmBoard.DefaultDisk();
    /// <summary>Where Antigravity keeps MCP configs, tool caches, and OAuth tokens (overridden in tests).</summary>
    public AgyMcpPaths McpPaths { get; set; } = AgyMcp.DefaultPaths();
    internal Func<string, CancellationToken, Task<McpProbeResult>>? McpProbe { get; set; }
    internal Func<string, string?, bool>? McpCommandExists { get; set; }
    static readonly System.Net.Http.HttpClient PageFetcher = PhonePage.Fetcher();
    readonly CancellationTokenSource _stop = new();
    TcpListener? _listener;
    Task? _accept;
    TcpListener? _relayListener;
    Task? _relayAccept;
    CancellationTokenSource? _mobileStop;
    TcpListener? _desktopListener;
    Task? _desktopAccept;

    sealed class Connection
    {
        public required string DeviceId;
        public required WebSocket Socket;
        public required CancellationTokenSource Cancel;
        public Channel<string>? Events;
        public bool Desktop;
        readonly object _closeGate = new();
        (WebSocketCloseStatus Status, string Reason)? _close;

        public void SetClose(WebSocketCloseStatus status, string reason)
        {
            lock (_closeGate) _close ??= (status, reason);
        }

        public (WebSocketCloseStatus Status, string Reason) CloseReasonOr(WebSocketCloseStatus defaultStatus, string defaultReason)
        {
            lock (_closeGate) return _close ?? (defaultStatus, defaultReason);
        }
    }

    /// <param name="port">The phone listener on <paramref name="bind"/>; below 0 starts none (it can be started later with <see cref="SetMobileListenerAsync"/>).</param>
    /// <param name="desktopPort">The desktop admin listener, always on loopback; below 0 starts none.</param>
    public GatewayServer(IPAddress bind, int port, DeviceStore devices, Func<IReadOnlyList<CatalogEntry>> catalog,
                         Func<string, HostRecord?> hostById, Func<string, Stream?> embedded, string adminToken, string relayKey = "", int desktopPort = -1)
    {
        _bind = bind;
        _requestedPort = port;
        _requestedDesktopPort = desktopPort;
        _devices = devices;
        _catalog = catalog;
        _hostById = hostById;
        _embedded = embedded;
        _adminToken = adminToken;
        _relayKey = relayKey.Trim();
    }

    /// <summary>The phone listener's port; 0 while it is off.</summary>
    public int Port { get; private set; }
    /// <summary>The loopback-only relay listener's port; 0 while the phone side is off.</summary>
    public int RelayPort { get; private set; }
    /// <summary>The loopback desktop listener's port; 0 when there is none.</summary>
    public int DesktopPort { get; private set; }
    internal int AvailableMobileSlots => _mobileSlots.CurrentCount;
    public int Subscribers => _connections.Keys.Count(c => c.Events != null && !c.Desktop);
    public int DesktopSubscribers => _connections.Keys.Count(c => c.Events != null && c.Desktop);
    /// <summary>What the desktop listener serves under <c>/desktop/</c>; null serves nothing there.</summary>
    internal IDesktopApi? Desktop { get; set; }
    public event Action? QuitRequested;
    public event Action? SubscriberConnected;

    public Task StartAsync()
    {
        if (_requestedPort >= 0) StartMobile(_requestedPort);
        if (_requestedDesktopPort >= 0)
        {
            var desktop = new TcpListener(IPAddress.Loopback, _requestedDesktopPort);
            desktop.Start();
            _desktopListener = desktop;
            DesktopPort = ((IPEndPoint)desktop.LocalEndpoint).Port;
            _desktopAccept = Task.Run(() => AcceptLoop(desktop, ListenerKind.Desktop, _stop.Token));
        }
        return Task.CompletedTask;
    }

    void StartMobile(int port)
    {
        var relay = new TcpListener(IPAddress.Loopback, 0);
        relay.Start();
        TcpListener listener;
        try
        {
            listener = new TcpListener(_bind, port);
            listener.Start();
        }
        catch
        {
            try { relay.Stop(); } catch { }
            throw;
        }
        var stop = new CancellationTokenSource();
        _listener = listener;
        _relayListener = relay;
        _mobileStop = stop;
        Port = ((IPEndPoint)listener.LocalEndpoint).Port;
        RelayPort = ((IPEndPoint)relay.LocalEndpoint).Port;
        _accept = Task.Run(() => AcceptLoop(listener, ListenerKind.Mobile, stop.Token));
        _relayAccept = Task.Run(() => AcceptLoop(relay, ListenerKind.Relay, stop.Token));
    }

    async Task StopMobileAsync()
    {
        var listener = _listener;
        var relay = _relayListener;
        var stop = _mobileStop;
        var accept = _accept;
        var relayAccept = _relayAccept;
        _listener = null;
        _relayListener = null;
        _mobileStop = null;
        _accept = null;
        _relayAccept = null;
        Port = 0;
        RelayPort = 0;
        foreach (var c in _connections.Keys.Where(c => !c.Desktop))
        {
            c.SetClose(WebSocketCloseStatus.EndpointUnavailable, "gateway moving");
            try { c.Cancel.Cancel(); } catch (ObjectDisposedException) { }
        }
        stop?.Cancel();
        try { listener?.Stop(); } catch { }
        try { relay?.Stop(); } catch { }
        if (accept != null) { try { await accept; } catch { } }
        if (relayAccept != null) { try { await relayAccept; } catch { } }
    }

    /// <summary>
    /// Turn the phone listener on, off, or onto another port, with the relay key it should accept. Phones connected to
    /// the old listener are cut and reconnect; the desktop listener and its sockets are untouched.
    /// </summary>
    public async Task SetMobileListenerAsync(bool enabled, int port, string relayKey)
    {
        await _mobileSwitch.WaitAsync();
        try
        {
            await StopMobileAsync();
            _relayKey = (relayKey ?? "").Trim();
            if (enabled && !_stop.IsCancellationRequested) StartMobile(port);
        }
        finally { _mobileSwitch.Release(); }
    }

    /// <summary>Tell every listening phone the list now.</summary>
    public void CatalogChanged()
    {
        string frame = EventsFrame();
        foreach (var c in _connections.Keys)
            if (!c.Desktop) c.Events?.Writer.TryWrite(frame);
    }

    // ---------------- desktop events ----------------

    /// <summary>Each frame is built under one lock with the initial frames of a socket that connects, so a socket never ends on an older state than it was sent.</summary>
    void BroadcastDesktop(Func<string> frame)
    {
        lock (_desktopFrames)
        {
            var targets = _connections.Keys.Where(c => c.Desktop && c.Events != null).ToList();
            if (targets.Count == 0) return;
            string text = frame();
            foreach (var c in targets) c.Events!.Writer.TryWrite(text);
        }
    }

    public void DesktopSessionsChanged() { if (Desktop is { } d) BroadcastDesktop(d.SessionsFrame); }
    public void SettingsChanged() { if (Desktop is { } d) BroadcastDesktop(d.SettingsFrame); }
    public void DevicesChanged() { if (Desktop is { } d) BroadcastDesktop(d.DevicesFrame); }
    public void UsageChanged(UsageSnapshot usage) => BroadcastDesktop(() => DesktopFrames.Usage(usage));
    public void PrBoardChanged(PrBoardUpdate update) => BroadcastDesktop(() => DesktopFrames.Prs(update));
    public void MachineChanged() => BroadcastDesktop(() => DesktopFrames.Machine(Machine()));
    public void RelayChanged(RelayStatus? status) => BroadcastDesktop(() => DesktopFrames.Relay(status));
    public void HostReplaced(string oldHostId, string newHostId, DesktopSessionEntry? host) =>
        BroadcastDesktop(() => DesktopFrames.HostReplaced(oldHostId, newHostId, host));

    /// <summary>Forget a device and cut every socket it holds, so a revoked phone cannot keep typing.</summary>
    public bool Revoke(string deviceId)
    {
        if (deviceId == RelayDeviceId) return false;
        bool removed = _devices.Revoke(deviceId);
        foreach (var c in _connections.Keys.Where(c => c.DeviceId == deviceId))
        {
            c.SetClose((WebSocketCloseStatus)RevokedClose, "revoked");
            try { c.Cancel.Cancel(); } catch (ObjectDisposedException) { }
        }
        if (removed) DevicesChanged();
        return removed;
    }

    string EventsFrame() => JsonSerializer.Serialize(new { type = "sessions", sessions = _catalog(), machine = Machine() }, Json);

    SemaphoreSlim? SlotsFor(ListenerKind kind) => kind switch
    {
        ListenerKind.Mobile => _mobileSlots,
        ListenerKind.Relay => _relaySlots,
        _ => null,
    };

    async Task AcceptLoop(TcpListener listener, ListenerKind kind, CancellationToken ct)
    {
        var slots = SlotsFor(kind);
        while (!ct.IsCancellationRequested)
        {
            TcpClient tcp;
            try { tcp = await listener.AcceptTcpClientAsync(ct); }
            catch { break; }
            if (slots != null && !slots.Wait(0))
            {
                try { tcp.Close(); } catch { }
                continue;
            }
            _ = Task.Run(() => Serve(tcp, kind, ct));
        }
    }

    async Task Serve(TcpClient tcp, ListenerKind kind, CancellationToken listenerCt)
    {
        var slots = SlotsFor(kind);
        try
        {
            using var _ = tcp;
            tcp.NoDelay = true;
            var stream = tcp.GetStream();
            var r = await MiniHttp.ReadRequest(stream, listenerCt);
            if (r == null) return;
            if (kind == ListenerKind.Desktop) await RouteDesktop(stream, r, tcp.Client.RemoteEndPoint, listenerCt);
            else await RouteMobile(stream, r, tcp.Client.RemoteEndPoint, kind == ListenerKind.Relay, listenerCt);
        }
        catch (Exception ex) when (ex is IOException or SocketException or WebSocketException or OperationCanceledException or ObjectDisposedException) { }
        catch (Exception ex) { App.LogError(ex); }
        finally
        {
            slots?.Release();
        }
    }

    internal static bool IsDesktopPath(string path) =>
        path.Equals("/desktop", StringComparison.OrdinalIgnoreCase) || path.StartsWith("/desktop/", StringComparison.OrdinalIgnoreCase);

    /// <summary>The phone side never reaches a desktop route, whatever it presents.</summary>
    async Task RouteMobile(NetworkStream s, MiniHttp.Request r, EndPoint? remote, bool fromRelay, CancellationToken listenerCt)
    {
        if (IsDesktopPath(r.Path)) { await MiniHttp.WriteStatus(s, 404, "Not Found", "", listenerCt); return; }
        await Route(s, r, remote, fromRelay, listenerCt);
    }

    /// <summary>
    /// Loopback peers with the admin token only: the token in the header, or for a WebSocket upgrade in the query, since
    /// a client library may not set headers on one. A native client sends no Origin; a page in a browser does, and is refused.
    /// </summary>
    async Task RouteDesktop(NetworkStream s, MiniHttp.Request r, EndPoint? remote, CancellationToken listenerCt)
    {
        if (!RemoteIsLoopback(remote) || Forwarded(r)) { await MiniHttp.WriteStatus(s, 403, "Forbidden", "", listenerCt); return; }
        if (r.Method == "GET" && r.Path == "/health") { await MiniHttp.WriteStatus(s, 204, "No Content", "", listenerCt); return; }
        bool admin = IsAdmin(r) || (r.IsWebSocketUpgrade && TokenMatches(r.Query.GetValueOrDefault("adminToken") ?? "", _adminToken));
        if (!admin) { await MiniHttp.WriteStatus(s, 401, "Unauthorized", "", listenerCt); return; }
        if (r.IsWebSocketUpgrade)
        {
            if (r.Header("Origin").Length > 0) { await MiniHttp.WriteStatus(s, 403, "Forbidden", "", listenerCt); return; }
            if (r.Path == "/desktop/events" && Desktop is { } events) { await DesktopEvents(s, r, events, listenerCt); return; }
            await MiniHttp.WriteStatus(s, 404, "Not Found", "", listenerCt);
            return;
        }
        if (IsDesktopPath(r.Path))
        {
            if (Desktop is not { } api) { await MiniHttp.WriteStatus(s, 404, "Not Found", "", listenerCt); return; }
            var body = await MiniHttp.ReadBody(s, r, MaxDesktopBody, listenerCt);
            var answer = await api.HandleAsync(r.Method, r.Path, body);
            if (answer.Json == null) await MiniHttp.WriteStatus(s, answer.Status, Reason(answer.Status), "", listenerCt);
            else await MiniHttp.WriteJson(s, answer.Status, Reason(answer.Status), answer.Json, listenerCt);
            return;
        }
        await Route(s, r, remote, fromRelay: false, listenerCt);
    }

    static string Reason(int status) => status switch
    {
        200 => "OK",
        201 => "Created",
        202 => "Accepted",
        204 => "No Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        _ => "Error",
    };

    /// <summary>Desktop event sockets whose handshake completed and that have not closed. Read and written under <see cref="_desktopClaims"/>.</summary>
    int _desktopClaimants;

    internal int DesktopClaimants { get { lock (_desktopClaims) return _desktopClaimants; } }

    /// <summary>
    /// The first desktop socket claims the files and the last one to close releases them. Ownership changes raise the
    /// state service's events, which reach <see cref="BroadcastDesktop"/>, so this lock is taken first and never while
    /// holding another.
    /// </summary>
    async Task DesktopEvents(NetworkStream s, MiniHttp.Request r, IDesktopApi api, CancellationToken listenerCt)
    {
        await MiniHttp.WriteUpgrade(s, r.WebSocketKey, listenerCt);
        using var ws = WebSocket.CreateFromStream(s, new WebSocketCreationOptions { IsServer = true, KeepAliveInterval = TimeSpan.FromSeconds(30) });
        var conn = new Connection { DeviceId = "", Socket = ws, Cancel = new CancellationTokenSource(), Events = Channel.CreateUnbounded<string>(), Desktop = true };
        using var stopCloseReg = _stop.Token.Register(() => conn.SetClose(WebSocketCloseStatus.EndpointUnavailable, "gateway stopping"));
        lock (_desktopClaims)
        {
            try { api.Claim(); }
            catch
            {
                if (_desktopClaimants == 0) api.Release();
                throw;
            }
            _desktopClaimants++;
        }
        try
        {
            lock (_desktopFrames)
            {
                _connections[conn] = 0;
                foreach (var frame in api.InitialFrames()) conn.Events.Writer.TryWrite(frame);
            }
            await Pump(ws, conn);
        }
        finally
        {
            _connections.TryRemove(conn, out _);
            lock (_desktopClaims)
                if (--_desktopClaimants == 0) api.Release();
        }
    }

    /// <summary>Send what is queued for the socket until either side closes; what the client sends is read and dropped.</summary>
    async Task Pump(WebSocket ws, Connection conn)
    {
        using var linked = CancellationTokenSource.CreateLinkedTokenSource(conn.Cancel.Token, _stop.Token);
        var cancelTcs = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);
        using var cancelReg = linked.Token.Register(() => cancelTcs.TrySetResult());
        var send = Task.Run(async () =>
        {
            try
            {
                await foreach (var frame in conn.Events!.Reader.ReadAllAsync(linked.Token))
                {
                    if (linked.IsCancellationRequested) break;
                    using var writeTimeout = new CancellationTokenSource(MiniHttp.WriteTimeout);
                    await ws.SendAsync(Encoding.UTF8.GetBytes(frame), WebSocketMessageType.Text, true, writeTimeout.Token);
                }
            }
            catch (OperationCanceledException) { }
            catch (WebSocketException) { }
            catch (IOException) { }
            catch (ObjectDisposedException) { }
            var fallback = _stop.IsCancellationRequested
                ? (WebSocketCloseStatus.EndpointUnavailable, "gateway stopping")
                : (WebSocketCloseStatus.NormalClosure, "bye");
            var (status, reason) = conn.CloseReasonOr(fallback.Item1, fallback.Item2);
            await CloseAsync(ws, status, reason);
        });
        var receive = Task.Run(async () =>
        {
            var buf = new byte[1024];
            try
            {
                while (ws.State == WebSocketState.Open)
                {
                    var res = await ws.ReceiveAsync(buf, CancellationToken.None);
                    if (res.MessageType == WebSocketMessageType.Close) break;
                }
            }
            catch (OperationCanceledException) { }
            catch (WebSocketException) { }
            catch (IOException) { }
            catch (ObjectDisposedException) { }
            linked.Cancel();
        });
        await Task.WhenAny(send, cancelTcs.Task);
        if (!send.IsCompleted && await Task.WhenAny(send, Task.Delay(TimeSpan.FromSeconds(2))) != send)
        {
            try { ws.Abort(); } catch { }
        }
        await send;
        if (!receive.IsCompleted && await Task.WhenAny(receive, Task.Delay(TimeSpan.FromSeconds(2))) != receive)
        {
            try { ws.Abort(); } catch { }
        }
        await receive;
    }

    async Task Route(NetworkStream s, MiniHttp.Request r, EndPoint? remote, bool fromRelay, CancellationToken listenerCt)
    {
        var now = DateTime.UtcNow;
        bool isForwarded = fromRelay || Forwarded(r);
        bool isLoopback = RemoteIsLoopback(remote);
        if (r.Method == "GET" && r.Path == "/health") { await MiniHttp.WriteStatus(s, 204, "No Content", "", listenerCt); return; }
        if (r.Method == "GET" && r.Path == "/identity") { await MiniHttp.WriteStatus(s, 404, "Not Found", "", listenerCt); return; }
        // Through the relay or any proxy there is no pairing code to guess and no admin: those belong to the LAN/loopback.
        if (isForwarded && (r.Path == "/pair" || r.Path.StartsWith("/admin/"))) { await MiniHttp.WriteStatus(s, 404, "Not Found", "", listenerCt); return; }
        switch (r.Method, r.Path)
        {
            case ("POST", "/pair"): await Pair(s, r, now, listenerCt); return;
            case ("POST", "/admin/pair-code"):
                if (!isLoopback) { await MiniHttp.WriteStatus(s, 403, "Forbidden", "", listenerCt); return; }
                if (!IsAdmin(r)) { await MiniHttp.WriteStatus(s, 401, "Unauthorized", "", listenerCt); return; }
                string code = _devices.IssuePairingCode(now);
                await MiniHttp.WriteJson(s, 200, "OK", JsonSerializer.Serialize(new { code, expiresAtUtc = _devices.CodeExpiresUtc }, Json), listenerCt);
                return;
            case ("POST", "/admin/quit"):
                if (!isLoopback) { await MiniHttp.WriteStatus(s, 403, "Forbidden", "", listenerCt); return; }
                if (!IsAdmin(r)) { await MiniHttp.WriteStatus(s, 401, "Unauthorized", "", listenerCt); return; }
                await MiniHttp.WriteStatus(s, 204, "No Content", "", listenerCt);
                QuitRequested?.Invoke();
                return;
        }

        if (r.Method == "GET" && r.Path.StartsWith("/mobile/")) { await Static(s, r, r.Path["/mobile/".Length..], listenerCt); return; }

        string? presented = BearerToken(r);
        string? presentedRelayKey = null;
        PairedDevice? device;
        if (fromRelay && KeyMatches(presented ?? "", _relayKey))
        {
            device = RelayDevice;
            presentedRelayKey = presented?.Trim();
        }
        else
        {
            device = _devices.Authenticate(presented, now);
        }
        bool admin = !isForwarded && isLoopback && IsAdmin(r);
        if (r.IsWebSocketUpgrade)
        {
            if (device == null) { await MiniHttp.WriteStatus(s, 401, "Unauthorized", "", listenerCt); return; }
            if (!OriginAllowed(r, fromRelay)) { await MiniHttp.WriteStatus(s, 403, "Forbidden", "", listenerCt); return; }
            if (r.Path == "/events") { await Events(s, r, device, presentedRelayKey, listenerCt); return; }
            var attach = Regex.Match(r.Path, @"^/sessions/([A-Za-z0-9]+)/attach$");
            if (attach.Success) { await Attach(s, r, device, presentedRelayKey, attach.Groups[1].Value, listenerCt); return; }
            await MiniHttp.WriteStatus(s, 404, "Not Found", "", listenerCt);
            return;
        }

        if (device == null && !admin) { await MiniHttp.WriteStatus(s, 401, "Unauthorized", "", listenerCt); return; }
        switch (r.Method, r.Path)
        {
            case ("GET", "/sessions"):
                await MiniHttp.WriteJson(s, 200, "OK", SessionCatalog.ToJson(_catalog()), listenerCt);
                return;
            case ("GET", "/meta"):
                await MiniHttp.WriteJson(s, 200, "OK", MetaJson(isForwarded, includeDirectTokens: fromRelay || (isLoopback && !isForwarded)), listenerCt);
                return;
            case ("POST", "/sessions"):
                await Start(s, r, listenerCt);
                return;
            case ("POST", "/read"):
                await Read(s, r, listenerCt);
                return;
            case ("POST", "/share"):
                await StageShare(s, r, listenerCt);
                return;
            case ("GET", "/share/latest"):
                await TakeShare(s, null, listenerCt);
                return;
            case ("GET", "/devices"):
                await MiniHttp.WriteJson(s, 200, "OK", JsonSerializer.Serialize(_devices.Devices.Select(d => new { d.Id, d.Name, d.PairedAtUtc, d.LastSeenUtc }), Json), listenerCt);
                return;
        }
        if (r.Path == "/page" || r.Path.StartsWith("/page/", StringComparison.Ordinal))
        {
            // Read only: whatever the page itself can change is not reachable from a phone.
            if (r.Method != "GET") { await MiniHttp.WriteStatus(s, 405, "Method Not Allowed", "", listenerCt); return; }
            if (ConfiguredPages().FirstOrDefault(p => !p.IsDirect) is not { } page) { await MiniHttp.WriteStatus(s, 404, "Not Found", "", listenerCt); return; }
            var answer = await page.Read(r.Path, PageFetcher, listenerCt);
            await MiniHttp.WriteBody(s, answer.Status, answer.Status == 200 ? "OK" : answer.Status == 404 ? "Not Found" : "Bad Gateway", answer.ContentType, answer.Body, "", listenerCt);
            return;
        }
        var pagesRoute = Regex.Match(r.Path, @"^/pages/([a-z0-9-]+)(?:/.*)?$");
        if (pagesRoute.Success)
        {
            if (r.Method != "GET") { await MiniHttp.WriteStatus(s, 405, "Method Not Allowed", "", listenerCt); return; }
            string pageId = pagesRoute.Groups[1].Value;
            if (ConfiguredPages().FirstOrDefault(p => !p.IsDirect && string.Equals(p.Id, pageId, StringComparison.Ordinal)) is not { } page)
            {
                await MiniHttp.WriteStatus(s, 404, "Not Found", "", listenerCt);
                return;
            }
            var answer = await page.Read(r.Path, PageFetcher, listenerCt);
            await MiniHttp.WriteBody(s, answer.Status, answer.Status == 200 ? "OK" : answer.Status == 404 ? "Not Found" : "Bad Gateway", answer.ContentType, answer.Body, "", listenerCt);
            return;
        }
        var swarm = Regex.Match(r.Path, @"^/sessions/([A-Za-z0-9]+)/swarm(?:/(member))?$");
        if (swarm.Success)
        {
            if (r.Method != "GET") { await MiniHttp.WriteStatus(s, 405, "Method Not Allowed", "", listenerCt); return; }
            var host = _hostById(swarm.Groups[1].Value);
            if (host == null || !string.Equals(host.Provider, "Agy", StringComparison.OrdinalIgnoreCase))
            {
                await MiniHttp.WriteStatus(s, 404, "Not Found", "", listenerCt);
                return;
            }
            string? etag = r.Query.GetValueOrDefault("etag");
            if (swarm.Groups[2].Value == "member")
            {
                string member = r.Query.GetValueOrDefault("conversation") ?? "";
                string? json = await Task.Run(() => AgySwarmBoard.ReadMember(SwarmDisk, host.SessionId, member, etag));
                if (json == null) { await MiniHttp.WriteStatus(s, 404, "Not Found", "", listenerCt); return; }
                await MiniHttp.WriteJson(s, 200, "OK", json, listenerCt);
                return;
            }
            string board = await Task.Run(() => AgySwarmBoard.ReadBoard(SwarmDisk, host.SessionId, etag));
            await MiniHttp.WriteJson(s, 200, "OK", board, listenerCt);
            return;
        }
        var mcp = Regex.Match(r.Path, @"^/sessions/([A-Za-z0-9]+)/mcp$");
        if (mcp.Success)
        {
            if (r.Method is not ("GET" or "POST")) { await MiniHttp.WriteStatus(s, 405, "Method Not Allowed", "", listenerCt); return; }
            var host = _hostById(mcp.Groups[1].Value);
            if (host == null || !string.Equals(host.Provider, "Agy", StringComparison.OrdinalIgnoreCase))
            {
                await MiniHttp.WriteStatus(s, 404, "Not Found", "", listenerCt);
                return;
            }
            bool doProbe = !string.Equals(r.Query.GetValueOrDefault("probe"), "0", StringComparison.Ordinal);
            if (r.Method == "POST")
            {
                string body = Encoding.UTF8.GetString(await MiniHttp.ReadBody(s, r, MaxBody, listenerCt));
                var (ok, error, _) = await Task.Run(() => AgyMcp.Mutate(McpPaths, host.Cwd, body));
                if (!ok)
                {
                    await MiniHttp.WriteJson(s, 400, "Bad Request", JsonSerializer.Serialize(new { error }, Json), listenerCt);
                    return;
                }
            }
            string snap = await AgyMcp.ReadSnapshotAsync(McpPaths, host.Cwd, doProbe, McpProbe, McpCommandExists, listenerCt);
            await MiniHttp.WriteJson(s, 200, "OK", snap, listenerCt);
            return;
        }
        var end = Regex.Match(r.Path, @"^/sessions/([A-Za-z0-9]+)/end$");
        if (r.Method == "POST" && end.Success)
        {
            if (EndSession == null) { await MiniHttp.WriteStatus(s, 501, "Not Implemented", "", listenerCt); return; }
            bool ended = EndSession(end.Groups[1].Value);
            await MiniHttp.WriteStatus(s, ended ? 204 : 404, ended ? "No Content" : "Not Found", "", listenerCt);
            return;
        }
        var shareById = Regex.Match(r.Path, @"^/share/([A-Za-z0-9-]+)$");
        if (r.Method == "GET" && shareById.Success)
        {
            await TakeShare(s, shareById.Groups[1].Value, listenerCt);
            return;
        }
        var del = Regex.Match(r.Path, @"^/devices/([A-Za-z0-9]+)$");
        if (r.Method == "DELETE" && del.Success)
        {
            bool revoked = Revoke(del.Groups[1].Value);
            await MiniHttp.WriteStatus(s, revoked ? 204 : 404, revoked ? "No Content" : "Not Found", "", listenerCt);
            return;
        }
        await MiniHttp.WriteStatus(s, 404, "Not Found", "", listenerCt);
    }

    internal string MetaJson(bool isForwarded, bool includeDirectTokens)
    {
        var pages = ConfiguredPages();
        var legacyPage = pages.FirstOrDefault(p => !p.IsDirect);
        return JsonSerializer.Serialize(new
        {
            folders = Folders(),
            providers = SessionStarter.Providers,
            machine = Machine(),
            lan = isForwarded ? null : LanBase(),
            page = legacyPage is { } named ? new { name = named.Name } : null,
            pages = pages.Count > 0 ? pages.Select(p => new
            {
                id = p.Id,
                name = p.Name,
                icon = p.Icon,
                url = p.IsDirect ? p.Page.ToString() : null,
                authPath = includeDirectTokens ? p.AuthPath : null,
                token = includeDirectTokens ? p.AuthToken : null,
            }).ToArray() : null,
        }, Json);
    }

    async Task Start(NetworkStream s, MiniHttp.Request r, CancellationToken listenerCt)
    {
        if (StartSession == null) { await MiniHttp.WriteJson(s, 501, "Not Implemented", "{\"error\":\"starting sessions is off\"}", listenerCt); return; }
        var body = await MiniHttp.ReadBody(s, r, MaxBody, listenerCt);
        StartRequest? request = null;
        try { request = JsonSerializer.Deserialize<StartRequest>(body, Json); } catch (JsonException) { }
        if (request == null || string.IsNullOrWhiteSpace(request.Provider)) { await MiniHttp.WriteJson(s, 400, "Bad Request", "{\"error\":\"provider and cwd are required\"}", listenerCt); return; }
        string? hostId = StartSession(request);
        if (hostId == null) { await MiniHttp.WriteJson(s, 400, "Bad Request", "{\"error\":\"unknown provider or folder\"}", listenerCt); return; }
        await MiniHttp.WriteJson(s, 201, "Created", JsonSerializer.Serialize(new { hostId }, Json), listenerCt);
    }

    /// <summary><c>POST /read {"sessionId": "..."}</c>: the phone opened that session, so it is read on every screen.</summary>
    async Task Read(NetworkStream s, MiniHttp.Request r, CancellationToken listenerCt)
    {
        if (MarkRead == null) { await MiniHttp.WriteStatus(s, 501, "Not Implemented", "", listenerCt); return; }
        var body = await MiniHttp.ReadBody(s, r, MaxBody, listenerCt);
        string sessionId = "";
        try
        {
            using var doc = JsonDocument.Parse(body);
            if (doc.RootElement.ValueKind == JsonValueKind.Object && doc.RootElement.TryGetProperty("sessionId", out var id) && id.ValueKind == JsonValueKind.String)
                sessionId = id.GetString() ?? "";
        }
        catch (JsonException) { }
        if (sessionId.Length == 0 || sessionId.Length > 128) { await MiniHttp.WriteStatus(s, 400, "Bad Request", "", listenerCt); return; }
        MarkRead(sessionId);
        await MiniHttp.WriteStatus(s, 204, "No Content", "", listenerCt);
    }

    /// <summary><c>POST /share</c>: stages shared files/text from an iOS Share Extension so the main app can attach them to the most recent chat.</summary>
    async Task StageShare(NetworkStream s, MiniHttp.Request r, CancellationToken listenerCt)
    {
        if (long.TryParse(r.Header("Content-Length"), out var contentLen) && contentLen > MaxShareBody)
        {
            await MiniHttp.WriteJson(s, 413, "Payload Too Large", "{\"error\":\"share payload too large\"}", listenerCt);
            return;
        }
        var body = await MiniHttp.ReadBody(s, r, MaxShareBody, listenerCt);
        string text = "";
        var files = new List<StagedShareFile>();
        try
        {
            using var doc = JsonDocument.Parse(body);
            if (doc.RootElement.ValueKind != JsonValueKind.Object) { await MiniHttp.WriteStatus(s, 400, "Bad Request", "", listenerCt); return; }
            if (doc.RootElement.TryGetProperty("text", out var t) && t.ValueKind == JsonValueKind.String) text = (t.GetString() ?? "").Trim();
            if (doc.RootElement.TryGetProperty("files", out var list) && list.ValueKind == JsonValueKind.Array)
                foreach (var item in list.EnumerateArray())
                {
                    if (item.ValueKind != JsonValueKind.Object) continue;
                    string name = item.TryGetProperty("name", out var n) && n.ValueKind == JsonValueKind.String ? (n.GetString() ?? "").Trim() : "";
                    string mediaType = item.TryGetProperty("mediaType", out var m) && m.ValueKind == JsonValueKind.String ? (m.GetString() ?? "").Trim() : "";
                    string data = item.TryGetProperty("data", out var d) && d.ValueKind == JsonValueKind.String ? d.GetString() ?? "" : "";
                    if (mediaType.Length > 0 && data.Length > 0) files.Add(new StagedShareFile(name, mediaType, data));
                }
        }
        catch (JsonException) { await MiniHttp.WriteStatus(s, 400, "Bad Request", "", listenerCt); return; }

        if (text.Length == 0 && files.Count == 0)
        {
            await MiniHttp.WriteJson(s, 400, "Bad Request", "{\"error\":\"nothing to share\"}", listenerCt);
            return;
        }

        string id = Guid.NewGuid().ToString("N");
        var now = DateTime.UtcNow;
        lock (_sharesLock)
        {
            _shares.RemoveAll(x => now - x.CreatedUtc > ShareTtl);
            while (_shares.Count >= MaxStagedShares) _shares.RemoveAt(0);
            _shares.Add(new StagedShare(id, now, text, files));
        }
        await MiniHttp.WriteJson(s, 201, "Created", JsonSerializer.Serialize(new { id }, Json), listenerCt);
    }

    async Task TakeShare(NetworkStream s, string? id, CancellationToken listenerCt)
    {
        StagedShare? found = null;
        var now = DateTime.UtcNow;
        lock (_sharesLock)
        {
            _shares.RemoveAll(x => now - x.CreatedUtc > ShareTtl);
            int idx = id == null
                ? _shares.Count - 1
                : _shares.FindIndex(x => string.Equals(x.Id, id, StringComparison.OrdinalIgnoreCase));
            if (idx >= 0)
            {
                found = _shares[idx];
                _shares.RemoveAt(idx);
            }
        }
        if (found == null)
        {
            await MiniHttp.WriteStatus(s, id == null ? 204 : 404, id == null ? "No Content" : "Not Found", "", listenerCt);
            return;
        }
        await MiniHttp.WriteJson(s, 200, "OK", JsonSerializer.Serialize(new
        {
            id = found.Id,
            text = found.Text,
            files = found.Files.Select(f => new { name = f.Name, mediaType = f.MediaType, data = f.Data }).ToArray(),
        }, Json), listenerCt);
    }

    async Task Pair(NetworkStream s, MiniHttp.Request r, DateTime now, CancellationToken listenerCt)
    {
        var body = await MiniHttp.ReadBody(s, r, MaxBody, listenerCt);
        string code = "", name = "";
        try
        {
            using var doc = JsonDocument.Parse(body);
            if (doc.RootElement.TryGetProperty("code", out var c) && c.ValueKind == JsonValueKind.String) code = c.GetString() ?? "";
            if (doc.RootElement.TryGetProperty("deviceName", out var n) && n.ValueKind == JsonValueKind.String) name = n.GetString() ?? "";
        }
        catch (JsonException) { }
        var paired = _devices.Redeem(code, name, now);
        if (paired == null) { await MiniHttp.WriteJson(s, 403, "Forbidden", "{\"error\":\"bad code\"}", listenerCt); return; }
        DevicesChanged();
        await MiniHttp.WriteJson(s, 200, "OK", JsonSerializer.Serialize(new { token = paired.Value.Token, deviceId = paired.Value.Device.Id }, Json), listenerCt);
    }

    async Task Static(NetworkStream s, MiniHttp.Request r, string file, CancellationToken listenerCt)
    {
        if (!SafeFile.IsMatch(file)) { await MiniHttp.WriteStatus(s, 404, "Not Found", "", listenerCt); return; }
        var asset = await GetStaticAsset(file);
        if (asset == null) { await MiniHttp.WriteStatus(s, 404, "Not Found", "", listenerCt); return; }
        string common = $"ETag: {asset.ETag}\r\nCache-Control: no-cache\r\nVary: Accept-Encoding\r\n";
        if (ETagMatches(r.Header("If-None-Match"), asset.ETag))
        {
            await MiniHttp.WriteStatus(s, 304, "Not Modified", common, listenerCt);
            return;
        }
        bool gzip = AcceptsGzip(r.Header("Accept-Encoding")) && asset.Gzip.Length < asset.Raw.Length;
        byte[] payload = gzip ? asset.Gzip : asset.Raw;
        string extra = gzip ? common + "Content-Encoding: gzip\r\n" : common;
        await MiniHttp.WriteBody(s, 200, "OK", asset.ContentType, payload, extra, listenerCt);
    }

    async Task<StaticAsset?> GetStaticAsset(string file)
    {
        if (_staticCache.TryGetValue(file, out var cached)) return cached;
        using var stream = _embedded(file);
        if (stream == null) return null;
        var ms = new MemoryStream();
        await stream.CopyToAsync(ms);
        byte[] raw = ms.ToArray();
        string etag = "\"" + Convert.ToHexString(SHA256.HashData(raw))[..16].ToLowerInvariant() + "\"";
        byte[] gz;
        using (var gzMs = new MemoryStream())
        {
            using (var gzs = new GZipStream(gzMs, CompressionLevel.Optimal, leaveOpen: true))
                gzs.Write(raw, 0, raw.Length);
            gz = gzMs.ToArray();
        }
        string type = Path.GetExtension(file).ToLowerInvariant() switch
        {
            ".html" => "text/html; charset=utf-8",
            ".js" => "text/javascript; charset=utf-8",
            ".css" => "text/css; charset=utf-8",
            _ => "application/octet-stream",
        };
        var built = new StaticAsset(type, etag, raw, gz);
        return _staticCache.GetOrAdd(file, built);
    }

    internal static bool ETagMatches(string header, string etag)
    {
        if (header.Length == 0) return false;
        foreach (var raw in header.Split(',', StringSplitOptions.RemoveEmptyEntries | StringSplitOptions.TrimEntries))
        {
            if (raw == "*") return true;
            string token = raw.StartsWith("W/", StringComparison.Ordinal) ? raw[2..].Trim() : raw;
            if (string.Equals(token, etag, StringComparison.Ordinal)) return true;
        }
        return false;
    }

    internal static bool AcceptsGzip(string header)
    {
        if (header.Length == 0) return false;
        foreach (var part in header.Split(',', StringSplitOptions.RemoveEmptyEntries | StringSplitOptions.TrimEntries))
        {
            int semi = part.IndexOf(';');
            string encoding = (semi < 0 ? part : part[..semi]).Trim();
            if (!string.Equals(encoding, "gzip", StringComparison.OrdinalIgnoreCase)) continue;
            if (semi < 0) return true;
            foreach (var param in part[(semi + 1)..].Split(';', StringSplitOptions.RemoveEmptyEntries | StringSplitOptions.TrimEntries))
            {
                if (param.StartsWith("q=", StringComparison.OrdinalIgnoreCase) &&
                    double.TryParse(param[2..], System.Globalization.NumberStyles.Float, System.Globalization.CultureInfo.InvariantCulture, out var q) &&
                    q <= 0)
                    return false;
            }
            return true;
        }
        return false;
    }

    async Task Events(NetworkStream s, MiniHttp.Request r, PairedDevice device, string? presentedRelayKey, CancellationToken listenerCt)
    {
        if (listenerCt.IsCancellationRequested) return;
        await MiniHttp.WriteUpgrade(s, r.WebSocketKey, listenerCt);
        using var ws = WebSocket.CreateFromStream(s, new WebSocketCreationOptions { IsServer = true, KeepAliveInterval = TimeSpan.FromSeconds(30) });
        using var cancel = CancellationTokenSource.CreateLinkedTokenSource(listenerCt, _stop.Token);
        var conn = new Connection { DeviceId = device.Id, Socket = ws, Cancel = cancel, Events = Channel.CreateUnbounded<string>() };
        using var stopCloseReg = listenerCt.Register(() => conn.SetClose(WebSocketCloseStatus.EndpointUnavailable, "gateway moving"));
        if (BeforeRegisterForTests != null) await BeforeRegisterForTests();
        _connections[conn] = 0;
        try
        {
            if (!await StillPaired(conn, listenerCt, presentedRelayKey)) return;
            conn.Events.Writer.TryWrite(EventsFrame());
            SubscriberConnected?.Invoke();
            await Pump(ws, conn);
        }
        finally { _connections.TryRemove(conn, out _); }
    }

    async Task Attach(NetworkStream s, MiniHttp.Request r, PairedDevice device, string? presentedRelayKey, string hostId, CancellationToken listenerCt)
    {
        var host = _hostById(hostId);
        if (host == null || host.HasExited) { await MiniHttp.WriteStatus(s, 404, "Not Found", "", listenerCt); return; }
        if (host.Protocol < 4) { await MiniHttp.WriteJson(s, 409, "Conflict", "{\"error\":\"restart from the desktop to open here\"}", listenerCt); return; }
        if (listenerCt.IsCancellationRequested) return;
        long after = r.Query.TryGetValue("after", out var a) && long.TryParse(a, out var parsed) ? parsed : 0;
        await MiniHttp.WriteUpgrade(s, r.WebSocketKey, listenerCt);
        using var ws = WebSocket.CreateFromStream(s, new WebSocketCreationOptions { IsServer = true, KeepAliveInterval = TimeSpan.FromSeconds(30) });
        using var cancel = CancellationTokenSource.CreateLinkedTokenSource(listenerCt, _stop.Token);
        var conn = new Connection { DeviceId = device.Id, Socket = ws, Cancel = cancel };
        using var stopCloseReg = listenerCt.Register(() => conn.SetClose(WebSocketCloseStatus.EndpointUnavailable, "gateway moving"));
        if (BeforeRegisterForTests != null) await BeforeRegisterForTests();
        _connections[conn] = 0;
        try
        {
            if (!await StillPaired(conn, listenerCt, presentedRelayKey)) return;
            await AttachRelay.RunAsync(ws, host, after, conn.Cancel.Token, () =>
            {
                var fallback = _stop.IsCancellationRequested
                    ? (WebSocketCloseStatus.EndpointUnavailable, "gateway stopping")
                    : (WebSocketCloseStatus.NormalClosure, "relay ended");
                return conn.CloseReasonOr(fallback.Item1, fallback.Item2);
            });
        }
        catch (OperationCanceledException)
        {
            var (status, reason) = conn.CloseReasonOr(WebSocketCloseStatus.EndpointUnavailable, "gateway moving");
            await CloseAsync(ws, status, reason);
        }
        catch (WebSocketException) { await CloseAsync(ws, WebSocketCloseStatus.EndpointUnavailable, "host unreachable"); }
        finally { _connections.TryRemove(conn, out _); }
    }

    /// <summary>Test seam: runs after a socket is authenticated and before it is registered, where a revoke used to slip through.</summary>
    internal Func<Task>? BeforeRegisterForTests;

    /// <summary>A revoke, relay-key rotation, or mobile-listener stop between authentication and registration would miss this socket; checked again once it is registered.</summary>
    async Task<bool> StillPaired(Connection conn, CancellationToken listenerCt, string? presentedRelayKey)
    {
        bool paired = conn.DeviceId == RelayDeviceId
            ? KeyMatches(presentedRelayKey ?? "", _relayKey)
            : _devices.Devices.Any(d => d.Id == conn.DeviceId);
        if (!paired)
        {
            await CloseAsync(conn.Socket, (WebSocketCloseStatus)RevokedClose, "revoked");
            return false;
        }
        if (listenerCt.IsCancellationRequested || conn.Cancel.IsCancellationRequested)
        {
            var (status, reason) = conn.CloseReasonOr(WebSocketCloseStatus.EndpointUnavailable, "gateway moving");
            await CloseAsync(conn.Socket, status, reason);
            return false;
        }
        return true;
    }

    IReadOnlyList<PhonePage> ConfiguredPages()
    {
        if (Pages != null) return Pages();
        return Page() is { } single ? new[] { single } : Array.Empty<PhonePage>();
    }

    static string? BearerToken(MiniHttp.Request r)
    {
        string auth = r.Header("Authorization");
        if (auth.StartsWith("Bearer ", StringComparison.OrdinalIgnoreCase)) return auth[7..].Trim();
        return r.Query.TryGetValue("token", out var t) ? t : null;
    }

    bool IsAdmin(MiniHttp.Request r) => TokenMatches(r.Header("X-Admin-Token"), _adminToken);

    /// <summary>Compared in constant time; an empty token on either side never matches.</summary>
    static bool TokenMatches(string presented, string expected) =>
        presented.Length > 0 && expected.Length > 0 &&
        CryptographicOperations.FixedTimeEquals(Encoding.UTF8.GetBytes(presented), Encoding.UTF8.GetBytes(expected));

    static bool RemoteIsLoopback(EndPoint? remote)
    {
        if (remote is not IPEndPoint ep) return false;
        var addr = ep.Address.IsIPv4MappedToIPv6 ? ep.Address.MapToIPv4() : ep.Address;
        return IPAddress.IsLoopback(addr);
    }

    /// <summary>Caddy on the relay adds this; nothing on the LAN does.</summary>
    internal static bool Forwarded(MiniHttp.Request r) => r.Header("X-Forwarded-For").Length > 0;

    /// <summary>Lower-case hex HMAC-SHA256 of the nonce under the key; the phone computes the same.</summary>
    internal static string Proof(string nonce, string key) =>
        Convert.ToHexString(System.Security.Cryptography.HMACSHA256.HashData(Encoding.UTF8.GetBytes(key.Trim()), Encoding.UTF8.GetBytes(nonce))).ToLowerInvariant();

    /// <summary>Where this gateway can be reached on the local network, so a phone that came in through the relay can take the short way next time; null when no LAN address is known.</summary>
    string? LanBase()
    {
        if (Port <= 0) return null;
        string address = QrPayload.LanAddress();
        if (string.IsNullOrWhiteSpace(address) || address.StartsWith("127.", StringComparison.Ordinal)) return null;
        return $"http://{address}:{Port}";
    }

    /// <summary>The relay key compared in constant time; an empty key on either side never matches.</summary>
    internal static bool KeyMatches(string presented, string key)
    {
        string p = presented.Trim(), k = key.Trim();
        if (p.Length == 0 || k.Length == 0) return false;
        return System.Security.Cryptography.CryptographicOperations.FixedTimeEquals(Encoding.UTF8.GetBytes(p), Encoding.UTF8.GetBytes(k));
    }

    /// <summary>A page may only open sockets to the host it was served from; behind the relay that host speaks https, which the proxy says so in X-Forwarded-Proto.</summary>
    internal static bool OriginAllowed(MiniHttp.Request r, bool fromRelay = false)
    {
        string origin = r.Header("Origin");
        if (origin.Length == 0) return true;
        string proto = r.Header("X-Forwarded-Proto");
        string scheme = proto.Length > 0 ? proto : (fromRelay ? "https" : "http");
        return string.Equals(origin, scheme + "://" + r.Header("Host"), StringComparison.OrdinalIgnoreCase);
    }

    static async Task CloseAsync(WebSocket ws, WebSocketCloseStatus status, string reason)
    {
        try
        {
            if (ws.State is WebSocketState.Open or WebSocketState.CloseReceived)
                await ws.CloseOutputAsync(status, reason, new CancellationTokenSource(TimeSpan.FromSeconds(2)).Token);
        }
        catch { }
    }

    public async ValueTask DisposeAsync()
    {
        foreach (var c in _connections.Keys)
        {
            c.SetClose(WebSocketCloseStatus.EndpointUnavailable, "gateway stopping");
            try { c.Cancel.Cancel(); } catch (ObjectDisposedException) { }
        }
        _mobileStop?.Cancel();
        _stop.Cancel();
        try { _listener?.Stop(); } catch { }
        try { _relayListener?.Stop(); } catch { }
        try { _desktopListener?.Stop(); } catch { }
        if (_accept != null) { try { await _accept; } catch { } }
        if (_relayAccept != null) { try { await _relayAccept; } catch { } }
        if (_desktopAccept != null) { try { await _desktopAccept; } catch { } }
        Port = 0;
        RelayPort = 0;
    }
}
