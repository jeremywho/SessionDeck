using System.Net;
using System.Net.Sockets;
using System.Net.WebSockets;
using System.Text;
using SessionDeck.Gateway;
using Xunit;

namespace SessionDeck.Tests;

public class AttachRelayTests
{
    /// <summary>A phone-side socket pair: the server end goes to the relay, the client end is the test's phone.</summary>
    static async Task<(WebSocket Server, ClientWebSocket Phone, TcpListener Listener)> PhonePair()
    {
        var listener = new TcpListener(IPAddress.Loopback, 0);
        listener.Start();
        var phone = new ClientWebSocket();
        var connect = phone.ConnectAsync(new Uri($"ws://127.0.0.1:{((IPEndPoint)listener.LocalEndpoint).Port}/"), CancellationToken.None);
        var tcp = await listener.AcceptTcpClientAsync();
        Keep.Add(tcp);
        var stream = tcp.GetStream();
        var r = (await MiniHttp.ReadRequest(stream))!;
        await MiniHttp.WriteUpgrade(stream, r.WebSocketKey);
        var server = WebSocket.CreateFromStream(stream, new WebSocketCreationOptions { IsServer = true });
        await connect;
        return (server, phone, listener);
    }

    static readonly List<TcpClient> Keep = new();

    static Task Send(WebSocket ws, string text) => ws.SendAsync(Encoding.UTF8.GetBytes(text), WebSocketMessageType.Text, true, CancellationToken.None);

    static async Task<(WebSocketMessageType Type, byte[] Data)> Receive(WebSocket ws)
    {
        var buf = new byte[65536];
        var r = await ws.ReceiveAsync(buf, CancellationToken.None).WaitAsync(TimeSpan.FromSeconds(10));
        return (r.MessageType, buf[..r.Count]);
    }

    [Fact]
    public async Task Only_input_reaches_the_host()
    {
        await using var host = new FakeHost();
        var (server, phone, listener) = await PhonePair();
        using var cts = new CancellationTokenSource();
        var relay = AttachRelay.RunAsync(server, host.Record, 0, cts.Token);
        await host.Connected.WaitAsync(TimeSpan.FromSeconds(10));
        var snapshot = await Receive(phone);
        Assert.Equal(WebSocketMessageType.Text, snapshot.Type);

        await Send(phone, "{\"type\":\"resize\",\"cols\":10,\"rows\":5}");
        await Send(phone, "{\"type\":\"kill\"}");
        await Send(phone, "not json");
        await phone.SendAsync(new byte[] { 1, 2, 3 }, WebSocketMessageType.Binary, true, CancellationToken.None);
        await Send(phone, "{\"type\":\"input\",\"data\":\"ls\\r\"}");
        await Send(phone, "{\"type\":\"input\"}");
        var deadline = DateTime.UtcNow.AddSeconds(5);
        while (host.Received.IsEmpty && DateTime.UtcNow < deadline) await Task.Delay(20);
        await Task.Delay(300);
        Assert.Equal(new[] { "{\"type\":\"input\",\"data\":\"ls\\r\"}" }, host.Received.ToArray());

        await phone.CloseAsync(WebSocketCloseStatus.NormalClosure, "", CancellationToken.None);
        await relay.WaitAsync(TimeSpan.FromSeconds(10));
        listener.Stop();
    }

    [Fact]
    public async Task The_after_sequence_is_passed_to_the_host_and_frames_come_back_in_order()
    {
        await using var host = new FakeHost();
        host.Script.Add((false, new byte[] { 65, 66 }));
        host.Script.Add((false, new byte[] { 67 }));
        var (server, phone, listener) = await PhonePair();
        using var cts = new CancellationTokenSource();
        var relay = AttachRelay.RunAsync(server, host.Record, 4096, cts.Token);

        string target = await host.Target.WaitAsync(TimeSpan.FromSeconds(10));
        Assert.StartsWith("/attach?token=FAKETOKEN&after=4096", target);
        Assert.Contains("&passive=1", target);

        var first = await Receive(phone);
        Assert.Equal(WebSocketMessageType.Text, first.Type);
        Assert.Contains("\"cols\":120", Encoding.UTF8.GetString(first.Data));
        var second = await Receive(phone);
        Assert.Equal(WebSocketMessageType.Binary, second.Type);
        Assert.Equal(new byte[] { 65, 66 }, second.Data);
        var third = await Receive(phone);
        Assert.Equal(new byte[] { 67 }, third.Data);

        cts.Cancel();
        await relay.WaitAsync(TimeSpan.FromSeconds(10));
        listener.Stop();
    }

    [Fact]
    public async Task Closing_either_side_closes_the_other()
    {
        await using (var host = new FakeHost())
        {
            var (server, phone, listener) = await PhonePair();
            var relay = AttachRelay.RunAsync(server, host.Record, 0, CancellationToken.None);
            await host.Connected.WaitAsync(TimeSpan.FromSeconds(10));
            await phone.CloseAsync(WebSocketCloseStatus.NormalClosure, "", CancellationToken.None);
            await host.ClientClosed.WaitAsync(TimeSpan.FromSeconds(5));
            await relay.WaitAsync(TimeSpan.FromSeconds(10));
            listener.Stop();
        }
        await using (var host = new FakeHost())
        {
            var (server, phone, listener) = await PhonePair();
            var relay = AttachRelay.RunAsync(server, host.Record, 0, CancellationToken.None);
            await host.Connected.WaitAsync(TimeSpan.FromSeconds(10));
            await Receive(phone);
            await host.CloseAsync();
            var closing = await Receive(phone);
            Assert.Equal(WebSocketMessageType.Close, closing.Type);
            await relay.WaitAsync(TimeSpan.FromSeconds(10));
            listener.Stop();
        }
    }

    [Theory]
    [InlineData("{\"type\":\"input\",\"data\":\"x\"}", true)]
    [InlineData("{\"type\":\"input\",\"data\":\"\"}", true)]
    [InlineData("{\"type\":\"input\"}", false)]
    [InlineData("{\"type\":\"resize\",\"cols\":1,\"rows\":1}", false)]
    [InlineData("{\"type\":\"kill\"}", false)]
    [InlineData("{\"type\":\"history\",\"request\":\"q1\",\"before\":120}", true)]
    [InlineData("{\"type\":\"history\",\"request\":\"q2\",\"uuid\":\"abc-1\"}", true)]
    [InlineData("{\"type\":\"sessions\",\"request\":\"q3\"}", true)]
    [InlineData("{\"type\":\"resume\",\"request\":\"q4\",\"session\":\"11111111-1111-4111-8111-111111111111\"}", true)]
    [InlineData("{\"type\":\"rename\",\"request\":\"n1\",\"name\":\"named from a phone\"}", true)]
    [InlineData("{\"type\":\"commands\",\"request\":\"c1\"}", true)]
    [InlineData("{\"type\":\"mcp\",\"request\":\"m1\",\"action\":\"list\"}", true)]
    [InlineData("{\"type\":\"fork\",\"request\":\"f1\",\"messageId\":\"msg-1\",\"turnId\":\"t-1\"}", true)]
    [InlineData("{\"type\":\"rewind\",\"request\":\"r1\",\"messageId\":\"msg-1\",\"dryRun\":true}", true)]
    [InlineData("{\"type\":\"task_action\",\"request\":\"k1\",\"action\":\"stop\",\"taskId\":\"task-1\"}", true)]
    [InlineData("{\"type\":\"set_cwd\",\"request\":\"d1\",\"path\":\"C:\\\\Repos\"}", true)]
    [InlineData("{\"type\":\"btw\",\"request\":\"b1\",\"question\":\"what changed?\"}", true)]
    [InlineData("{\"type\":\"MCP\"}", false)]
    [InlineData("{\"type\":\"btw \"}", false)]
    [InlineData("{\"type\":\"resize\",\"cols\":80,\"rows\":24}", false)]
    [InlineData("{\"type\":\"kill\",\"request\":\"x\"}", false)]
    [InlineData("{\"type\":\"input\",\"data\":7}", false)]
    [InlineData("{\"type\":\"input\",\"data\":null}", false)]
    [InlineData("{\"type\":\"btw\"", false)]
    [InlineData("{\"kind\":\"btw\"}", false)]
    [InlineData("\"btw\"", false)]
    [InlineData("", false)]
    [InlineData("{\"type\":7}", false)]
    [InlineData("[]", false)]
    [InlineData("nope", false)]
    public void The_filter_lets_through_only_what_is_typed_and_a_request_to_read_earlier_conversation(string message, bool allowed) =>
        Assert.Equal(allowed, AttachRelay.AllowedTowardHost(Encoding.UTF8.GetBytes(message), WebSocketMessageType.Text));

    [Theory]
    [InlineData("{\"type\":\"input\",\"data\":\"x\"}")]
    [InlineData("{\"type\":\"btw\",\"request\":\"b1\",\"question\":\"q\"}")]
    [InlineData("{\"type\":\"fork\",\"request\":\"f1\"}")]
    public void A_binary_frame_never_reaches_the_host_whatever_it_holds(string message) =>
        Assert.False(AttachRelay.AllowedTowardHost(Encoding.UTF8.GetBytes(message), WebSocketMessageType.Binary));

    [Fact]
    public async Task Rev11_chat_requests_reach_the_host_while_resize_and_kill_do_not()
    {
        await using var host = new FakeHost();
        var (server, phone, listener) = await PhonePair();
        using var cts = new CancellationTokenSource();
        var relay = AttachRelay.RunAsync(server, host.Record, 0, cts.Token);
        await host.Connected.WaitAsync(TimeSpan.FromSeconds(10));
        await Receive(phone);

        var allowed = new[]
        {
            "{\"type\":\"mcp\",\"request\":\"m1\"}",
            "{\"type\":\"fork\",\"request\":\"f1\",\"messageId\":\"a\"}",
            "{\"type\":\"rewind\",\"request\":\"r1\",\"messageId\":\"a\",\"dryRun\":true}",
            "{\"type\":\"task_action\",\"request\":\"k1\",\"action\":\"stop\",\"taskId\":\"t\"}",
            "{\"type\":\"set_cwd\",\"request\":\"d1\",\"path\":\"C:\\\\x\"}",
            "{\"type\":\"btw\",\"request\":\"b1\",\"question\":\"q\"}",
        };
        await Send(phone, "{\"type\":\"resize\",\"cols\":10,\"rows\":5}");
        foreach (var m in allowed) await Send(phone, m);
        await Send(phone, "{\"type\":\"kill\"}");
        await phone.SendAsync(Encoding.UTF8.GetBytes("{\"type\":\"btw\",\"request\":\"bin\"}"), WebSocketMessageType.Binary, true, CancellationToken.None);
        await Send(phone, "{\"type\":\"input\",\"data\":\"end\"}");

        var deadline = DateTime.UtcNow.AddSeconds(5);
        while (host.Received.Count < allowed.Length + 1 && DateTime.UtcNow < deadline) await Task.Delay(20);
        await Task.Delay(300);
        Assert.Equal(allowed.Append("{\"type\":\"input\",\"data\":\"end\"}").ToArray(), host.Received.ToArray());

        await phone.CloseAsync(WebSocketCloseStatus.NormalClosure, "", CancellationToken.None);
        await relay.WaitAsync(TimeSpan.FromSeconds(10));
        listener.Stop();
    }

    [Fact]
    public void Large_chat_snapshot_trims_to_clean_line_boundary_with_history_anchor_and_exact_seq()
    {
        var sb = new StringBuilder();
        for (int i = 0; i < 20; i++)
            sb.Append($"{{\"type\":\"assistant\",\"uuid\":\"msg-{i}\",\"message\":{{\"role\":\"assistant\",\"content\":[{{\"type\":\"text\",\"text\":\"{new string('x', 80)}\"}}]}}}}\n");
        byte[] full = Encoding.UTF8.GetBytes(sb.ToString());
        long origStart = 1000, origEnd = origStart + full.Length;
        byte[] header = Encoding.UTF8.GetBytes($"{{\"type\":\"snapshot\",\"start\":{origStart},\"end\":{origEnd},\"kind\":\"chat\",\"chat\":10,\"earlier\":false,\"epoch\":1,\"cut\":false}}");

        var (outHeader, outBody) = AttachRelay.TrimChatSnapshot(header, origStart, origEnd, full, maxBytes: 400);
        using var doc = System.Text.Json.JsonDocument.Parse(outHeader);
        long newStart = doc.RootElement.GetProperty("start").GetInt64();
        long newEnd = doc.RootElement.GetProperty("end").GetInt64();
        Assert.Equal(origEnd, newEnd);
        Assert.Equal(origEnd - outBody.Length, newStart);
        Assert.True(outBody.Length <= 400 && outBody.Length > 0);
        Assert.True(doc.RootElement.GetProperty("earlier").GetBoolean());
        Assert.False(doc.RootElement.GetProperty("cut").GetBoolean());
        string trimmedText = Encoding.UTF8.GetString(outBody.Span);
        Assert.StartsWith("{\"type\":\"assistant\",\"uuid\":\"msg-", trimmedText);
        Assert.EndsWith("msg-19", trimmedText.Split("\"uuid\":\"")[^1].Split('"')[0]);
    }

    [Fact]
    public void Trimming_expands_past_subagent_tail_to_include_a_top_level_anchor()
    {
        var sb = new StringBuilder();
        sb.Append("{\"type\":\"user\",\"uuid\":\"top-1\",\"message\":{\"role\":\"user\",\"content\":\"old\"}}\n");
        sb.Append("{\"type\":\"assistant\",\"uuid\":\"top-2\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"tool_use\",\"id\":\"call-1\",\"name\":\"Agent\"}]}}\n");
        for (int i = 0; i < 6; i++)
            sb.Append($"{{\"type\":\"assistant\",\"uuid\":\"sub-{i}\",\"parent_tool_use_id\":\"call-1\",\"message\":{{\"role\":\"assistant\",\"content\":[{{\"type\":\"text\",\"text\":\"{new string('y', 60)}\"}}]}}}}\n");
        byte[] full = Encoding.UTF8.GetBytes(sb.ToString());
        long origStart = 0, origEnd = full.Length;
        byte[] header = Encoding.UTF8.GetBytes($"{{\"type\":\"snapshot\",\"start\":0,\"end\":{origEnd},\"kind\":\"chat\",\"chat\":10,\"earlier\":false,\"epoch\":1,\"cut\":false}}");

        var (outHeader, outBody) = AttachRelay.TrimChatSnapshot(header, origStart, origEnd, full, maxBytes: 250);
        string text = Encoding.UTF8.GetString(outBody.Span);
        Assert.StartsWith("{\"type\":\"assistant\",\"uuid\":\"top-2\"", text);
        Assert.DoesNotContain("\"top-1\"", text);
        using var doc = System.Text.Json.JsonDocument.Parse(outHeader);
        Assert.Equal(origEnd - outBody.Length, doc.RootElement.GetProperty("start").GetInt64());
        Assert.True(doc.RootElement.GetProperty("earlier").GetBoolean());
    }

    [Fact]
    public async Task Large_initial_chat_snapshot_is_trimmed_over_relay_but_incremental_reconnect_is_not()
    {
        var sb = new StringBuilder();
        for (int i = 0; i < 12; i++)
            sb.Append($"{{\"type\":\"assistant\",\"uuid\":\"m-{i}\",\"message\":{{\"role\":\"assistant\",\"content\":[{{\"type\":\"text\",\"text\":\"{new string('z', 80)}\"}}]}}}}\n");
        byte[] full = Encoding.UTF8.GetBytes(sb.ToString());

        // Initial attach (after=0): trimmed to maxChatSnapshotBytes=350
        await using (var host = new FakeHost())
        {
            host.Record.Kind = SessionDeck.Host.ChatStream.Kind;
            host.Script[0] = (true, Encoding.UTF8.GetBytes($"{{\"type\":\"snapshot\",\"start\":500,\"end\":{500 + full.Length},\"kind\":\"chat\",\"chat\":10,\"earlier\":false,\"epoch\":1,\"cut\":false}}"));
            host.Script.Add((false, full));
            var (server, phone, listener) = await PhonePair();
            using var cts = new CancellationTokenSource();
            var relay = AttachRelay.RunAsync(server, host.Record, 0, cts.Token, maxChatSnapshotBytes: 350);

            var f1 = await Receive(phone);
            var f2 = await Receive(phone);
            using var doc = System.Text.Json.JsonDocument.Parse(f1.Data);
            Assert.True(f2.Data.Length <= 350 && f2.Data.Length > 0);
            Assert.Equal(500 + full.Length - f2.Data.Length, doc.RootElement.GetProperty("start").GetInt64());
            Assert.True(doc.RootElement.GetProperty("earlier").GetBoolean());

            cts.Cancel();
            await relay.WaitAsync(TimeSpan.FromSeconds(10));
            listener.Stop();
        }

        // Incremental reconnect (after=500, start==after): NOT trimmed
        await using (var host = new FakeHost())
        {
            host.Record.Kind = SessionDeck.Host.ChatStream.Kind;
            host.Script[0] = (true, Encoding.UTF8.GetBytes($"{{\"type\":\"snapshot\",\"start\":500,\"end\":{500 + full.Length},\"kind\":\"chat\",\"chat\":10,\"earlier\":false,\"epoch\":1,\"cut\":false}}"));
            host.Script.Add((false, full));
            var (server, phone, listener) = await PhonePair();
            using var cts = new CancellationTokenSource();
            var relay = AttachRelay.RunAsync(server, host.Record, 500, cts.Token, maxChatSnapshotBytes: 350);

            var f1 = await Receive(phone);
            var f2 = await Receive(phone);
            using var doc = System.Text.Json.JsonDocument.Parse(f1.Data);
            Assert.Equal(full.Length, f2.Data.Length);
            Assert.Equal(500, doc.RootElement.GetProperty("start").GetInt64());
            Assert.False(doc.RootElement.GetProperty("earlier").GetBoolean());

            cts.Cancel();
            await relay.WaitAsync(TimeSpan.FromSeconds(10));
            listener.Stop();
        }
    }
}
