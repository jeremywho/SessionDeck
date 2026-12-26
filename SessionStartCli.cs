using System.IO;
using System.Net.Http;
using System.Runtime.InteropServices;
using System.Text;
using System.Text.Json;
using SessionDeck.Gateway;

namespace SessionDeck;

internal static class SessionStartCli
{
    static readonly JsonSerializerOptions Json = new() { PropertyNamingPolicy = JsonNamingPolicy.CamelCase, PropertyNameCaseInsensitive = true };

    [DllImport("kernel32.dll")]
    static extern bool AttachConsole(int dwProcessId);

    public static int Run(string[] args)
    {
        if (!Console.IsOutputRedirected && !Console.IsErrorRedirected) AttachConsole(-1);

        if (args.Any(a => a is "-h" or "--help"))
        {
            Console.Out.WriteLine("Usage: SessionDeck --start [--provider Agy|Claude|Codex|Heretic|OpenCode|Aeh|Shell] [--cwd <dir>] [--title <name>] [--prompt <text> | --prompt-file <path> | --prompt-stdin] [--model <id>] [--effort <level>] [--terminal]");
            return 0;
        }

        var (request, error) = Parse(args);
        if (request == null)
        {
            WriteError(error ?? "invalid arguments");
            return 1;
        }

        var (ok, hostId, via, err) = Dispatch(
            request,
            () => GatewayProcess.ReadRecord() is { } r && GatewayProcess.IsAlive(r) ? r : null,
            PostToGateway,
            StartDirect);

        if (!ok)
        {
            WriteError(err ?? "failed to start session");
            return 1;
        }

        Console.Out.WriteLine(JsonSerializer.Serialize(new
        {
            hostId,
            provider = request.Provider,
            cwd = request.Cwd,
            chat = request.Chat,
            via,
        }, Json));
        return 0;
    }

    internal static (StartRequest? Request, string? Error) Parse(
        string[] args,
        Func<string>? readStdin = null,
        Func<string, string>? readFile = null,
        Func<string>? currentDir = null)
    {
        string provider = "Agy";
        string cwd = "";
        string name = "";
        string prompt = "";
        string model = "";
        string effort = "";
        bool chat = true;
        int promptSources = 0;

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
                        name = NextValue(a);
                        break;
                    case "--prompt":
                        prompt = NextValue(a);
                        promptSources++;
                        break;
                    case "--prompt-file":
                    {
                        string path = NextValue(a);
                        prompt = (readFile ?? (p => File.ReadAllText(p, Encoding.UTF8)))(path);
                        promptSources++;
                        break;
                    }
                    case "--prompt-stdin":
                        prompt = (readStdin ?? (() => Console.In.ReadToEnd()))();
                        promptSources++;
                        break;
                    case "--model":
                    case "-m":
                        model = NextValue(a);
                        break;
                    case "--effort":
                    case "-e":
                        effort = NextValue(a);
                        break;
                    case "--terminal":
                        chat = false;
                        break;
                    case "--chat":
                        chat = true;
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

        if (promptSources > 1) return (null, "specify at most one of --prompt, --prompt-file, or --prompt-stdin");

        if (string.IsNullOrWhiteSpace(cwd))
        {
            string cur = (currentDir ?? (() => Environment.CurrentDirectory))();
            cwd = string.IsNullOrWhiteSpace(cur) ? Environment.GetFolderPath(Environment.SpecialFolder.UserProfile) : cur;
        }
        cwd = Path.GetFullPath(cwd.Trim());

        return (new StartRequest(provider.Trim(), cwd, name.Trim(), prompt.Trim(), model.Trim(), effort.Trim(), chat), null);
    }

    internal static (bool Ok, string HostId, string Via, string? Error) Dispatch(
        StartRequest request,
        Func<GatewayRecord?> findGateway,
        Func<GatewayRecord, StartRequest, (bool Reachable, bool Ok, string HostId, string? Error)> postGateway,
        Func<StartRequest, (bool Ok, string HostId, string? Error)> startDirect)
    {
        if (findGateway() is { } gw)
        {
            var r = postGateway(gw, request);
            if (r.Reachable) return (r.Ok, r.HostId, "gateway", r.Error);
        }
        var d = startDirect(request);
        return (d.Ok, d.HostId, "direct", d.Error);
    }

    internal static (bool Reachable, bool Ok, string HostId, string? Error) PostToGateway(GatewayRecord gw, StartRequest request)
    {
        try
        {
            using var http = new HttpClient { Timeout = TimeSpan.FromSeconds(15) };
            if (gw.AdminPort <= 0) return (false, false, "", null);
            using var msg = new HttpRequestMessage(HttpMethod.Post, $"http://127.0.0.1:{gw.AdminPort}/sessions")
            {
                Content = new StringContent(JsonSerializer.Serialize(request, Json), Encoding.UTF8, "application/json"),
            };
            msg.Headers.Add("X-Admin-Token", gw.AdminToken);
            using var resp = http.Send(msg);
            string body = resp.Content.ReadAsStringAsync().GetAwaiter().GetResult();
            if ((int)resp.StatusCode is >= 200 and < 300)
            {
                using var doc = JsonDocument.Parse(body);
                string hostId = doc.RootElement.TryGetProperty("hostId", out var h) ? h.GetString() ?? "" : "";
                return (true, hostId.Length > 0, hostId, hostId.Length > 0 ? null : "gateway returned no hostId");
            }
            string err = $"gateway returned {(int)resp.StatusCode}";
            try
            {
                using var doc = JsonDocument.Parse(body);
                if (doc.RootElement.TryGetProperty("error", out var e) && e.GetString() is { Length: > 0 } text) err = text;
            }
            catch (JsonException) { }
            return (true, false, "", err);
        }
        catch (HttpRequestException)
        {
            return (false, false, "", null);
        }
        catch (TaskCanceledException)
        {
            return (false, false, "", null);
        }
    }

    static (bool Ok, string HostId, string? Error) StartDirect(StartRequest request)
    {
        try
        {
            var plan = SessionStarter.Plan(request, Settings.Load());
            if (plan == null) return (false, "", "unknown provider or folder");
            var host = SessionStarter.Start(plan);
            return (true, host.Id, null);
        }
        catch (Exception ex)
        {
            return (false, "", ex.Message);
        }
    }

    static void WriteError(string message) =>
        Console.Error.WriteLine(JsonSerializer.Serialize(new { error = message }, Json));
}
