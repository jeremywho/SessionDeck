using System.IO;
using System.Net.WebSockets;
using System.Runtime.InteropServices;
using System.Text;
using System.Text.Json;
using SessionDeck.Host;

namespace SessionDeck;

internal static class SessionSendCli
{
    static readonly JsonSerializerOptions Json = new() { PropertyNamingPolicy = JsonNamingPolicy.CamelCase, PropertyNameCaseInsensitive = true };

    [DllImport("kernel32.dll")]
    static extern bool AttachConsole(int dwProcessId);

    internal sealed record ListQuery(string Provider, string Cwd, string Title, bool IncludeExited);
    internal sealed record SendRequest(string HostId, string SessionId, string Title, string Message, bool PressEnter);

    public static int RunList(string[] args)
    {
        if (!Console.IsOutputRedirected && !Console.IsErrorRedirected) AttachConsole(-1);

        if (args.Any(a => a is "-h" or "--help"))
        {
            Console.Out.WriteLine("Usage: SessionDeck --sessions [--provider <name>] [--cwd <substring>] [--title <substring>] [--all]");
            return 0;
        }

        var (query, error) = ParseList(args);
        if (query == null)
        {
            WriteError(error ?? "invalid arguments");
            return 1;
        }

        var hosts = FilterHosts(HostManager.Discover(prune: false), query);
        var items = hosts.Select(h => new
        {
            hostId = h.Id,
            sessionId = h.SessionId,
            provider = h.Provider,
            title = h.Title,
            cwd = h.Cwd,
            kind = h.IsChat ? ChatStream.Kind : "terminal",
            status = h.HasExited ? "exited" : h.AgentStatus,
            model = h.Model,
            effort = h.Effort,
            chatRevision = h.ChatRevision,
            startedAt = h.StartedAt,
        }).ToArray();

        Console.Out.WriteLine(JsonSerializer.Serialize(items, Json));
        return 0;
    }

    public static int RunSend(string[] args)
    {
        if (!Console.IsOutputRedirected && !Console.IsErrorRedirected) AttachConsole(-1);

        if (args.Any(a => a is "-h" or "--help"))
        {
            Console.Out.WriteLine("Usage: SessionDeck --send (--host <id> | --session <uuid> | --title <text>) (--message <text> | --message-file <path> | --message-stdin) [--no-enter]");
            return 0;
        }

        var (request, error) = ParseSend(args);
        if (request == null)
        {
            WriteError(error ?? "invalid arguments");
            return 1;
        }

        var (host, resolveError) = ResolveTarget(HostManager.Discover(prune: false), request);
        if (host == null)
        {
            WriteError(resolveError ?? "session not found");
            return 1;
        }

        try
        {
            using var cts = new CancellationTokenSource(TimeSpan.FromSeconds(15));
            SendToHostAsync(host, request.Message, request.PressEnter, cts.Token).GetAwaiter().GetResult();
        }
        catch (Exception ex)
        {
            WriteError($"failed to send to host {host.Id}: {ex.Message}");
            return 1;
        }

        Console.Out.WriteLine(JsonSerializer.Serialize(new
        {
            sent = true,
            hostId = host.Id,
            sessionId = host.SessionId,
            provider = host.Provider,
            title = host.Title,
            kind = host.IsChat ? ChatStream.Kind : "terminal",
        }, Json));
        return 0;
    }

    internal static (ListQuery? Query, string? Error) ParseList(string[] args)
    {
        string provider = "", cwd = "", title = "";
        bool all = false;
        for (int i = 0; i < args.Length; i++)
        {
            string a = args[i];
            string NextValue(string flag)
            {
                if (i + 1 >= args.Length) throw new ArgumentException($"missing value for {flag}");
                return args[++i];
            }
            try
            {
                switch (a)
                {
                    case "--provider":
                    case "-p":
                        provider = NextValue(a);
                        break;
                    case "--cwd":
                    case "-d":
                        cwd = NextValue(a);
                        break;
                    case "--title":
                    case "--name":
                    case "-t":
                        title = NextValue(a);
                        break;
                    case "--all":
                        all = true;
                        break;
                    case "--json":
                        break;
                    default:
                        return (null, $"unknown option: {a}");
                }
            }
            catch (ArgumentException ex)
            {
                return (null, ex.Message);
            }
        }
        return (new ListQuery(provider.Trim(), cwd.Trim(), title.Trim(), all), null);
    }

    internal static (SendRequest? Request, string? Error) ParseSend(
        string[] args,
        Func<string>? readStdin = null,
        Func<string, string>? readFile = null)
    {
        string hostId = "", sessionId = "", title = "", message = "";
        bool pressEnter = true;
        int targets = 0, sources = 0;

        for (int i = 0; i < args.Length; i++)
        {
            string a = args[i];
            string NextValue(string flag)
            {
                if (i + 1 >= args.Length) throw new ArgumentException($"missing value for {flag}");
                return args[++i];
            }
            try
            {
                switch (a)
                {
                    case "--host":
                    case "--id":
                        hostId = NextValue(a);
                        targets++;
                        break;
                    case "--session":
                        sessionId = NextValue(a);
                        targets++;
                        break;
                    case "--title":
                    case "--name":
                    case "-t":
                        title = NextValue(a);
                        targets++;
                        break;
                    case "--message":
                    case "--prompt":
                    case "-m":
                        message = NextValue(a);
                        sources++;
                        break;
                    case "--message-file":
                    case "--prompt-file":
                    {
                        string path = NextValue(a);
                        message = (readFile ?? (p => File.ReadAllText(p, Encoding.UTF8)))(path);
                        sources++;
                        break;
                    }
                    case "--message-stdin":
                    case "--prompt-stdin":
                        message = (readStdin ?? (() => Console.In.ReadToEnd()))();
                        sources++;
                        break;
                    case "--no-enter":
                        pressEnter = false;
                        break;
                    case "--json":
                        break;
                    default:
                        return (null, $"unknown option: {a}");
                }
            }
            catch (Exception ex) when (ex is ArgumentException or IOException or UnauthorizedAccessException)
            {
                return (null, ex.Message);
            }
        }

        if (targets == 0) return (null, "specify one of --host, --session, or --title");
        if (targets > 1) return (null, "specify only one of --host, --session, or --title");
        if (sources == 0) return (null, "specify one of --message, --message-file, or --message-stdin");
        if (sources > 1) return (null, "specify only one of --message, --message-file, or --message-stdin");

        string trimmed = message.Trim();
        if (trimmed.Length == 0) return (null, "message cannot be empty");

        return (new SendRequest(hostId.Trim(), sessionId.Trim(), title.Trim(), trimmed, pressEnter), null);
    }

    internal static List<HostRecord> FilterHosts(IEnumerable<HostRecord> hosts, ListQuery query) =>
        hosts
            .Where(h => query.IncludeExited || !h.HasExited)
            .Where(h => query.Provider.Length == 0 || string.Equals(h.Provider, query.Provider, StringComparison.OrdinalIgnoreCase))
            .Where(h => query.Cwd.Length == 0 || h.Cwd.Contains(query.Cwd, StringComparison.OrdinalIgnoreCase))
            .Where(h => query.Title.Length == 0 || h.Title.Contains(query.Title, StringComparison.OrdinalIgnoreCase))
            .OrderByDescending(h => h.StartedAt)
            .ToList();

    internal static (HostRecord? Host, string? Error) ResolveTarget(IEnumerable<HostRecord> hosts, SendRequest request)
    {
        var live = hosts.Where(h => !h.HasExited).ToList();

        if (request.HostId.Length > 0)
        {
            var hit = live.FirstOrDefault(h => string.Equals(h.Id, request.HostId, StringComparison.OrdinalIgnoreCase));
            return hit != null ? (hit, null) : (null, $"no live session with hostId '{request.HostId}'");
        }

        if (request.SessionId.Length > 0)
        {
            var hits = live.Where(h => string.Equals(h.SessionId, request.SessionId, StringComparison.OrdinalIgnoreCase)).ToList();
            if (hits.Count == 1) return (hits[0], null);
            if (hits.Count == 0) return (null, $"no live session with sessionId '{request.SessionId}'");
            return (null, $"multiple live hosts match sessionId '{request.SessionId}': " + Describe(hits));
        }

        var exact = live.Where(h => string.Equals(h.Title, request.Title, StringComparison.OrdinalIgnoreCase)).ToList();
        if (exact.Count == 1) return (exact[0], null);
        if (exact.Count > 1) return (null, $"multiple live sessions have title '{request.Title}': " + Describe(exact));

        var partial = live.Where(h => h.Title.Contains(request.Title, StringComparison.OrdinalIgnoreCase)).ToList();
        if (partial.Count == 1) return (partial[0], null);
        if (partial.Count == 0) return (null, $"no live session matching title '{request.Title}'");
        return (null, $"ambiguous title '{request.Title}' matches {partial.Count} sessions: " + Describe(partial));
    }

    static string Describe(IEnumerable<HostRecord> hosts) =>
        string.Join(", ", hosts.Select(h => $"{h.Id} ({h.Provider}: {h.Title})"));

    internal static List<string> BuildPayloads(bool isChat, string message, bool pressEnter)
    {
        if (isChat)
            return new List<string> { JsonSerializer.Serialize(new { type = "input", data = ChatStream.UserLine(message) + "\n" }) };

        string flattened = message.Replace("\r\n", "\n").Replace('\n', ' ');
        var frames = new List<string> { JsonSerializer.Serialize(new { type = "input", data = flattened }) };
        if (pressEnter) frames.Add(JsonSerializer.Serialize(new { type = "input", data = "\r" }));
        return frames;
    }

    internal static async Task SendToHostAsync(HostRecord host, string message, bool pressEnter, CancellationToken ct, int enterDelayMs = 350)
    {
        if (host.Port <= 0 || string.IsNullOrEmpty(host.Token))
            throw new InvalidOperationException("host record has no reachable port or token");

        using var ws = new ClientWebSocket();
        var uri = new Uri($"ws://127.0.0.1:{host.Port}/attach?token={Uri.EscapeDataString(host.Token)}&after={long.MaxValue}&passive=1");
        await ws.ConnectAsync(uri, ct).ConfigureAwait(false);

        var payloads = BuildPayloads(host.IsChat, message, pressEnter);
        for (int i = 0; i < payloads.Count; i++)
        {
            if (i > 0 && enterDelayMs > 0) await Task.Delay(enterDelayMs, ct).ConfigureAwait(false);
            var bytes = Encoding.UTF8.GetBytes(payloads[i]);
            await ws.SendAsync(bytes, WebSocketMessageType.Text, true, ct).ConfigureAwait(false);
        }

        if (ws.State == WebSocketState.Open)
        {
            try { await ws.CloseAsync(WebSocketCloseStatus.NormalClosure, "sent", ct).ConfigureAwait(false); }
            catch (WebSocketException) { }
        }
    }

    static void WriteError(string message) =>
        Console.Error.WriteLine(JsonSerializer.Serialize(new { error = message }, Json));
}
