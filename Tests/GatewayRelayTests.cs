using System.IO;
using System.Net;
using System.Net.Http;
using System.Net.Http.Headers;
using System.Net.WebSockets;
using System.Text;
using System.Text.Json;
using SessionDeck.Gateway;
using SessionDeck.Host;
using Xunit;

namespace SessionDeck.Tests;

/// <summary>The public path: one baked-in relay key as the credential, and no pairing or admin for requests that came through the proxy.</summary>
public class GatewayRelayTests : IAsyncDisposable
{
    const string RelayKey = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    readonly string _dir = Path.Combine(Path.GetTempPath(), "sd-gwr-" + Guid.NewGuid().ToString("N"));
    readonly DeviceStore _devices;
    readonly GatewayServer _server;
    readonly List<CatalogEntry> _catalog = new() { new("h1", "s1", "Claude", "alpha", "Opus 5", "", "Working", 1, 0, "", 0, 0, @"C:\x", false, true) };

    public GatewayRelayTests()
    {
        Directory.CreateDirectory(_dir);
        _devices = new DeviceStore(Path.Combine(_dir, "devices.json"));
        _server = Server(_devices, RelayKey);
    }

    GatewayServer Server(DeviceStore devices, string relayKey)
    {
        var s = new GatewayServer(IPAddress.Loopback, 0, devices, () => _catalog, _ => null,
            name => typeof(GatewayServer).Assembly.GetManifestResourceStream("www/" + name), "ADMINSECRET", relayKey);
        s.StartAsync().GetAwaiter().GetResult();
        return s;
    }

    public async ValueTask DisposeAsync()
    {
        await _server.DisposeAsync();
        try { Directory.Delete(_dir, true); } catch { }
    }

    static HttpClient Client(GatewayServer server, string? token = null, bool relay = false)
    {
        int port = relay ? server.RelayPort : server.Port;
        var c = new HttpClient { BaseAddress = new Uri($"http://127.0.0.1:{port}"), Timeout = TimeSpan.FromSeconds(10) };
        if (token != null) c.DefaultRequestHeaders.Authorization = new AuthenticationHeaderValue("Bearer", token);
        return c;
    }

    Uri Ws(string pathAndQuery, bool relay = false) => new($"ws://127.0.0.1:{(relay ? _server.RelayPort : _server.Port)}{pathAndQuery}");

    static async Task<string> NextText(ClientWebSocket ws)
    {
        var buf = new byte[1 << 16];
        var ms = new MemoryStream();
        WebSocketReceiveResult r;
        do
        {
            r = await ws.ReceiveAsync(buf, CancellationToken.None).WaitAsync(TimeSpan.FromSeconds(10));
            ms.Write(buf, 0, r.Count);
        } while (!r.EndOfMessage);
        if (r.MessageType == WebSocketMessageType.Close) return "<close " + (int?)r.CloseStatus + ">";
        return Encoding.UTF8.GetString(ms.ToArray());
    }

    [Fact]
    public async Task Relay_key_works_only_on_the_dedicated_relay_listener_and_is_rejected_on_lan()
    {
        Assert.True(_server.RelayPort > 0);
        Assert.NotEqual(_server.Port, _server.RelayPort);

        using (var lan = Client(_server, RelayKey))
            Assert.Equal(HttpStatusCode.Unauthorized, (await lan.GetAsync("/sessions")).StatusCode);
        using (var lanWs = new ClientWebSocket())
            await Assert.ThrowsAsync<WebSocketException>(() => lanWs.ConnectAsync(Ws($"/events?token={RelayKey}"), CancellationToken.None));

        using var c = Client(_server, RelayKey, relay: true);
        var list = await c.GetStringAsync("/sessions");
        Assert.Contains("\"hostId\":\"h1\"", list);

        using var ws = new ClientWebSocket();
        await ws.ConnectAsync(Ws($"/events?token={RelayKey}", relay: true), CancellationToken.None).WaitAsync(TimeSpan.FromSeconds(10));
        var first = JsonDocument.Parse(await NextText(ws)).RootElement;
        Assert.Equal("sessions", first.GetProperty("type").GetString());
        Assert.Empty(_devices.Devices);
        await ws.CloseAsync(WebSocketCloseStatus.NormalClosure, "", CancellationToken.None);
    }

    [Fact]
    public async Task Relay_key_is_matched_exactly_after_trimming()
    {
        using (var padded = Client(_server, relay: true))
        {
            padded.DefaultRequestHeaders.TryAddWithoutValidation("Authorization", "Bearer  " + RelayKey + " ");
            Assert.Equal(HttpStatusCode.OK, (await padded.GetAsync("/sessions")).StatusCode);
        }
        using (var upper = Client(_server, RelayKey.ToUpperInvariant(), relay: true))
            Assert.Equal(HttpStatusCode.Unauthorized, (await upper.GetAsync("/sessions")).StatusCode);

        await using var noKey = Server(new DeviceStore(Path.Combine(_dir, "devices2.json")), "");
        using (var empty = Client(noKey, relay: true))
        {
            empty.DefaultRequestHeaders.TryAddWithoutValidation("Authorization", "Bearer ");
            Assert.Equal(HttpStatusCode.Unauthorized, (await empty.GetAsync("/sessions")).StatusCode);
        }
        using (var anyKey = Client(noKey, RelayKey, relay: true))
            Assert.Equal(HttpStatusCode.Unauthorized, (await anyKey.GetAsync("/sessions")).StatusCode);
    }

    [Fact]
    public async Task Forwarded_and_relay_requests_cannot_pair_or_reach_admin_even_without_x_forwarded_for()
    {
        string code = _devices.IssuePairingCode(DateTime.UtcNow);
        var body = () => new StringContent(JsonSerializer.Serialize(new { code, deviceName = "Far phone" }), Encoding.UTF8, "application/json");
        using (var remote = Client(_server))
        {
            remote.DefaultRequestHeaders.Add("X-Forwarded-For", "203.0.113.9");
            Assert.Equal(HttpStatusCode.NotFound, (await remote.PostAsync("/pair", body())).StatusCode);
            remote.DefaultRequestHeaders.Add("X-Admin-Token", "ADMINSECRET");
            Assert.Equal(HttpStatusCode.NotFound, (await remote.PostAsync("/admin/pair-code", new StringContent(""))).StatusCode);
            Assert.Equal(HttpStatusCode.NotFound, (await remote.PostAsync("/admin/quit", new StringContent(""))).StatusCode);
        }
        using (var relay = Client(_server, relay: true))
        {
            Assert.Equal(HttpStatusCode.NotFound, (await relay.PostAsync("/pair", body())).StatusCode);
            relay.DefaultRequestHeaders.Add("X-Admin-Token", "ADMINSECRET");
            Assert.Equal(HttpStatusCode.NotFound, (await relay.PostAsync("/admin/pair-code", new StringContent(""))).StatusCode);
            Assert.Equal(HttpStatusCode.NotFound, (await relay.PostAsync("/admin/quit", new StringContent(""))).StatusCode);
            Assert.Equal(HttpStatusCode.Unauthorized, (await relay.GetAsync("/devices")).StatusCode);
        }
        using (var lan = Client(_server))
            Assert.Equal(HttpStatusCode.OK, (await lan.PostAsync("/pair", body())).StatusCode);
    }

    [Fact]
    public async Task Health_is_open_and_says_nothing()
    {
        using var c = Client(_server);
        var res = await c.GetAsync("/health");
        Assert.Equal(HttpStatusCode.NoContent, res.StatusCode);
        Assert.Equal("", await res.Content.ReadAsStringAsync());
        using var relay = Client(_server, relay: true);
        Assert.Equal(HttpStatusCode.NoContent, (await relay.GetAsync("/health")).StatusCode);
        c.DefaultRequestHeaders.Add("X-Forwarded-For", "203.0.113.9");
        Assert.Equal(HttpStatusCode.NoContent, (await c.GetAsync("/health")).StatusCode);
    }

    [Fact]
    public async Task Origin_follows_the_forwarded_scheme_and_defaults_to_https_on_relay()
    {
        using (var secure = new ClientWebSocket())
        {
            secure.Options.SetRequestHeader("Origin", $"https://127.0.0.1:{_server.RelayPort}");
            secure.Options.SetRequestHeader("X-Forwarded-Proto", "https");
            await secure.ConnectAsync(Ws($"/events?token={RelayKey}", relay: true), CancellationToken.None).WaitAsync(TimeSpan.FromSeconds(10));
            Assert.Contains("sessions", await NextText(secure));
            await secure.CloseAsync(WebSocketCloseStatus.NormalClosure, "", CancellationToken.None);
        }
        using (var mixed = new ClientWebSocket())
        {
            mixed.Options.SetRequestHeader("Origin", $"http://127.0.0.1:{_server.RelayPort}");
            mixed.Options.SetRequestHeader("X-Forwarded-Proto", "https");
            await Assert.ThrowsAsync<WebSocketException>(() => mixed.ConnectAsync(Ws($"/events?token={RelayKey}", relay: true), CancellationToken.None));
        }
        using (var unproxiedHttp = new ClientWebSocket())
        {
            unproxiedHttp.Options.SetRequestHeader("Origin", $"http://127.0.0.1:{_server.RelayPort}");
            await Assert.ThrowsAsync<WebSocketException>(() => unproxiedHttp.ConnectAsync(Ws($"/events?token={RelayKey}", relay: true), CancellationToken.None));
        }
    }

    [Fact]
    public async Task Revoking_the_relay_device_is_not_a_thing()
    {
        using var ws = new ClientWebSocket();
        await ws.ConnectAsync(Ws($"/events?token={RelayKey}", relay: true), CancellationToken.None).WaitAsync(TimeSpan.FromSeconds(10));
        Assert.Contains("sessions", await NextText(ws));

        using var admin = Client(_server);
        admin.DefaultRequestHeaders.Add("X-Admin-Token", "ADMINSECRET");
        Assert.Equal(HttpStatusCode.NotFound, (await admin.DeleteAsync("/devices/relay")).StatusCode);

        await Task.Delay(500);
        Assert.Equal(WebSocketState.Open, ws.State);
        _server.CatalogChanged();
        Assert.Contains("sessions", await NextText(ws));
        await ws.CloseAsync(WebSocketCloseStatus.NormalClosure, "", CancellationToken.None);
    }

    [Fact]
    public async Task Identity_is_disabled_and_meta_never_downgrades_relay_or_leaks_direct_tokens_on_plaintext_lan()
    {
        const string nonce = "00112233445566778899aabbccddeeff";
        using (var lan = Client(_server))
            Assert.Equal(HttpStatusCode.NotFound, (await lan.GetAsync($"/identity?nonce={nonce}")).StatusCode);
        using (var relay = Client(_server, RelayKey, relay: true))
        {
            Assert.Equal(HttpStatusCode.NotFound, (await relay.GetAsync($"/identity?nonce={nonce}")).StatusCode);
            _server.Pages = () => PhonePage.ParseAll("""[{"id":"fleet","name":"Fleet","url":"https://fleet.0a.gg/","authPath":"/login/token","token":"secret-tok"}]""");
            var relayMeta = JsonDocument.Parse(await relay.GetStringAsync("/meta")).RootElement;
            Assert.Equal(JsonValueKind.Null, relayMeta.GetProperty("lan").ValueKind);
            Assert.Equal("secret-tok", relayMeta.GetProperty("pages")[0].GetProperty("token").GetString());
        }

        var plaintextLanMeta = JsonDocument.Parse(_server.MetaJson(isForwarded: false, includeDirectTokens: false)).RootElement;
        Assert.Equal(JsonValueKind.Null, plaintextLanMeta.GetProperty("pages")[0].GetProperty("token").ValueKind);
        Assert.Equal(JsonValueKind.Null, plaintextLanMeta.GetProperty("pages")[0].GetProperty("authPath").ValueKind);
    }

    [Fact]
    public async Task In_flight_relay_upgrade_is_cut_when_mobile_listener_rotates_key_or_stops()
    {
        var paused = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);
        var resume = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);
        _server.BeforeRegisterForTests = async () => { paused.TrySetResult(); await resume.Task; };
        try
        {
            using var ws = new ClientWebSocket();
            var connecting = ws.ConnectAsync(Ws($"/events?token={RelayKey}", relay: true), CancellationToken.None);
            await paused.Task.WaitAsync(TimeSpan.FromSeconds(10));
            await _server.SetMobileListenerAsync(true, 0, "rotated-relay-key");
            resume.TrySetResult();
            await connecting.WaitAsync(TimeSpan.FromSeconds(10));
            string frame = await NextText(ws);
            Assert.True(frame is "<close 1001>" or "<close 4401>", frame);
        }
        finally { _server.BeforeRegisterForTests = null; }
    }

    [Fact]
    public async Task Mobile_listener_caps_concurrent_connections_without_blocking_relay_or_desktop()
    {
        await using var server = new GatewayServer(IPAddress.Loopback, 0, _devices, () => _catalog, _ => null,
            name => typeof(GatewayServer).Assembly.GetManifestResourceStream("www/" + name), "ADMINSECRET", RelayKey, desktopPort: 0);
        await server.StartAsync();

        var held = new List<System.Net.Sockets.TcpClient>();
        try
        {
            for (int i = 0; i < GatewayServer.MaxMobileConnections; i++)
            {
                var client = new System.Net.Sockets.TcpClient();
                await client.ConnectAsync(IPAddress.Loopback, server.Port);
                held.Add(client);
            }
            var deadline = DateTime.UtcNow.AddSeconds(5);
            while (server.AvailableMobileSlots > 0 && DateTime.UtcNow < deadline) await Task.Delay(10);
            Assert.Equal(0, server.AvailableMobileSlots);

            using var desktop = new HttpClient { BaseAddress = new Uri($"http://127.0.0.1:{server.DesktopPort}"), Timeout = TimeSpan.FromSeconds(5) };
            Assert.Equal(HttpStatusCode.NoContent, (await desktop.GetAsync("/health")).StatusCode);
            using var relay = Client(server, relay: true);
            Assert.Equal(HttpStatusCode.NoContent, (await relay.GetAsync("/health")).StatusCode);

            using var extra = Client(server);
            await Assert.ThrowsAnyAsync<Exception>(() => extra.GetAsync("/health"));
        }
        finally
        {
            foreach (var client in held) client.Dispose();
        }
    }

    [Fact]
    public async Task Stopping_the_mobile_listener_closes_live_sockets_with_1001()
    {
        using var ws = new ClientWebSocket();
        await ws.ConnectAsync(Ws($"/events?token={RelayKey}", relay: true), CancellationToken.None).WaitAsync(TimeSpan.FromSeconds(10));
        Assert.Contains("sessions", await NextText(ws));
        await _server.SetMobileListenerAsync(false, 0, "");
        Assert.Equal("<close 1001>", await NextText(ws));
    }

    [Fact]
    public async Task Truncated_pair_post_is_dropped_without_running_redeem()
    {
        string code = _devices.IssuePairingCode(DateTime.UtcNow);
        for (int i = 0; i < 6; i++)
        {
            using var tcp = new System.Net.Sockets.TcpClient();
            await tcp.ConnectAsync(IPAddress.Loopback, _server.Port);
            byte[] partial = Encoding.ASCII.GetBytes("POST /pair HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 50\r\n\r\n{\"code\":\"BAD");
            await tcp.GetStream().WriteAsync(partial);
            tcp.Client.Shutdown(System.Net.Sockets.SocketShutdown.Send);
        }
        await Task.Delay(100);
        Assert.NotNull(_devices.Redeem(code, "Legit", DateTime.UtcNow));
    }

    [Fact]
    public async Task MiniHttp_enforces_head_and_body_timeouts_and_cancellation()
    {
        using var listener = new System.Net.Sockets.TcpListener(IPAddress.Loopback, 0);
        listener.Start();
        int port = ((IPEndPoint)listener.LocalEndpoint).Port;

        using var idleClient = new System.Net.Sockets.TcpClient();
        var acceptTask = listener.AcceptTcpClientAsync();
        await idleClient.ConnectAsync(IPAddress.Loopback, port);
        using var idleServer = await acceptTask;
        await Assert.ThrowsAnyAsync<OperationCanceledException>(() =>
            MiniHttp.ReadHead(idleServer.GetStream(), CancellationToken.None, TimeSpan.FromMilliseconds(40)));

        using var bodyClient = new System.Net.Sockets.TcpClient();
        var acceptBody = listener.AcceptTcpClientAsync();
        await bodyClient.ConnectAsync(IPAddress.Loopback, port);
        using var bodyServer = await acceptBody;
        var req = MiniHttp.Parse("POST /share HTTP/1.1\r\nContent-Length: 31457280", Array.Empty<byte>())!;
        await Assert.ThrowsAnyAsync<OperationCanceledException>(() =>
            MiniHttp.ReadBody(bodyServer.GetStream(), req, 30 * 1024 * 1024, CancellationToken.None, TimeSpan.FromMilliseconds(40)));
    }
}
