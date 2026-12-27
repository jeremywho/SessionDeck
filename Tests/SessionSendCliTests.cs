using System.IO;
using System.Net;
using System.Net.Sockets;
using System.Net.WebSockets;
using System.Text;
using System.Text.Json;
using SessionDeck.Gateway;
using SessionDeck.Host;
using Xunit;

namespace SessionDeck.Tests;

public class SessionSendCliTests
{
    static HostRecord Host(string id, string title, string provider = "Agy", string sessionId = "", string cwd = @"C:\Users\Jeremy", bool exited = false, bool chat = true) =>
        new()
        {
            Id = id,
            Title = title,
            Provider = provider,
            SessionId = sessionId,
            Cwd = cwd,
            Kind = chat ? ChatStream.Kind : "",
            StartedAt = DateTime.UtcNow,
            ExitCode = exited ? 0u : null,
            ExitedAt = exited ? DateTime.UtcNow : null,
        };

    [Fact]
    public void ParseSend_supports_target_and_message_sources_and_rejects_invalid_combinations()
    {
        var (r1, e1) = SessionSendCli.ParseSend(new[] { "--host", "abc123", "--message", "check status" });
        Assert.Null(e1);
        Assert.Equal(("abc123", "", "", "check status", true), (r1!.HostId, r1.SessionId, r1.Title, r1.Message, r1.PressEnter));

        var (r2, e2) = SessionSendCli.ParseSend(new[] { "--title", "space sandbox", "--prompt-file", "msg.txt", "--no-enter" }, readFile: p => p == "msg.txt" ? "line1\nline2\n" : throw new FileNotFoundException());
        Assert.Null(e2);
        Assert.Equal(("", "", "space sandbox", "line1\nline2", false), (r2!.HostId, r2.SessionId, r2.Title, r2.Message, r2.PressEnter));

        var (r3, e3) = SessionSendCli.ParseSend(new[] { "--session", "5991d3a7-7c0b-42e5-8aca-d44424d92e6e", "--message-stdin" }, readStdin: () => "  keep going  ");
        Assert.Null(e3);
        Assert.Equal(("5991d3a7-7c0b-42e5-8aca-d44424d92e6e", "keep going"), (r3!.SessionId, r3.Message));

        Assert.Contains("specify one of --host", SessionSendCli.ParseSend(new[] { "--message", "hi" }).Error);
        Assert.Contains("only one of --host", SessionSendCli.ParseSend(new[] { "--host", "a", "--title", "b", "--message", "hi" }).Error);
        Assert.Contains("specify one of --message", SessionSendCli.ParseSend(new[] { "--host", "a" }).Error);
        Assert.Contains("only one of --message", SessionSendCli.ParseSend(new[] { "--host", "a", "--message", "x", "--message-stdin" }, readStdin: () => "y").Error);
        Assert.Contains("cannot be empty", SessionSendCli.ParseSend(new[] { "--host", "a", "--message", "   " }).Error);
        Assert.Contains("unknown option", SessionSendCli.ParseSend(new[] { "--host", "a", "--bogus" }).Error);
    }

    [Fact]
    public void ParseRename_and_RenameAsked_validate_arguments_and_slash_commands()
    {
        var (r1, e1) = SessionSendCli.ParseRename(new[] { "--host", "abc", "--title", "  New\nName  " });
        Assert.Null(e1);
        Assert.Equal(("abc", "New Name"), (r1!.HostId, r1.Name));

        var (r2, e2) = SessionSendCli.ParseRename(new[] { "--session", "sid-1", "--to", "Ship it" });
        Assert.Null(e2);
        Assert.Equal(("sid-1", "Ship it"), (r2!.SessionId, r2.Name));

        var (r3, e3) = SessionSendCli.ParseRename(new[] { "--match", "old", "Positional Name" });
        Assert.Null(e3);
        Assert.Equal(("old", "Positional Name"), (r3!.MatchTitle, r3.Name));

        Assert.Contains("specify one of --host", SessionSendCli.ParseRename(new[] { "--title", "x" }).Error);
        Assert.Contains("only one of --host", SessionSendCli.ParseRename(new[] { "--host", "a", "--session", "b", "--title", "x" }).Error);
        Assert.Contains("specify a new name", SessionSendCli.ParseRename(new[] { "--host", "a" }).Error);
        Assert.Contains("only one new name", SessionSendCli.ParseRename(new[] { "--host", "a", "--title", "x", "--to", "y" }).Error);
        Assert.Contains("cannot be empty", SessionSendCli.ParseRename(new[] { "--host", "a", "--title", "   " }).Error);
        Assert.Contains("cannot be empty", SessionSendCli.ParseRename(new[] { "--host", "", "--title", "x" }).Error);
        Assert.Contains("cannot be empty", SessionSendCli.ParseRename(new[] { "--session", "  ", "--title", "x" }).Error);
        Assert.Contains("cannot be empty", SessionSendCli.ParseRename(new[] { "--match", " ", "--title", "x" }).Error);

        Assert.Equal("ship the thing", SessionSendCli.RenameAsked("/rename ship the thing"));
        Assert.Equal("ship the thing", SessionSendCli.RenameAsked("  /rename   ship \n  the\tthing  "));
        Assert.Equal("", SessionSendCli.RenameAsked("/rename"));
        Assert.Null(SessionSendCli.RenameAsked("/renamed it"));
        Assert.Null(SessionSendCli.RenameAsked("please /rename this"));
    }

    [Fact]
    public void ResolveTarget_matches_host_session_and_unambiguous_title_and_refuses_ambiguity()
    {
        var hosts = new[]
        {
            Host("h1", "Space Sandbox", "Agy", "sid-1"),
            Host("h2", "Space Sandbox Docs", "Claude", "sid-2"),
            Host("h3", "Auth Refactor", "Codex", "sid-3"),
            Host("h4", "Space Sandbox", "Agy", "sid-4", exited: true),
        };

        var (byHost, e1) = SessionSendCli.ResolveTarget(hosts, new SessionSendCli.SendRequest("H2", "", "", "hi", true));
        Assert.Null(e1);
        Assert.Equal("h2", byHost!.Id);

        var (bySession, e2) = SessionSendCli.ResolveTarget(hosts, new SessionSendCli.SendRequest("", "SID-3", "", "hi", true));
        Assert.Null(e2);
        Assert.Equal("h3", bySession!.Id);

        // Exact title wins over substring match, and exited duplicate is ignored.
        var (exactTitle, e3) = SessionSendCli.ResolveTarget(hosts, new SessionSendCli.SendRequest("", "", "space sandbox", "hi", true));
        Assert.Null(e3);
        Assert.Equal("h1", exactTitle!.Id);

        // Unique substring match works.
        var (subTitle, e4) = SessionSendCli.ResolveTarget(hosts, new SessionSendCli.SendRequest("", "", "refactor", "hi", true));
        Assert.Null(e4);
        Assert.Equal("h3", subTitle!.Id);

        // Ambiguous substring fails with both candidates named.
        var (ambig, e5) = SessionSendCli.ResolveTarget(hosts, new SessionSendCli.SendRequest("", "", "space", "hi", true));
        Assert.Null(ambig);
        Assert.Contains("ambiguous", e5);
        Assert.Contains("h1", e5);
        Assert.Contains("h2", e5);

        // Exited host is not matched by hostId.
        var (dead, e6) = SessionSendCli.ResolveTarget(hosts, new SessionSendCli.SendRequest("h4", "", "", "hi", true));
        Assert.Null(dead);
        Assert.Contains("no live session", e6);
    }

    [Fact]
    public void FilterHosts_applies_provider_cwd_title_and_exited_filters()
    {
        var hosts = new[]
        {
            Host("h1", "Alpha", "Agy", cwd: @"C:\Repos\App"),
            Host("h2", "Beta", "Claude", cwd: @"C:\Repos\App"),
            Host("h3", "Alpha", "Agy", cwd: @"C:\Users\Jeremy", exited: true),
        };

        Assert.Equal(new[] { "h1" }, SessionSendCli.FilterHosts(hosts, new SessionSendCli.ListQuery("agy", @"C:\Repos", "alp", false)).Select(h => h.Id));
        Assert.Equal(2, SessionSendCli.FilterHosts(hosts, new SessionSendCli.ListQuery("agy", "", "", true)).Count);
    }

    [Fact]
    public async Task SendToHostAsync_delivers_chat_user_line_and_terminal_input_over_websocket()
    {
        var (chatPort, chatReceived, chatServer) = StartWsEchoHost("tok-chat");
        try
        {
            var chatHost = Host("h-chat", "Chat", chat: true);
            chatHost.Port = chatPort;
            chatHost.Token = "tok-chat";
            await SessionSendCli.SendToHostAsync(chatHost, "follow up\nline 2", pressEnter: true, CancellationToken.None, enterDelayMs: 0);
            var frames = await chatReceived;
            var msg = Assert.Single(frames);
            using var doc = JsonDocument.Parse(msg);
            Assert.Equal("input", doc.RootElement.GetProperty("type").GetString());
            string data = doc.RootElement.GetProperty("data").GetString()!;
            Assert.EndsWith("\n", data);
            using var lineDoc = JsonDocument.Parse(data.TrimEnd('\n'));
            Assert.Equal("user", lineDoc.RootElement.GetProperty("type").GetString());
            Assert.Equal("follow up\nline 2", lineDoc.RootElement.GetProperty("message").GetProperty("content").GetString());
        }
        finally { chatServer.Stop(); }

        var (ptyPort, ptyReceived, ptyServer) = StartWsEchoHost("tok-pty");
        try
        {
            var ptyHost = Host("h-pty", "Term", chat: false);
            ptyHost.Port = ptyPort;
            ptyHost.Token = "tok-pty";
            await SessionSendCli.SendToHostAsync(ptyHost, "line1\r\nline2", pressEnter: true, CancellationToken.None, enterDelayMs: 0);
            var frames = await ptyReceived;
            Assert.Equal(2, frames.Count);
            Assert.Equal("line1 line2", JsonDocument.Parse(frames[0]).RootElement.GetProperty("data").GetString());
            Assert.Equal("\r", JsonDocument.Parse(frames[1]).RootElement.GetProperty("data").GetString());
        }
        finally { ptyServer.Stop(); }
    }

    [Fact]
    public async Task RenameHostAsync_sends_rename_frame_and_reads_host_confirmation_or_error()
    {
        var (okPort, okReceived, okServer) = StartWsRenameHost("tok-ren", accept: true, replyName: "My Tab", error: "");
        try
        {
            var chatHost = Host("h-ren", "Old", chat: true);
            chatHost.Port = okPort;
            chatHost.Token = "tok-ren";
            string actual = await SessionSendCli.RenameHostAsync(chatHost, "My Tab", CancellationToken.None);
            Assert.Equal("My Tab", actual);
            var frame = Assert.Single(await okReceived);
            using var doc = JsonDocument.Parse(frame);
            Assert.Equal("rename", doc.RootElement.GetProperty("type").GetString());
            Assert.Equal("cli-rename", doc.RootElement.GetProperty("request").GetString());
            Assert.Equal("My Tab", doc.RootElement.GetProperty("name").GetString());
        }
        finally { okServer.Stop(); }

        var (errPort, _, errServer) = StartWsRenameHost("tok-err", accept: false, replyName: "", error: "There is no conversation to name yet.");
        try
        {
            var chatHost = Host("h-err", "Old", chat: true);
            chatHost.Port = errPort;
            chatHost.Token = "tok-err";
            var ex = await Assert.ThrowsAsync<InvalidOperationException>(() => SessionSendCli.RenameHostAsync(chatHost, "Too Soon", CancellationToken.None));
            Assert.Contains("There is no conversation to name yet.", ex.Message);
        }
        finally { errServer.Stop(); }
    }

    static (int Port, Task<List<string>> Received, TcpListener Listener) StartWsRenameHost(string expectedToken, bool accept, string replyName, string error)
    {
        var listener = new TcpListener(IPAddress.Loopback, 0);
        listener.Start();
        int port = ((IPEndPoint)listener.LocalEndpoint).Port;
        var received = Task.Run(async () =>
        {
            var list = new List<string>();
            using var tcp = await listener.AcceptTcpClientAsync();
            using var stream = tcp.GetStream();
            var headerBytes = new MemoryStream();
            var b = new byte[1];
            while (await stream.ReadAsync(b) == 1)
            {
                headerBytes.WriteByte(b[0]);
                var buf = headerBytes.GetBuffer();
                int len = (int)headerBytes.Length;
                if (len >= 4 && buf[len - 4] == '\r' && buf[len - 3] == '\n' && buf[len - 2] == '\r' && buf[len - 1] == '\n') break;
            }
            string req = Encoding.ASCII.GetString(headerBytes.ToArray());
            var lines = req.Split("\r\n");
            string path = lines[0].Split(' ')[1];
            var query = MiniHttp.ParseQuery(path);
            Assert.Equal(expectedToken, query["token"]);
            string key = lines.First(l => l.StartsWith("Sec-WebSocket-Key:", StringComparison.OrdinalIgnoreCase))[18..].Trim();
            string acceptKey = MiniHttp.AcceptKey(key);
            await MiniHttp.WriteAscii(stream, $"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {acceptKey}\r\n\r\n");
            using var ws = WebSocket.CreateFromStream(stream, new WebSocketCreationOptions { IsServer = true });
            await ws.SendAsync(Encoding.UTF8.GetBytes("""{"type":null,"request":1}"""), WebSocketMessageType.Text, true, CancellationToken.None);
            var inbuf = new byte[8192];
            var ms = new MemoryStream();
            while (ws.State == WebSocketState.Open)
            {
                var r = await ws.ReceiveAsync(inbuf, CancellationToken.None);
                if (r.MessageType == WebSocketMessageType.Close)
                {
                    await ws.CloseOutputAsync(WebSocketCloseStatus.NormalClosure, "ok", CancellationToken.None);
                    break;
                }
                ms.Write(inbuf, 0, r.Count);
                if (!r.EndOfMessage) continue;
                string frame = Encoding.UTF8.GetString(ms.ToArray());
                ms.SetLength(0);
                list.Add(frame);
                using var doc = JsonDocument.Parse(frame);
                if (doc.RootElement.TryGetProperty("type", out var t) && t.GetString() == "rename")
                {
                    string reqId = doc.RootElement.GetProperty("request").GetString() ?? "";
                    string reply = accept
                        ? JsonSerializer.Serialize(new { type = "renamed", request = reqId, ok = true, name = replyName })
                        : JsonSerializer.Serialize(new { type = "renamed", request = reqId, ok = false, error });
                    await ws.SendAsync(Encoding.UTF8.GetBytes(reply), WebSocketMessageType.Text, true, CancellationToken.None);
                }
            }
            return list;
        });
        return (port, received, listener);
    }

    static (int Port, Task<List<string>> Received, TcpListener Listener) StartWsEchoHost(string expectedToken)
    {
        var listener = new TcpListener(IPAddress.Loopback, 0);
        listener.Start();
        int port = ((IPEndPoint)listener.LocalEndpoint).Port;
        var received = Task.Run(async () =>
        {
            var list = new List<string>();
            using var tcp = await listener.AcceptTcpClientAsync();
            using var stream = tcp.GetStream();
            var headerBytes = new MemoryStream();
            var b = new byte[1];
            while (await stream.ReadAsync(b) == 1)
            {
                headerBytes.WriteByte(b[0]);
                var buf = headerBytes.GetBuffer();
                int len = (int)headerBytes.Length;
                if (len >= 4 && buf[len - 4] == '\r' && buf[len - 3] == '\n' && buf[len - 2] == '\r' && buf[len - 1] == '\n') break;
            }
            string req = Encoding.ASCII.GetString(headerBytes.ToArray());
            var lines = req.Split("\r\n");
            string path = lines[0].Split(' ')[1];
            var query = MiniHttp.ParseQuery(path);
            Assert.Equal(expectedToken, query["token"]);
            Assert.Equal("1", query["passive"]);
            string key = lines.First(l => l.StartsWith("Sec-WebSocket-Key:", StringComparison.OrdinalIgnoreCase))[18..].Trim();
            string accept = MiniHttp.AcceptKey(key);
            await MiniHttp.WriteAscii(stream, $"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n");
            using var ws = WebSocket.CreateFromStream(stream, new WebSocketCreationOptions { IsServer = true });
            var inbuf = new byte[8192];
            var ms = new MemoryStream();
            while (ws.State == WebSocketState.Open)
            {
                var r = await ws.ReceiveAsync(inbuf, CancellationToken.None);
                if (r.MessageType == WebSocketMessageType.Close)
                {
                    await ws.CloseOutputAsync(WebSocketCloseStatus.NormalClosure, "ok", CancellationToken.None);
                    break;
                }
                ms.Write(inbuf, 0, r.Count);
                if (!r.EndOfMessage) continue;
                list.Add(Encoding.UTF8.GetString(ms.ToArray()));
                ms.SetLength(0);
            }
            return list;
        });
        return (port, received, listener);
    }
}
