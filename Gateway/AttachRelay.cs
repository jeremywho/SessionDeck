using System.IO;
using System.Net.WebSockets;
using System.Text.Json;
using System.Text.Json.Nodes;
using SessionDeck.Host;

namespace SessionDeck.Gateway;

/// <summary>
/// A phone's view of one host: the host's attach stream relayed both ways. The phone may type, and
/// ask a chat host for earlier conversation; a <c>resize</c> would redraw the desktop pane and a
/// <c>kill</c> would end the session, so only <c>input</c> and <c>history</c> are forwarded and
/// every other message is dropped where it arrives.
/// </summary>
internal static class AttachRelay
{
    /// <summary>Cap initial chat snapshots sent to phones so opening a full 4 MB session stays fast over slow/remote links; older turns page in via <c>history</c>.</summary>
    internal const int DefaultMaxChatSnapshotBytes = 256 * 1024;

    sealed record PendingSnapshot(byte[] HeaderBytes, long Start, long End, int ExpectedLength);

    /// <summary>Phones attach as passive viewers: the page answers no terminal queries, so the host keeps answering them.</summary>
    public static Uri HostUri(HostRecord host, long after) =>
        new($"ws://127.0.0.1:{host.Port}/attach?token={Uri.EscapeDataString(host.Token)}&after={Math.Max(0, after)}&passive=1");

    public static Task RunAsync(WebSocket phone, HostRecord host, long after, CancellationToken ct, Func<(WebSocketCloseStatus Status, string Reason)>? closeReason = null) =>
        RunAsync(phone, host, after, ct, DefaultMaxChatSnapshotBytes, closeReason);

    internal static async Task RunAsync(WebSocket phone, HostRecord host, long after, CancellationToken ct, int maxChatSnapshotBytes, Func<(WebSocketCloseStatus Status, string Reason)>? closeReason = null)
    {
        using var hostWs = new ClientWebSocket();
        await hostWs.ConnectAsync(HostUri(host, after), ct);
        using var pumpCts = CancellationTokenSource.CreateLinkedTokenSource(ct);
        var phoneWrite = new SemaphoreSlim(1, 1);
        var hostWrite = new SemaphoreSlim(1, 1);
        var cancelTcs = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);
        using var cancelReg = ct.Register(() => cancelTcs.TrySetResult());
        var toPhone = PumpHostToPhone(hostWs, phone, Math.Max(0, after), maxChatSnapshotBytes, phoneWrite, pumpCts.Token);
        var toHost = Pump(phone, hostWs, forwardAll: false, hostWrite, pumpCts.Token);
        await Task.WhenAny(toPhone, toHost, cancelTcs.Task);
        pumpCts.Cancel();
        var (phoneStatus, phoneReason) = closeReason?.Invoke() ?? (WebSocketCloseStatus.NormalClosure, "relay ended");
        // Closing our side makes the peer answer with its own Close, which ends the other pump's
        // receive; cancelling that receive instead would abort the socket before the frame went out.
        if (await phoneWrite.WaitAsync(TimeSpan.FromSeconds(2)))
        {
            try { await CloseQuietly(phone, phoneStatus, phoneReason); }
            finally { phoneWrite.Release(); }
        }
        else
        {
            try { phone.Abort(); } catch { }
        }
        if (await hostWrite.WaitAsync(TimeSpan.FromSeconds(2)))
        {
            try { await CloseQuietly(hostWs, WebSocketCloseStatus.NormalClosure, "relay ended"); }
            finally { hostWrite.Release(); }
        }
        else
        {
            try { hostWs.Abort(); } catch { }
        }
        var drained = Task.WhenAll(toPhone, toHost);
        if (await Task.WhenAny(drained, Task.Delay(TimeSpan.FromSeconds(2), CancellationToken.None)) != drained)
        {
            try { phone.Abort(); } catch { }
            try { hostWs.Abort(); } catch { }
            await Task.WhenAny(drained, Task.Delay(TimeSpan.FromSeconds(1), CancellationToken.None));
        }
    }

    /// <summary>Whether a message from the phone may reach the host: a well-formed <c>input</c> or a chat request; never <c>resize</c> or <c>kill</c>.</summary>
    public static bool AllowedTowardHost(ReadOnlySpan<byte> message, WebSocketMessageType type)
    {
        if (type != WebSocketMessageType.Text) return false;
        try
        {
            using var doc = JsonDocument.Parse(message.ToArray());
            if (doc.RootElement.ValueKind != JsonValueKind.Object || !doc.RootElement.TryGetProperty("type", out var t) || t.ValueKind != JsonValueKind.String) return false;
            // Asking a chat host for earlier conversation changes nothing on the desktop: it only reads.
            // Requests a chat pane makes of its host: to read earlier conversation, to list the conversations in the folder, to move to one,
            // to name it, to have the agent read its commands again.
            if (t.GetString() is "history" or "sessions" or "resume" or "rename" or "commands") return true;
            if (t.GetString() is "mcp" or "fork" or "rewind" or "task_action" or "set_cwd" or "btw") return true;
            return t.GetString() == "input" && doc.RootElement.TryGetProperty("data", out var d) && d.ValueKind == JsonValueKind.String;
        }
        catch (JsonException) { return false; }
    }

    static async Task SendGuarded(WebSocket to, ReadOnlyMemory<byte> payload, WebSocketMessageType type, SemaphoreSlim gate, CancellationToken ct)
    {
        await gate.WaitAsync(ct);
        try
        {
            if (ct.IsCancellationRequested || to.State != WebSocketState.Open) return;
            using var writeTimeout = new CancellationTokenSource(MiniHttp.WriteTimeout);
            await to.SendAsync(payload, type, true, writeTimeout.Token);
        }
        finally { gate.Release(); }
    }

    static async Task PumpHostToPhone(WebSocket from, WebSocket to, long requestedAfter, int maxChatSnapshotBytes, SemaphoreSlim phoneWrite, CancellationToken ct)
    {
        var buf = new byte[32 * 1024];
        var msg = new MemoryStream();
        PendingSnapshot? pending = null;
        try
        {
            while (!ct.IsCancellationRequested && from.State == WebSocketState.Open)
            {
                WebSocketReceiveResult r;
                msg.SetLength(0);
                do
                {
                    r = await from.ReceiveAsync(buf, CancellationToken.None);
                    if (r.MessageType == WebSocketMessageType.Close) return;
                    msg.Write(buf, 0, r.Count);
                } while (!r.EndOfMessage);
                if (ct.IsCancellationRequested) return;
                var bytes = msg.ToArray();
                if (to.State != WebSocketState.Open) return;

                if (pending != null)
                {
                    if (r.MessageType == WebSocketMessageType.Binary && bytes.Length == pending.ExpectedLength)
                    {
                        var (header, body) = TrimChatSnapshot(pending.HeaderBytes, pending.Start, pending.End, bytes, maxChatSnapshotBytes);
                        pending = null;
                        await SendGuarded(to, header, WebSocketMessageType.Text, phoneWrite, ct);
                        if (to.State != WebSocketState.Open) return;
                        await SendGuarded(to, body, WebSocketMessageType.Binary, phoneWrite, ct);
                        continue;
                    }
                    await SendGuarded(to, pending.HeaderBytes, WebSocketMessageType.Text, phoneWrite, ct);
                    pending = null;
                    if (to.State != WebSocketState.Open) return;
                }

                if (r.MessageType == WebSocketMessageType.Text && maxChatSnapshotBytes > 0 &&
                    TryParseTrimmableChatSnapshot(bytes, requestedAfter, maxChatSnapshotBytes, out var parsed))
                {
                    pending = parsed;
                    continue;
                }

                await SendGuarded(to, bytes, r.MessageType, phoneWrite, ct);
            }
        }
        catch (OperationCanceledException) { }
        catch (WebSocketException) { }
        catch (IOException) { }
        catch (ObjectDisposedException) { }
        finally
        {
            if (pending != null && to.State == WebSocketState.Open && !ct.IsCancellationRequested)
            {
                try { await SendGuarded(to, pending.HeaderBytes, WebSocketMessageType.Text, phoneWrite, ct); } catch { }
            }
        }
    }

    static bool TryParseTrimmableChatSnapshot(byte[] headerBytes, long requestedAfter, int maxBytes, out PendingSnapshot? pending)
    {
        pending = null;
        if (headerBytes.Length == 0 || headerBytes[0] != (byte)'{') return false;
        try
        {
            using var doc = JsonDocument.Parse(headerBytes);
            var root = doc.RootElement;
            if (root.ValueKind != JsonValueKind.Object) return false;
            if (!root.TryGetProperty("type", out var t) || t.ValueKind != JsonValueKind.String || t.GetString() != "snapshot") return false;
            if (!root.TryGetProperty("kind", out var k) || k.ValueKind != JsonValueKind.String || k.GetString() != ChatStream.Kind) return false;
            if (!root.TryGetProperty("start", out var s) || !s.TryGetInt64(out long start)) return false;
            if (!root.TryGetProperty("end", out var e) || !e.TryGetInt64(out long end)) return false;
            if (requestedAfter > 0 && start == requestedAfter) return false;
            long len = end - start;
            if (len <= maxBytes || len > int.MaxValue) return false;
            pending = new PendingSnapshot(headerBytes, start, end, (int)len);
            return true;
        }
        catch (JsonException) { return false; }
    }

    internal static (byte[] Header, ReadOnlyMemory<byte> Body) TrimChatSnapshot(byte[] headerBytes, long origStart, long origEnd, byte[] data, int maxBytes)
    {
        if (maxBytes <= 0 || data.Length <= maxBytes) return (headerBytes, data);

        int target = data.Length - maxBytes;
        int startIdx;
        int nl = Array.IndexOf(data, (byte)'\n', target);
        if (nl >= 0 && nl + 1 < data.Length)
        {
            startIdx = nl + 1;
        }
        else
        {
            int prev = Array.LastIndexOf(data, (byte)'\n', target);
            startIdx = prev >= 0 ? prev + 1 : 0;
        }

        if (startIdx > 0 && !HasHistoryAnchor(data.AsSpan(startIdx)))
        {
            int probe = startIdx;
            while (probe > 0)
            {
                int lineEnd = probe - 1; // points at '\n'
                int prevNl = lineEnd > 0 ? Array.LastIndexOf(data, (byte)'\n', lineEnd - 1) : -1;
                int lineStart = prevNl >= 0 ? prevNl + 1 : 0;
                if (IsHistoryAnchor(data.AsSpan(lineStart, lineEnd - lineStart)))
                {
                    startIdx = lineStart;
                    break;
                }
                probe = lineStart;
                if (probe == 0) startIdx = 0;
            }
        }

        if (startIdx <= 0) return (headerBytes, data);

        int trimmedLen = data.Length - startIdx;
        long newStart = origEnd - trimmedLen;
        if (newStart <= origStart) return (headerBytes, data);

        try
        {
            if (JsonNode.Parse(headerBytes) is not JsonObject obj) return (headerBytes, data);
            obj["start"] = newStart;
            obj["earlier"] = true;
            obj["cut"] = false;
            return (JsonSerializer.SerializeToUtf8Bytes(obj), data.AsMemory(startIdx, trimmedLen));
        }
        catch (JsonException) { return (headerBytes, data); }
    }

    static bool HasHistoryAnchor(ReadOnlySpan<byte> slice)
    {
        int pos = 0;
        while (pos < slice.Length)
        {
            int rel = slice[pos..].IndexOf((byte)'\n');
            int len = rel < 0 ? slice.Length - pos : rel;
            if (len > 0 && IsHistoryAnchor(slice.Slice(pos, len))) return true;
            if (rel < 0) break;
            pos += rel + 1;
        }
        return false;
    }

    static bool IsHistoryAnchor(ReadOnlySpan<byte> line)
    {
        while (line.Length > 0 && (line[^1] == (byte)'\r' || line[^1] == (byte)' ' || line[^1] == (byte)'\t')) line = line[..^1];
        if (line.Length < 2 || line[0] != (byte)'{') return false;
        try
        {
            var reader = new Utf8JsonReader(line);
            using var doc = JsonDocument.ParseValue(ref reader);
            var root = doc.RootElement;
            if (root.ValueKind != JsonValueKind.Object) return false;
            if (!root.TryGetProperty("type", out var t) || t.ValueKind != JsonValueKind.String) return false;
            string? kind = t.GetString();
            if (kind != "user" && kind != "assistant") return false;
            if (root.TryGetProperty("parent_tool_use_id", out var p) && p.ValueKind == JsonValueKind.String && p.GetString()!.Length > 0) return false;
            if (root.TryGetProperty("partial", out var part) && part.ValueKind == JsonValueKind.True) return false;
            if (root.TryGetProperty("uuid", out var u) && u.ValueKind == JsonValueKind.String && u.GetString()!.Length > 0) return true;
            if (root.TryGetProperty("at", out var at) && at.ValueKind == JsonValueKind.Number) return true;
            return false;
        }
        catch (JsonException) { return false; }
    }

    static async Task Pump(WebSocket from, WebSocket to, bool forwardAll, SemaphoreSlim toWrite, CancellationToken ct)
    {
        var buf = new byte[32 * 1024];
        var msg = new MemoryStream();
        try
        {
            while (!ct.IsCancellationRequested && from.State == WebSocketState.Open)
            {
                WebSocketReceiveResult r;
                msg.SetLength(0);
                do
                {
                    r = await from.ReceiveAsync(buf, CancellationToken.None);
                    if (r.MessageType == WebSocketMessageType.Close) return;
                    msg.Write(buf, 0, r.Count);
                } while (!r.EndOfMessage);
                if (ct.IsCancellationRequested) return;
                var bytes = msg.ToArray();
                if (!forwardAll && !AllowedTowardHost(bytes, r.MessageType)) continue;
                if (to.State != WebSocketState.Open) return;
                await SendGuarded(to, bytes, r.MessageType, toWrite, ct);
            }
        }
        catch (OperationCanceledException) { }
        catch (WebSocketException) { }
        catch (IOException) { }
        catch (ObjectDisposedException) { }
    }

    static async Task CloseQuietly(WebSocket ws, WebSocketCloseStatus status, string reason)
    {
        try
        {
            if (ws.State is WebSocketState.Open or WebSocketState.CloseReceived)
                await ws.CloseOutputAsync(status, reason, new CancellationTokenSource(TimeSpan.FromSeconds(2)).Token);
        }
        catch { }
    }
}
