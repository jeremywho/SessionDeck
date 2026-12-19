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

public class GatewayServerTests : IAsyncDisposable
{
    readonly string _dir = Path.Combine(Path.GetTempPath(), "sd-gw-" + Guid.NewGuid().ToString("N"));
    readonly DeviceStore _devices;
    readonly GatewayServer _server;
    readonly Dictionary<string, HostRecord> _hosts = new();
    List<CatalogEntry> _catalog = new() { new("h1", "s1", "Claude", "alpha", "Opus 5", "", "Working", 1, 0, "", 0, 0, @"C:\x", false, true) };

    public GatewayServerTests()
    {
        Directory.CreateDirectory(_dir);
        _devices = new DeviceStore(Path.Combine(_dir, "devices.json"));
        _server = new GatewayServer(IPAddress.Loopback, 0, _devices, () => _catalog, id => _hosts.GetValueOrDefault(id),
            name => typeof(GatewayServer).Assembly.GetManifestResourceStream("www/" + name), "ADMINSECRET");
        _server.StartAsync().GetAwaiter().GetResult();
    }

    public async ValueTask DisposeAsync()
    {
        await _server.DisposeAsync();
        try { Directory.Delete(_dir, true); } catch { }
    }

    string Base => $"http://127.0.0.1:{_server.Port}";
    Uri Ws(string pathAndQuery) => new($"ws://127.0.0.1:{_server.Port}{pathAndQuery}");

    HttpClient Client(string? token = null)
    {
        var c = new HttpClient { BaseAddress = new Uri(Base), Timeout = TimeSpan.FromSeconds(10) };
        if (token != null) c.DefaultRequestHeaders.Authorization = new AuthenticationHeaderValue("Bearer", token);
        return c;
    }

    async Task<string> PairAsync()
    {
        string code = _devices.IssuePairingCode(DateTime.UtcNow);
        using var c = Client();
        var res = await c.PostAsync("/pair", new StringContent(JsonSerializer.Serialize(new { code, deviceName = "Test phone" }), Encoding.UTF8, "application/json"));
        Assert.Equal(HttpStatusCode.OK, res.StatusCode);
        using var doc = JsonDocument.Parse(await res.Content.ReadAsStringAsync());
        return doc.RootElement.GetProperty("token").GetString()!;
    }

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
    public async Task Pairing_then_listing_then_live_events()
    {
        string token = await PairAsync();
        using var c = Client(token);
        var list = await c.GetStringAsync("/sessions");
        Assert.Contains("\"hostId\":\"h1\"", list);
        Assert.DoesNotContain("token", list, StringComparison.OrdinalIgnoreCase);

        using var ws = new ClientWebSocket();
        await ws.ConnectAsync(Ws($"/events?token={token}"), CancellationToken.None).WaitAsync(TimeSpan.FromSeconds(10));
        var first = JsonDocument.Parse(await NextText(ws)).RootElement;
        Assert.Equal("sessions", first.GetProperty("type").GetString());
        Assert.Equal("alpha", first.GetProperty("sessions")[0].GetProperty("name").GetString());
        Assert.Equal(1, _server.Subscribers);

        _catalog = new() { _catalog[0] with { Name = "beta", State = "Completed" } };
        _server.CatalogChanged();
        var second = JsonDocument.Parse(await NextText(ws)).RootElement;
        Assert.Equal("beta", second.GetProperty("sessions")[0].GetProperty("name").GetString());
        await ws.CloseAsync(WebSocketCloseStatus.NormalClosure, "", CancellationToken.None);
    }

    [Fact]
    public async Task A_bad_pairing_code_is_refused()
    {
        using var c = Client();
        var res = await c.PostAsync("/pair", new StringContent("{\"code\":\"NOPE1234\",\"deviceName\":\"x\"}", Encoding.UTF8, "application/json"));
        Assert.Equal(HttpStatusCode.Forbidden, res.StatusCode);
        var garbage = await c.PostAsync("/pair", new StringContent("not json", Encoding.UTF8, "application/json"));
        Assert.Equal(HttpStatusCode.Forbidden, garbage.StatusCode);
    }

    [Fact]
    public async Task Share_staging_stores_and_consumes_by_id_or_latest()
    {
        string token = await PairAsync();
        using var c = Client(token);

        Assert.Equal(HttpStatusCode.NoContent, (await c.GetAsync("/share/latest")).StatusCode);

        var payload = JsonSerializer.Serialize(new
        {
            text = "check this pdf",
            files = new[] { new { name = "report.pdf", mediaType = "application/pdf", data = "JVBERi0=" } },
        });
        var post = await c.PostAsync("/share", new StringContent(payload, Encoding.UTF8, "application/json"));
        Assert.Equal(HttpStatusCode.Created, post.StatusCode);
        using var created = JsonDocument.Parse(await post.Content.ReadAsStringAsync());
        string id = created.RootElement.GetProperty("id").GetString()!;
        Assert.False(string.IsNullOrEmpty(id));

        var get = await c.GetAsync($"/share/{id}");
        Assert.Equal(HttpStatusCode.OK, get.StatusCode);
        using var fetched = JsonDocument.Parse(await get.Content.ReadAsStringAsync());
        Assert.Equal("check this pdf", fetched.RootElement.GetProperty("text").GetString());
        Assert.Equal(("report.pdf", "application/pdf", "JVBERi0="), (
            fetched.RootElement.GetProperty("files")[0].GetProperty("name").GetString(),
            fetched.RootElement.GetProperty("files")[0].GetProperty("mediaType").GetString(),
            fetched.RootElement.GetProperty("files")[0].GetProperty("data").GetString()));

        // Consumed on first read.
        Assert.Equal(HttpStatusCode.NotFound, (await c.GetAsync($"/share/{id}")).StatusCode);

        // Latest fallback consumes the most recently staged share.
        var post2 = await c.PostAsync("/share", new StringContent(JsonSerializer.Serialize(new { text = "https://example.com" }), Encoding.UTF8, "application/json"));
        Assert.Equal(HttpStatusCode.Created, post2.StatusCode);
        var latest = await c.GetAsync("/share/latest");
        Assert.Equal(HttpStatusCode.OK, latest.StatusCode);
        using var latestDoc = JsonDocument.Parse(await latest.Content.ReadAsStringAsync());
        Assert.Equal("https://example.com", latestDoc.RootElement.GetProperty("text").GetString());
        Assert.Equal(HttpStatusCode.NoContent, (await c.GetAsync("/share/latest")).StatusCode);
    }

    [Fact]
    public async Task Unknown_tokens_are_refused_everywhere_and_revocation_cuts_live_sockets()
    {
        using (var anon = Client())
        {
            Assert.Equal(HttpStatusCode.Unauthorized, (await anon.GetAsync("/sessions")).StatusCode);
            Assert.Equal(HttpStatusCode.Unauthorized, (await anon.GetAsync("/devices")).StatusCode);
            Assert.Equal(HttpStatusCode.Unauthorized, (await anon.GetAsync("/share/latest")).StatusCode);
            Assert.Equal(HttpStatusCode.OK, (await anon.GetAsync("/mobile/xterm.js")).StatusCode);
        }
        using (var wrong = Client("nope"))
            Assert.Equal(HttpStatusCode.Unauthorized, (await wrong.GetAsync("/sessions")).StatusCode);

        using (var bad = new ClientWebSocket())
            await Assert.ThrowsAsync<WebSocketException>(() => bad.ConnectAsync(Ws("/events?token=nope"), CancellationToken.None));

        string token = await PairAsync();
        using (var evil = new ClientWebSocket())
        {
            evil.Options.SetRequestHeader("Origin", "http://evil.example");
            await Assert.ThrowsAsync<WebSocketException>(() => evil.ConnectAsync(Ws($"/events?token={token}"), CancellationToken.None));
        }
        using (var own = new ClientWebSocket())
        {
            own.Options.SetRequestHeader("Origin", $"http://127.0.0.1:{_server.Port}");
            await own.ConnectAsync(Ws($"/events?token={token}"), CancellationToken.None).WaitAsync(TimeSpan.FromSeconds(10));
            Assert.Contains("sessions", await NextText(own));
            await own.CloseAsync(WebSocketCloseStatus.NormalClosure, "", CancellationToken.None);
        }

        using var live = new ClientWebSocket();
        await live.ConnectAsync(Ws($"/events?token={token}"), CancellationToken.None).WaitAsync(TimeSpan.FromSeconds(10));
        await NextText(live);
        string deviceId = _devices.Devices.Single().Id;
        using (var c = Client(token))
            Assert.Equal(HttpStatusCode.NoContent, (await c.DeleteAsync($"/devices/{deviceId}")).StatusCode);
        var closed = await NextText(live).WaitAsync(TimeSpan.FromSeconds(3));
        Assert.Equal("<close 4401>", closed);
        using (var after = Client(token))
            Assert.Equal(HttpStatusCode.Unauthorized, (await after.GetAsync("/sessions")).StatusCode);
    }

    [Fact]
    public async Task A_device_revoked_while_its_socket_is_still_being_set_up_is_cut_and_types_nothing()
    {
        await using var host = new FakeHost();
        _hosts[host.Record.Id] = host.Record;
        string token = await PairAsync();
        string deviceId = _devices.Devices.Single().Id;
        var paused = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);
        var resume = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);
        _server.BeforeRegisterForTests = async () => { paused.TrySetResult(); await resume.Task; };

        using var ws = new ClientWebSocket();
        var connecting = ws.ConnectAsync(Ws($"/sessions/{host.Record.Id}/attach?token={token}"), CancellationToken.None);
        await paused.Task.WaitAsync(TimeSpan.FromSeconds(10));
        Assert.True(_server.Revoke(deviceId));
        resume.TrySetResult();
        await connecting.WaitAsync(TimeSpan.FromSeconds(10));
        Assert.Equal("<close 4401>", await NextText(ws));
        try { await ws.SendAsync(Encoding.UTF8.GetBytes("{\"type\":\"input\",\"data\":\"typed\"}"), WebSocketMessageType.Text, true, CancellationToken.None); } catch (WebSocketException) { }
        await Task.Delay(300);
        Assert.Empty(host.Received);
        _server.BeforeRegisterForTests = null;
    }

    [Fact]
    public async Task Static_files_come_from_the_embedded_site_and_stay_inside_it()
    {
        using var c = Client();
        var js = await c.GetAsync("/mobile/xterm.js");
        Assert.Equal(HttpStatusCode.OK, js.StatusCode);
        Assert.Equal("text/javascript", js.Content.Headers.ContentType!.MediaType);
        byte[] raw = await js.Content.ReadAsByteArrayAsync();
        Assert.True(raw.Length > 1000);
        Assert.NotNull(js.Headers.ETag);
        Assert.True(js.Headers.CacheControl?.NoCache);

        using var reval = new HttpRequestMessage(HttpMethod.Get, "/mobile/xterm.js");
        reval.Headers.TryAddWithoutValidation("If-None-Match", js.Headers.ETag!.Tag);
        var notModified = await c.SendAsync(reval);
        Assert.Equal(HttpStatusCode.NotModified, notModified.StatusCode);
        Assert.Equal(js.Headers.ETag.Tag, notModified.Headers.ETag?.Tag);
        Assert.Empty(await notModified.Content.ReadAsByteArrayAsync());

        using var stale = new HttpRequestMessage(HttpMethod.Get, "/mobile/xterm.js");
        stale.Headers.TryAddWithoutValidation("If-None-Match", "\"0000000000000000\"");
        var fresh = await c.SendAsync(stale);
        Assert.Equal(HttpStatusCode.OK, fresh.StatusCode);
        Assert.Equal(raw, await fresh.Content.ReadAsByteArrayAsync());

        using var gzReq = new HttpRequestMessage(HttpMethod.Get, "/mobile/chat.js");
        gzReq.Headers.TryAddWithoutValidation("Accept-Encoding", "gzip, deflate");
        var gzRes = await c.SendAsync(gzReq);
        Assert.Equal(HttpStatusCode.OK, gzRes.StatusCode);
        Assert.Contains("gzip", gzRes.Content.Headers.ContentEncoding);
        byte[] gzBytes = await gzRes.Content.ReadAsByteArrayAsync();
        byte[] rawChat = await c.GetByteArrayAsync("/mobile/chat.js");
        Assert.True(gzBytes.Length < rawChat.Length / 2);
        using var decomp = new System.IO.Compression.GZipStream(new MemoryStream(gzBytes), System.IO.Compression.CompressionMode.Decompress);
        using var outMs = new MemoryStream();
        await decomp.CopyToAsync(outMs);
        Assert.Equal(rawChat, outMs.ToArray());

        Assert.Equal(HttpStatusCode.NotFound, (await c.GetAsync("/mobile/missing.html")).StatusCode);
        Assert.Equal(HttpStatusCode.NotFound, (await c.GetAsync("/mobile/..%2Fdeck.html")).StatusCode);
        Assert.Equal(HttpStatusCode.NotFound, (await c.GetAsync("/mobile/a%5Cb.js")).StatusCode);
    }

    [Fact]
    public async Task Attach_refuses_unknown_exited_and_protocol_3_hosts_before_the_upgrade()
    {
        string token = await PairAsync();
        _hosts["old0"] = new HostRecord { Id = "old0", Protocol = 3, Port = 1, Token = "x" };
        _hosts["gone"] = new HostRecord { Id = "gone", Protocol = 4, Port = 1, Token = "x", ExitCode = 0, ExitedAt = DateTime.UtcNow };
        foreach (var id in new[] { "nope", "gone", "old0" })
        {
            using var ws = new ClientWebSocket();
            await Assert.ThrowsAsync<WebSocketException>(() => ws.ConnectAsync(Ws($"/sessions/{id}/attach?token={token}"), CancellationToken.None));
        }
        using var raw = new HttpClient { BaseAddress = new Uri(Base) };
        var req = new HttpRequestMessage(HttpMethod.Get, $"/sessions/old0/attach?token={token}");
        req.Headers.Add("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ==");
        var res = await raw.SendAsync(req);
        Assert.Equal(HttpStatusCode.Conflict, res.StatusCode);
        Assert.Contains("restart from the desktop", await res.Content.ReadAsStringAsync());
    }

    [Fact]
    public async Task A_chat_session_is_relayed_to_a_phone_and_a_message_with_an_image_in_it_crosses_whole()
    {
        await using var host = new FakeHost();
        host.Record.Kind = ChatStream.Kind;
        _hosts[host.Record.Id] = host.Record;
        string token = await PairAsync();
        using var ws = new ClientWebSocket();
        await ws.ConnectAsync(Ws($"/sessions/{host.Record.Id}/attach?token={token}&after=0"), CancellationToken.None).WaitAsync(TimeSpan.FromSeconds(10));
        Assert.Contains("\"type\":\"snapshot\"", await NextText(ws));

        string message = "{\"type\":\"input\",\"data\":\"{\\\"type\\\":\\\"user\\\",\\\"image\\\":\\\"" + new string('Q', 300_000) + "\\\"}\\n\"}";
        await ws.SendAsync(Encoding.UTF8.GetBytes(message), WebSocketMessageType.Text, true, CancellationToken.None);
        // A phone still cannot end the session from here: only what is typed goes through.
        await ws.SendAsync(Encoding.UTF8.GetBytes("{\"type\":\"kill\"}"), WebSocketMessageType.Text, true, CancellationToken.None);
        await ws.SendAsync(Encoding.UTF8.GetBytes("{\"type\":\"input\",\"data\":\"after\"}"), WebSocketMessageType.Text, true, CancellationToken.None);
        var deadline = DateTime.UtcNow.AddSeconds(10);
        while (host.Received.Count < 2 && DateTime.UtcNow < deadline) await Task.Delay(20);
        Assert.Equal(2, host.Received.Count);
        Assert.Equal(message.Length, host.Received.First().Length);
        Assert.Equal("{\"type\":\"input\",\"data\":\"after\"}", host.Received.Last());
        await ws.CloseAsync(WebSocketCloseStatus.NormalClosure, "", CancellationToken.None);
    }

    [Fact]
    public async Task The_chat_page_and_what_it_loads_are_served_to_a_phone()
    {
        using var c = new HttpClient { BaseAddress = new Uri(Base) };
        string page = await c.GetStringAsync("/mobile/mobile-chat.html");
        foreach (var file in new[] { "chat.css", "marked.js", "highlight.js", "chat.js" })
        {
            Assert.Contains($"\"{file}\"", page);
            var res = await c.GetAsync("/mobile/" + file);
            Assert.Equal(HttpStatusCode.OK, res.StatusCode);
            Assert.True((await res.Content.ReadAsByteArrayAsync()).Length > 1000, file);
        }
        Assert.Contains("ChatPane.create", page);
        Assert.Contains("/sessions/", page);
        Assert.Contains("boardUrl", page);
        Assert.Contains("memberUrl", page);
    }

    [Fact]
    public async Task Attach_relays_a_fake_host_to_the_phone()
    {
        await using var host = new FakeHost();
        _hosts[host.Record.Id] = host.Record;
        string token = await PairAsync();
        using var ws = new ClientWebSocket();
        await ws.ConnectAsync(Ws($"/sessions/{host.Record.Id}/attach?token={token}&after=7"), CancellationToken.None).WaitAsync(TimeSpan.FromSeconds(10));
        Assert.Contains("after=7", await host.Target.WaitAsync(TimeSpan.FromSeconds(10)));
        Assert.Contains("\"type\":\"snapshot\"", await NextText(ws));
        await ws.SendAsync(Encoding.UTF8.GetBytes("{\"type\":\"input\",\"data\":\"hi\"}"), WebSocketMessageType.Text, true, CancellationToken.None);
        var deadline = DateTime.UtcNow.AddSeconds(5);
        while (host.Received.IsEmpty && DateTime.UtcNow < deadline) await Task.Delay(20);
        Assert.Equal("{\"type\":\"input\",\"data\":\"hi\"}", host.Received.Single());
        await ws.CloseAsync(WebSocketCloseStatus.NormalClosure, "", CancellationToken.None);
    }

    [Fact]
    public async Task A_phone_can_close_and_end_a_session_by_its_host_id()
    {
        string token = await PairAsync();
        using var c = Client(token);
        Assert.Equal(HttpStatusCode.NotImplemented, (await c.PostAsync("/sessions/abc123def456/end", null)).StatusCode);

        var ended = new List<string>();
        _server.EndSession = id => { ended.Add(id); return id == "abc123def456"; };
        Assert.Equal(HttpStatusCode.NoContent, (await c.PostAsync("/sessions/abc123def456/end", null)).StatusCode);
        Assert.Equal(HttpStatusCode.NotFound, (await c.PostAsync("/sessions/nosuchhost000/end", null)).StatusCode);
        Assert.Equal(HttpStatusCode.NotFound, (await c.PostAsync("/sessions/..%2Fx/end", null)).StatusCode);
        Assert.Equal(HttpStatusCode.NotFound, (await c.GetAsync("/sessions/abc123def456/end")).StatusCode);
        Assert.Equal(new[] { "abc123def456", "nosuchhost000" }, ended);

        using var anon = Client();
        Assert.Equal(HttpStatusCode.Unauthorized, (await anon.PostAsync("/sessions/abc123def456/end", null)).StatusCode);
        Assert.Equal(2, ended.Count);
    }

    [Fact]
    public async Task A_phone_can_start_a_session_and_read_folders_and_machine_load()
    {
        string token = await PairAsync();
        using var c = Client(token);
        var off = await c.PostAsync("/sessions", new StringContent("{\"provider\":\"claude\",\"cwd\":\"C:/x\"}", Encoding.UTF8, "application/json"));
        Assert.Equal(HttpStatusCode.NotImplemented, off.StatusCode);

        StartRequest? seen = null;
        _server.StartSession = r => { seen = r; return r.Provider == "agy" ? "newhost00001" : null; };
        _server.Folders = () => new() { "C:/home", "C:/x" };
        _server.Machine = () => new MachineLoad(12, 40, 51.2, 128.0, 3, DateTime.UtcNow);

        var created = await c.PostAsync("/sessions", new StringContent("{\"provider\":\"agy\",\"cwd\":\"C:/x\",\"name\":\"\",\"prompt\":\"hi\"}", Encoding.UTF8, "application/json"));
        Assert.Equal(HttpStatusCode.Created, created.StatusCode);
        Assert.Contains("\"hostId\":\"newhost00001\"", await created.Content.ReadAsStringAsync());
        Assert.Equal("agy", seen!.Provider);
        Assert.Equal("C:/x", seen.Cwd);
        Assert.Equal("hi", seen.Prompt);
        Assert.False(seen.Chat);

        // The app's "New Claude chat" sends the same request with chat set, as the app encodes it.
        var chat = await c.PostAsync("/sessions", new StringContent("{\"provider\":\"agy\",\"cwd\":\"\",\"name\":\"\",\"prompt\":\"\",\"chat\":true}", Encoding.UTF8, "application/json"));
        Assert.Equal(HttpStatusCode.Created, chat.StatusCode);
        Assert.True(seen.Chat);

        var refused = await c.PostAsync("/sessions", new StringContent("{\"provider\":\"vim\",\"cwd\":\"C:/x\"}", Encoding.UTF8, "application/json"));
        Assert.Equal(HttpStatusCode.BadRequest, refused.StatusCode);
        var garbage = await c.PostAsync("/sessions", new StringContent("nope", Encoding.UTF8, "application/json"));
        Assert.Equal(HttpStatusCode.BadRequest, garbage.StatusCode);

        using var anon = Client();
        Assert.Equal(HttpStatusCode.Unauthorized, (await anon.PostAsync("/sessions", new StringContent("{}", Encoding.UTF8, "application/json"))).StatusCode);

        var meta = JsonDocument.Parse(await c.GetStringAsync("/meta")).RootElement;
        Assert.Equal("C:/home", meta.GetProperty("folders")[0].GetString());
        Assert.Contains("Agy", meta.GetProperty("providers").EnumerateArray().Select(p => p.GetString()));
        Assert.Equal(12, meta.GetProperty("machine").GetProperty("cpuPercent").GetInt32());
        var lan = meta.GetProperty("lan");
        if (lan.ValueKind != JsonValueKind.Null)
            Assert.Matches($@"^http://\d+\.\d+\.\d+\.\d+:{_server.Port}$", lan.GetString());

        using var ws = new ClientWebSocket();
        await ws.ConnectAsync(Ws($"/events?token={token}"), CancellationToken.None).WaitAsync(TimeSpan.FromSeconds(10));
        var frame = JsonDocument.Parse(await NextText(ws)).RootElement;
        Assert.Equal(3, frame.GetProperty("machine").GetProperty("gpuPercent").GetInt32());
        await ws.CloseAsync(WebSocketCloseStatus.NormalClosure, "", CancellationToken.None);
    }

    [Fact]
    public async Task Admin_routes_need_the_admin_token()
    {
        using var anon = Client();
        Assert.Equal(HttpStatusCode.Unauthorized, (await anon.PostAsync("/admin/pair-code", new StringContent(""))).StatusCode);
        var quit = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);
        _server.QuitRequested += () => quit.TrySetResult();
        using var admin = Client();
        admin.DefaultRequestHeaders.Add("X-Admin-Token", "ADMINSECRET");
        var res = await admin.PostAsync("/admin/pair-code", new StringContent(""));
        Assert.Equal(HttpStatusCode.OK, res.StatusCode);
        using var doc = JsonDocument.Parse(await res.Content.ReadAsStringAsync());
        string code = doc.RootElement.GetProperty("code").GetString()!;
        Assert.NotNull(_devices.Redeem(code, "phone", DateTime.UtcNow));
        Assert.Equal(HttpStatusCode.OK, (await admin.GetAsync("/devices")).StatusCode);
        Assert.Equal(HttpStatusCode.NoContent, (await admin.PostAsync("/admin/quit", new StringContent(""))).StatusCode);
        await quit.Task.WaitAsync(TimeSpan.FromSeconds(5));
    }

    [Fact]
    public async Task A_server_without_a_desktop_listener_never_serves_desktop_routes()
    {
        Assert.Equal(0, _server.DesktopPort);
        using var admin = Client();
        admin.DefaultRequestHeaders.Add("X-Admin-Token", "ADMINSECRET");
        foreach (var path in new[] { "/desktop/snapshot", "/desktop/profiles", "/Desktop/snapshot" })
            Assert.Equal(HttpStatusCode.NotFound, (await admin.GetAsync(path)).StatusCode);
        Assert.Equal(HttpStatusCode.NotFound, (await admin.PostAsync("/desktop/read-all", new StringContent(""))).StatusCode);
        Assert.Equal(HttpStatusCode.OK, (await admin.GetAsync("/devices")).StatusCode);
    }

    [Fact]
    public void The_qr_payload_carries_address_port_and_code()
    {
        Assert.Equal("sessiondeck://pair?host=192.0.2.10&port=7420&code=ABCD2345", QrPayload.For("192.0.2.10", 7420, "ABCD2345"));
        string lan = QrPayload.LanAddress();
        Assert.True(lan.Length == 0 || System.Net.IPAddress.TryParse(lan, out _));
    }

    [Fact]
    public async Task The_loop_pushes_only_changes_and_slows_down_with_no_subscribers()
    {
        var builds = new Queue<List<CatalogEntry>>(new[]
        {
            new List<CatalogEntry> { _catalog[0] },
            new List<CatalogEntry> { _catalog[0] },
            new List<CatalogEntry> { _catalog[0] with { Name = "beta" } },
            new List<CatalogEntry> { _catalog[0] with { Name = "beta" } },
        });
        var waits = new List<TimeSpan>();
        int pushes = 0, subscribers = 1;
        using var cts = new CancellationTokenSource();
        var busy = TimeSpan.FromSeconds(5);
        var idle = TimeSpan.FromSeconds(30);
        string watched = "a";
        var loop = new CatalogLoop(
            () => builds.Count > 0 ? builds.Dequeue() : new List<CatalogEntry> { _catalog[0] with { Name = "beta" } },
            _ => pushes++, () => subscribers, busy, idle,
            (wait, _) => { waits.Add(wait); if (waits.Count == 2) subscribers = 0; if (waits.Count == 3) watched = "b"; if (waits.Count == 5) cts.Cancel(); return Task.CompletedTask; },
            () => watched);
        await loop.RunAsync(cts.Token);
        Assert.Equal(3, pushes);
        Assert.Equal(new[] { busy, busy, idle, idle, idle }, waits);
        Assert.Equal("beta", loop.Current.Single().Name);
    }

    [Fact]
    public async Task Swarm_board_and_member_routes_are_authenticated_read_only_and_scoped_to_the_hosts_swarm()
    {
        const string coord = "a1a1a1a1-0000-4000-8000-000000000001";
        const string worker = "b1b1b1b1-0000-4000-8000-000000000001";
        const string outsider = "e9e9e9e9-0000-4000-8000-000000000099";
        string brain = Path.Combine(_dir, "brain");
        string swarmDir = Path.Combine(brain, coord, ".system_generated", "swarm");
        string workerLogs = Path.Combine(brain, worker, ".system_generated", "logs");
        string outsiderLogs = Path.Combine(brain, outsider, ".system_generated", "logs");
        Directory.CreateDirectory(swarmDir);
        Directory.CreateDirectory(workerLogs);
        Directory.CreateDirectory(outsiderLogs);
        File.WriteAllText(Path.Combine(swarmDir, "members.json"), JsonSerializer.Serialize(new
        {
            title = "Phone swarm",
            members = new Dictionary<string, object>
            {
                ["worker"] = new { conversation_id = worker, role = "worker", wake_mode = "working", killed = false, model = "gemini-4-neon", last_read_seq = 0 },
            },
        }));
        File.WriteAllText(Path.Combine(swarmDir, "board.jsonl"),
            JsonSerializer.Serialize(new { seq = 1, agent = "coordinator", text = "@worker go", time = "2026-03-04 11:00:00" }) + "\n");
        File.WriteAllText(Path.Combine(workerLogs, "transcript.jsonl"),
            JsonSerializer.Serialize(new { step_index = 0, type = "PLANNER_RESPONSE", created_at = "2026-03-04T10:00:00Z", content = "Working on it.", tool_calls = Array.Empty<object>() }) + "\n");
        File.WriteAllText(Path.Combine(outsiderLogs, "transcript.jsonl"),
            JsonSerializer.Serialize(new { step_index = 0, type = "USER_INPUT", created_at = "2026-03-04T10:00:00Z", content = "private" }) + "\n");

        _server.SwarmDisk = new AgyDisk(brain);
        _hosts["agy1"] = new HostRecord { Id = "agy1", Provider = "Agy", SessionId = coord, Kind = ChatStream.Kind, Protocol = 4, Port = 1, Token = "x" };
        _hosts["cl1"] = new HostRecord { Id = "cl1", Provider = "Claude", SessionId = coord, Kind = ChatStream.Kind, Protocol = 4, Port = 1, Token = "x" };

        using var anon = Client();
        Assert.Equal(HttpStatusCode.Unauthorized, (await anon.GetAsync("/sessions/agy1/swarm")).StatusCode);
        Assert.Equal(HttpStatusCode.Unauthorized, (await anon.GetAsync($"/sessions/agy1/swarm/member?conversation={worker}")).StatusCode);

        string token = await PairAsync();
        using var c = Client(token);
        Assert.Equal(HttpStatusCode.MethodNotAllowed, (await c.PostAsync("/sessions/agy1/swarm", new StringContent(""))).StatusCode);
        Assert.Equal(HttpStatusCode.NotFound, (await c.GetAsync("/sessions/cl1/swarm")).StatusCode);
        Assert.Equal(HttpStatusCode.NotFound, (await c.GetAsync("/sessions/missing/swarm")).StatusCode);

        var boardRes = await c.GetAsync("/sessions/agy1/swarm");
        Assert.Equal(HttpStatusCode.OK, boardRes.StatusCode);
        using var boardDoc = JsonDocument.Parse(await boardRes.Content.ReadAsStringAsync());
        Assert.Equal("Phone swarm", boardDoc.RootElement.GetProperty("title").GetString());
        string etag = boardDoc.RootElement.GetProperty("etag").GetString()!;

        using var unchanged = JsonDocument.Parse(await c.GetStringAsync($"/sessions/agy1/swarm?etag={Uri.EscapeDataString(etag)}"));
        Assert.True(unchanged.RootElement.GetProperty("unchanged").GetBoolean());

        var memRes = await c.GetAsync($"/sessions/agy1/swarm/member?conversation={worker}");
        Assert.Equal(HttpStatusCode.OK, memRes.StatusCode);
        Assert.Contains("Working on it.", await memRes.Content.ReadAsStringAsync());
        Assert.Equal(HttpStatusCode.NotFound, (await c.GetAsync($"/sessions/agy1/swarm/member?conversation={outsider}")).StatusCode);
    }

    [Fact]
    public async Task Mcp_routes_are_authenticated_scoped_to_agy_hosts_and_mutate_config()
    {
        string mcpDir = Path.Combine(_dir, "mcp-root");
        string repo = Path.Combine(_dir, "mcp-ws");
        Directory.CreateDirectory(repo);
        _server.McpPaths = new AgyMcpPaths(
            GlobalConfig: Path.Combine(mcpDir, "config", "mcp_config.json"),
            GlobalPluginsDir: Path.Combine(mcpDir, "config", "plugins"),
            AppDataDir: Path.Combine(mcpDir, "antigravity-cli"));
        _server.McpProbe = (url, _) => Task.FromResult(new McpProbeResult(url.Contains("suno") ? 401 : 200, true, ""));

        _hosts["agy2"] = new HostRecord { Id = "agy2", Provider = "Agy", Cwd = repo, Kind = ChatStream.Kind, Protocol = 4, Port = 1, Token = "x" };
        _hosts["cl2"] = new HostRecord { Id = "cl2", Provider = "Claude", Cwd = repo, Kind = ChatStream.Kind, Protocol = 4, Port = 1, Token = "x" };

        using var anon = Client();
        Assert.Equal(HttpStatusCode.Unauthorized, (await anon.GetAsync("/sessions/agy2/mcp")).StatusCode);
        Assert.Equal(HttpStatusCode.Unauthorized, (await anon.PostAsync("/sessions/agy2/mcp", new StringContent("{}", Encoding.UTF8, "application/json"))).StatusCode);

        string token = await PairAsync();
        using var c = Client(token);
        Assert.Equal(HttpStatusCode.NotFound, (await c.GetAsync("/sessions/cl2/mcp")).StatusCode);
        Assert.Equal(HttpStatusCode.MethodNotAllowed, (await c.DeleteAsync("/sessions/agy2/mcp")).StatusCode);

        var addPayload = JsonSerializer.Serialize(new { action = "add", name = "suno", scope = "global", transport = "http", url = "https://api.suno.com/mcp" });
        var addRes = await c.PostAsync("/sessions/agy2/mcp", new StringContent(addPayload, Encoding.UTF8, "application/json"));
        Assert.Equal(HttpStatusCode.OK, addRes.StatusCode);
        using (var doc = JsonDocument.Parse(await addRes.Content.ReadAsStringAsync()))
        {
            var suno = doc.RootElement.GetProperty("servers")[0];
            Assert.Equal("suno", suno.GetProperty("name").GetString());
            Assert.Equal("needs_auth", suno.GetProperty("status").GetString());
        }

        var badRes = await c.PostAsync("/sessions/agy2/mcp", new StringContent("{\"action\":\"toggle\",\"name\":\"missing\"}", Encoding.UTF8, "application/json"));
        Assert.Equal(HttpStatusCode.BadRequest, badRes.StatusCode);

        var getRes = await c.GetAsync("/sessions/agy2/mcp?probe=0");
        Assert.Equal(HttpStatusCode.OK, getRes.StatusCode);
        Assert.Contains("https://api.suno.com/mcp", await getRes.Content.ReadAsStringAsync());
    }

    [Fact]
    public async Task CatalogLoop_wake_cuts_the_idle_wait_short()
    {
        int ticks = 0;
        var waiting = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);
        var secondTick = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);
        using var cts = new CancellationTokenSource();
        var loop = new CatalogLoop(
            () =>
            {
                if (Interlocked.Increment(ref ticks) >= 2) secondTick.TrySetResult();
                return new List<CatalogEntry> { _catalog[0] with { Name = $"tick-{ticks}" } };
            },
            _ => { },
            () => 0,
            busy: TimeSpan.FromSeconds(5),
            idle: TimeSpan.FromMinutes(10),
            delay: (_, token) =>
            {
                waiting.TrySetResult();
                return Task.Delay(TimeSpan.FromMinutes(10), token);
            });

        var run = loop.RunAsync(cts.Token);
        await waiting.Task.WaitAsync(TimeSpan.FromSeconds(5));
        loop.Wake();
        await secondTick.Task.WaitAsync(TimeSpan.FromSeconds(5));
        cts.Cancel();
        await run.WaitAsync(TimeSpan.FromSeconds(5));
        Assert.True(ticks >= 2);
    }
}
