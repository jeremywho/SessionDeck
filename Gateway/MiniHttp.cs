using System.Net.Sockets;
using System.Security.Cryptography;
using System.Text;

namespace SessionDeck.Gateway;

/// <summary>
/// Just enough HTTP for a loopback or LAN listener on a plain <see cref="TcpListener"/>: read a request
/// head, parse its first line and query, answer, or finish a WebSocket handshake for
/// <see cref="System.Net.WebSockets.WebSocket.CreateFromStream"/>. No URL ACL, no admin rights.
/// </summary>
internal static class MiniHttp
{
    const string WebSocketGuid = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
    const int MaxHead = 65536;
    const int HeadChunk = 4096;
    const int BodyChunk = 16 * 1024;
    public static readonly TimeSpan HeadTimeout = TimeSpan.FromSeconds(10);
    public static readonly TimeSpan BodyTimeout = TimeSpan.FromSeconds(15);
    public static readonly TimeSpan WriteTimeout = TimeSpan.FromSeconds(15);

    public sealed record Request(string Method, string Path, string Target, Dictionary<string, string> Headers, Dictionary<string, string> Query, byte[] Leftover)
    {
        public string Header(string name) => Headers.TryGetValue(name, out var v) ? v : "";
        public string WebSocketKey => Header("Sec-WebSocket-Key");
        public bool IsWebSocketUpgrade => WebSocketKey.Length > 0;
    }

    public static async Task<(string? Head, byte[] Leftover)> ReadHead(NetworkStream s, CancellationToken ct = default, TimeSpan? timeout = null)
    {
        using var deadline = CancellationTokenSource.CreateLinkedTokenSource(ct);
        deadline.CancelAfter(timeout ?? HeadTimeout);
        using var ms = new System.IO.MemoryStream(HeadChunk);
        var chunk = new byte[HeadChunk];
        while (ms.Length < MaxHead)
        {
            int want = Math.Min(chunk.Length, MaxHead - (int)ms.Length);
            int n = await s.ReadAsync(chunk.AsMemory(0, want), deadline.Token);
            if (n <= 0) return (null, Array.Empty<byte>());
            int scanFrom = Math.Max(0, (int)ms.Length - 3);
            ms.Write(chunk, 0, n);
            var buf = ms.GetBuffer();
            int len = (int)ms.Length;
            int rel = buf.AsSpan(scanFrom, len - scanFrom).IndexOf("\r\n\r\n"u8);
            if (rel >= 0)
            {
                int at = scanFrom + rel;
                return (Encoding.ASCII.GetString(buf, 0, at), buf.AsSpan(at + 4, len - at - 4).ToArray());
            }
        }
        return (null, Array.Empty<byte>());
    }

    public static async Task<Request?> ReadRequest(NetworkStream s, CancellationToken ct = default, TimeSpan? timeout = null)
    {
        var (head, leftover) = await ReadHead(s, ct, timeout);
        if (head == null) return null;
        return Parse(head, leftover);
    }

    public static Request? Parse(string head, byte[] leftover)
    {
        var lines = head.Split("\r\n");
        var first = lines[0].Split(' ');
        if (first.Length < 2) return null;
        var headers = new Dictionary<string, string>(StringComparer.OrdinalIgnoreCase);
        foreach (var l in lines.Skip(1))
        {
            int colon = l.IndexOf(':');
            if (colon > 0) headers[l[..colon].Trim()] = l[(colon + 1)..].Trim();
        }
        string target = first[1];
        int q = target.IndexOf('?');
        string path = q < 0 ? target : target[..q];
        return new Request(first[0], path, target, headers, ParseQuery(target), leftover);
    }

    public static Dictionary<string, string> ParseQuery(string target)
    {
        var d = new Dictionary<string, string>();
        int q = target.IndexOf('?');
        if (q < 0) return d;
        foreach (var part in target[(q + 1)..].Split('&', StringSplitOptions.RemoveEmptyEntries))
        {
            int eq = part.IndexOf('=');
            if (eq < 0) d[Uri.UnescapeDataString(part)] = "";
            else d[Uri.UnescapeDataString(part[..eq])] = Uri.UnescapeDataString(part[(eq + 1)..]);
        }
        return d;
    }

    /// <summary>The body of a request whose head has been read: what came with the head plus the rest of Content-Length, capped and read incrementally.</summary>
    public static async Task<byte[]> ReadBody(NetworkStream s, Request r, int maxBytes, CancellationToken ct = default, TimeSpan? timeout = null)
    {
        int length = long.TryParse(r.Header("Content-Length").Trim(), out var l) ? (int)Math.Clamp(l, 0, maxBytes) : 0;
        if (length == 0) return Array.Empty<byte>();
        int have = Math.Min(r.Leftover.Length, length);
        using var ms = new System.IO.MemoryStream(Math.Min(length, BodyChunk));
        if (have > 0) ms.Write(r.Leftover, 0, have);
        if (ms.Length < length)
        {
            using var deadline = CancellationTokenSource.CreateLinkedTokenSource(ct);
            deadline.CancelAfter(timeout ?? BodyTimeout);
            var chunk = new byte[Math.Min(BodyChunk, length - (int)ms.Length)];
            while (ms.Length < length)
            {
                int want = Math.Min(chunk.Length, length - (int)ms.Length);
                int n = await s.ReadAsync(chunk.AsMemory(0, want), deadline.Token);
                if (n <= 0) throw new System.IO.EndOfStreamException("truncated request body");
                ms.Write(chunk, 0, n);
            }
        }
        return ms.ToArray();
    }

    public static string AcceptKey(string key) =>
        Convert.ToBase64String(SHA1.HashData(Encoding.ASCII.GetBytes(key + WebSocketGuid)));

    public static async Task WriteAscii(NetworkStream s, string text, CancellationToken ct = default)
    {
        using var deadline = CancellationTokenSource.CreateLinkedTokenSource(ct);
        deadline.CancelAfter(WriteTimeout);
        await s.WriteAsync(Encoding.ASCII.GetBytes(text), deadline.Token);
    }

    public static Task WriteStatus(NetworkStream s, int status, string reason, string extraHeaders = "", CancellationToken ct = default) =>
        WriteAscii(s, status == 304
            ? $"HTTP/1.1 {status} {reason}\r\n{extraHeaders}Connection: close\r\n\r\n"
            : $"HTTP/1.1 {status} {reason}\r\n{extraHeaders}Content-Length: 0\r\nConnection: close\r\n\r\n", ct);

    public static async Task WriteBody(NetworkStream s, int status, string reason, string contentType, byte[] body, string extraHeaders = "", CancellationToken ct = default)
    {
        using var deadline = CancellationTokenSource.CreateLinkedTokenSource(ct);
        deadline.CancelAfter(WriteTimeout);
        await s.WriteAsync(Encoding.ASCII.GetBytes($"HTTP/1.1 {status} {reason}\r\nContent-Type: {contentType}\r\n{extraHeaders}Content-Length: {body.Length}\r\nConnection: close\r\n\r\n"), deadline.Token);
        await s.WriteAsync(body, deadline.Token);
    }

    public static Task WriteJson(NetworkStream s, int status, string reason, string json, CancellationToken ct = default) =>
        WriteBody(s, status, reason, "application/json", Encoding.UTF8.GetBytes(json), "", ct);

    public static Task WriteUpgrade(NetworkStream s, string key, CancellationToken ct = default) =>
        WriteAscii(s, $"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {AcceptKey(key)}\r\n\r\n", ct);
}
