using System.ComponentModel;
using System.Diagnostics;
using System.IO;
using System.Text;
using System.Text.RegularExpressions;
using SessionDeck.Host;

namespace SessionDeck.Daemon;

internal sealed record DesktopStartRequest(string Provider, string Cwd = "", string Name = "", string Prompt = "", string Model = "", string Effort = "", bool Chat = false, string Profile = "");

internal sealed record HostLaunchResult(string HostId, int Port, string Token, string Kind, string Provider)
{
    public static HostLaunchResult Of(HostRecord host) => new(host.Id, host.Port, host.Token, host.Kind, host.Provider);
}

internal sealed record HostRestartResult(string OldHostId, string NewHostId, int Port, string Token, string Kind, string Provider);

internal sealed record AdoptRequest(string SessionId, int Pid, string Provider, string Cwd, string Name = "", bool Chat = false, string Profile = "");

internal sealed record McpAuthRequest(string HostId, string Server = "");

internal sealed record OpenLinkResult(string Action, string Target, bool Opened);

internal sealed record ClaudeProfileDto(string Name, string ConfigDir, string Label);

internal sealed record ProfilesResult(bool HereticAvailable, List<ClaudeProfileDto> Accounts);

internal sealed record FirewallResult(bool Ok, string Error = "");

/// <summary>
/// The desktop's commands that start, end or replace processes, without a window: the same launches
/// <c>SessionsWindow</c>, <c>DeckBrowser</c> and <c>SettingsWindow</c> make, for the loopback admin API.
/// Every side effect goes through a delegate so tests run none of them.
/// </summary>
internal sealed class DesktopActionService
{
    public Func<StartPlan, HostRecord> Spawn { get; init; } = SessionStarter.Start;
    public Action<HostRecord> KillHost { get; init; } = HostManager.Kill;
    public Action<HostRecord> ForgetHost { get; init; } = HostManager.Forget;
    public Func<HostRecord, HostRecord?> ReloadHost { get; init; } = HostManager.Reload;
    public Func<HostRecord, bool> HostAlive { get; init; } = HostManager.IsAlive;
    public Action<string> ForgetSession { get; init; } = SessionRegistry.Forget;
    public Func<Task<bool>> EnsureCodexCurrent { get; init; } = CodexUpdater.EnsureCurrentAsync;
    public Func<string, bool, bool> CanResume { get; init; } = SessionScanner.CanResume;
    public Func<string, string, bool, string, bool> HasTranscript { get; init; } = (id, cwd, chat, configDir) => SessionScanner.HasTranscript(id, cwd, chat, configDir);
    public Func<IReadOnlyList<string>> WrapperConfigDirs { get; init; } = ClaudeProfiles.WrapperConfigDirs;
    public Func<string, string> ProfileOfConfigDir { get; init; } = ClaudeProfiles.ProfileOfConfigDir;
    public Func<string, string> ConfigDirFor { get; init; } = ClaudeProfiles.ConfigDirFor;
    public Func<bool> HereticAvailable { get; init; } = () => ClaudeProfiles.Wrapper(ClaudeProfiles.Heretic) != null;
    public string AccountsRoot { get; init; } = ClaudeProfiles.DefaultRoot;
    public Func<string, string> ReadScript { get; init; } = File.ReadAllText;
    public Action<int> KillProcessTree { get; init; } = KillTree;
    public Func<string, bool> FileExists { get; init; } = File.Exists;
    public Func<string, bool> FolderExists { get; init; } = Directory.Exists;
    public Action<ProcessStartInfo> Launch { get; init; } = psi => Process.Start(psi)?.Dispose();
    public Func<SessionInfo, bool> Activate { get; init; } = WindowActivator.Activate;
    public Func<TimeSpan, Task> Delay { get; init; } = Task.Delay;
    public Action<string> Log { get; init; } = PerformanceLog.Write;
    public Action<Exception> LogError { get; init; } = ex => App.LogError(ex);
    public string HomeDir { get; init; } = Environment.GetFolderPath(Environment.SpecialFolder.UserProfile);

    const int KillPolls = 60;
    static readonly TimeSpan KillPoll = TimeSpan.FromMilliseconds(250);

    readonly HashSet<string> _restarting = new(StringComparer.Ordinal);

    public bool IsRestarting(string hostId)
    {
        lock (_restarting) return _restarting.Contains(hostId);
    }

    // ---------------- start ----------------

    public HostLaunchResult? StartSession(DesktopStartRequest request, Settings settings, Action<string>? rememberFolder = null)
    {
        var plan = PlanStart(request, settings);
        if (plan == null) return null;
        var host = Spawn(plan);
        if (!string.IsNullOrWhiteSpace(request.Cwd)) rememberFolder?.Invoke(plan.Cwd);
        return HostLaunchResult.Of(host);
    }

    /// <summary>
    /// <see cref="SessionStarter.Plan"/>, plus a named Claude account. An account whose launcher is gone, or asked
    /// for as a chat (a chat runs <c>claude.exe</c> itself, with no launcher), is an error rather than a session
    /// on the default login.
    /// </summary>
    internal StartPlan? PlanStart(DesktopStartRequest r, Settings settings)
    {
        string provider = (r.Provider ?? "").Trim(), profile = (r.Profile ?? "").Trim();
        var start = new StartRequest(provider, r.Cwd ?? "", r.Name ?? "", r.Prompt ?? "", r.Model ?? "", r.Effort ?? "", r.Chat);
        if (profile.Length == 0) return SessionStarter.Plan(start, settings);
        bool claude = provider.Length == 0 || provider.Equals("claude", StringComparison.OrdinalIgnoreCase);
        if (ClaudeProfiles.IsWrapper(profile))
        {
            if (!claude && !provider.Equals("heretic", StringComparison.OrdinalIgnoreCase))
                throw new InvalidOperationException($"The {profile} profile is for Claude sessions only.");
            return SessionStarter.Plan(start with { Provider = "Heretic" }, settings);
        }
        if (!claude) throw new InvalidOperationException($"The account \"{profile}\" is for Claude sessions only.");
        if (r.Chat) throw new InvalidOperationException($"The account \"{profile}\" runs in a terminal only.");

        string cwd = string.IsNullOrWhiteSpace(start.Cwd) ? HomeDir : start.Cwd.Trim();
        if (!Directory.Exists(cwd)) return null;
        string launcher = ClaudeProfiles.CommandFor(profile, AccountsRoot);
        if (launcher.Length == 0) throw new InvalidOperationException($"No launcher for account \"{profile}\" under {AccountsRoot}");
        string id = Guid.NewGuid().ToString();
        string? name = start.Name.Trim() is { Length: > 0 } n ? n : null;
        string cmd = HostManager.NewClaudeCommand(id, name, settings.ResumeFlags, start.Model, start.Effort, launcher);
        return new StartPlan(id, "Claude", cmd, cwd, name, start.Prompt, Profile: profile);
    }

    // ---------------- restart ----------------

    /// <summary>
    /// <c>SessionsWindow.RestartSession</c>: end the host's child and start the same session in a new host, which
    /// is spawned before the old record is forgotten. Where the new host's tab and row go is the caller's.
    /// <paramref name="spawnOverride"/>, when given, is handed the built command and starts the replacement instead of <see cref="Spawn"/>.
    /// </summary>
    public async Task<HostRestartResult> RestartSessionAsync(HostRecord host, SessionInfo? info, Settings settings, Func<string, HostRecord?>? spawnOverride = null)
    {
        bool shell = string.Equals(host.Provider, "Shell", StringComparison.OrdinalIgnoreCase);
        string sessionId = info is { SessionId.Length: > 0 } ? info.SessionId : host.SessionId;
        if (!shell && sessionId.Length == 0) throw new InvalidOperationException("The session has no id yet, so there is nothing to resume.");
        var provider = shell ? SessionProvider.Claude : info?.Provider ?? ParseProvider(host.Provider);

        lock (_restarting)
            if (!_restarting.Add(host.Id)) throw new InvalidOperationException("That session is already restarting.");
        try
        {
            StartPlan plan;
            if (shell)
                plan = new StartPlan("", "Shell", "", host.Cwd, host.Title.Length > 0 ? host.Title : "Terminal", "");
            else
            {
                // A Codex session resumed on a binary older than the newest release boots into the update prompt, and taking it there exits the TUI.
                if (provider == SessionProvider.Codex && !await EnsureCodexCurrent())
                    Log($"restart host={host.Id}: codex update did not complete; resuming on the installed version");
                string transcript = info is { TranscriptPath.Length: > 0 } ? info.TranscriptPath : host.TranscriptPath;
                bool hasTranscript = CanResume(transcript, host.IsChat);
                string cmd = provider switch
                {
                    _ when host.IsChat && provider != SessionProvider.Claude => HostManager.TranslatedChatCommand(provider),
                    SessionProvider.Codex => HostManager.ResumeCodexCommand(sessionId, settings.CodexFlags),
                    SessionProvider.Agy => HostManager.ResumeAgyCommand(sessionId, HostManager.AgyDefaultFlags),
                    _ => ClaudeCommandFor(sessionId, HostManager.NameCarried(host), hasTranscript, host.Profile, host.IsChat, settings, host.IsChat ? host.Model : ""),
                };
                plan = new StartPlan(sessionId, provider.ToString(), cmd, host.Cwd, host.Title, "", host.Kind, HostManager.ChatRestore.Of(host), host.Profile);
            }

            if (!host.HasExited)
            {
                KillHost(host);
                for (int i = 0; i < KillPolls; i++)
                {
                    await Delay(KillPoll);
                    var fresh = ReloadHost(host);
                    if (fresh == null || fresh.HasExited || !HostAlive(fresh)) break;
                }
            }

            var next = spawnOverride == null
                ? Spawn(plan)
                : spawnOverride(plan.Command) ?? throw new InvalidOperationException("The replacement host did not start.");
            ForgetHost(host);
            Log($"restart host={host.Id} -> {next.Id} session={sessionId}");
            return new HostRestartResult(host.Id, next.Id, next.Port, next.Token, next.Kind, next.Provider);
        }
        finally
        {
            lock (_restarting) _restarting.Remove(host.Id);
        }
    }

    /// <summary>
    /// <c>SessionsWindow.ClaudeCommandFor</c>: resumed when there is a transcript, started fresh under its own id
    /// when nothing was ever said, as a chat when that is what it was. A wrapper's session comes back on the
    /// wrapper or not at all.
    /// </summary>
    string ClaudeCommandFor(string sessionId, string? name, bool hasTranscript, string profile, bool chat, Settings settings, string model = "")
    {
        if (ClaudeProfiles.IsWrapper(profile))
            return HostManager.WrapperCommand(ClaudeProfiles.Require(profile), sessionId, resume: hasTranscript, chat, name);
        string launcher = ClaudeProfiles.CommandFor(profile, AccountsRoot);
        string flags = settings.ResumeFlags;
        if (chat) return hasTranscript ? HostManager.ResumeClaudeChatCommand(sessionId, flags, model) : HostManager.NewClaudeChatCommand(sessionId, name, flags, model);
        return hasTranscript ? HostManager.ResumeClaudeCommand(sessionId, flags, launcher) : HostManager.NewClaudeCommand(sessionId, name, flags, launcher: launcher);
    }

    static SessionProvider ParseProvider(string? provider) =>
        Enum.TryParse<SessionProvider>((provider ?? "").Trim(), ignoreCase: true, out var p) && Enum.IsDefined(p)
            ? p
            : throw new InvalidOperationException($"Unknown provider \"{provider}\".");

    // ---------------- end / remove ----------------

    public void EndSession(HostRecord host, string? liveSessionId = null)
    {
        ForgetSession(liveSessionId is { Length: > 0 } ? liveSessionId : host.SessionId);
        if (host.HasExited) ForgetHost(host);
        else KillHost(host);
    }

    public void ForgetExitedHost(HostRecord host, string? liveSessionId = null)
    {
        ForgetSession(liveSessionId is { Length: > 0 } ? liveSessionId : host.SessionId);
        ForgetHost(host);
    }

    // ---------------- adopt ----------------

    /// <summary>
    /// <c>SessionsWindow.AdoptIntoDeck</c> without its confirmation: end the external process tree, then resume
    /// the conversation in a deck host. Everything that can refuse is checked before anything is killed.
    /// </summary>
    public HostLaunchResult AdoptExternal(AdoptRequest req, Settings settings)
    {
        if (req.Pid <= 0) throw new ArgumentException("An external session needs its process id.", nameof(req));
        string sessionId = (req.SessionId ?? "").Trim();
        // The id goes onto a command line: only an id, never text.
        if (!Guid.TryParseExact(sessionId, "D", out _)) throw new ArgumentException("Not a session id.", nameof(req));
        var provider = ParseProvider(req.Provider);
        bool chat = req.Chat, translated = chat && provider != SessionProvider.Claude;
        if (provider is SessionProvider.OpenCode or SessionProvider.Aeh && !chat) throw new InvalidOperationException($"{provider} is a chat only.");
        string cwd = string.IsNullOrWhiteSpace(req.Cwd) ? HomeDir : req.Cwd.Trim();
        string name = (req.Name ?? "").Trim();
        string profile = (req.Profile ?? "").Trim();

        bool hasTranscript = false;
        if (provider == SessionProvider.Claude)
        {
            string? configDir = profile.Length > 0 ? ConfigDirFor(profile) : null;
            if (configDir == null)
            {
                configDir = TranscriptConfigDir(sessionId, cwd);
                if (configDir != null && configDir.Length > 0) profile = ProfileOfConfigDir(configDir);
            }
            if (configDir == null || !HasTranscript(sessionId, cwd, true, configDir))
                throw new InvalidOperationException($"\"{(name.Length > 0 ? name : sessionId)}\" has no conversation on disk yet, so there is nothing to resume. Send it one message first, then adopt it.");
            hasTranscript = HasTranscript(sessionId, cwd, chat, configDir);
        }

        string cmd = provider switch
        {
            _ when translated => HostManager.TranslatedChatCommand(provider),
            SessionProvider.Codex => HostManager.ResumeCodexCommand(sessionId, settings.CodexFlags),
            SessionProvider.Agy => HostManager.ResumeAgyCommand(sessionId, HostManager.AgyDefaultFlags),
            _ => ClaudeCommandFor(sessionId, name, hasTranscript, profile, chat, settings),
        };
        var restore = translated ? new HostManager.ChatRestore(provider == SessionProvider.Codex ? HostManager.CodexChatMode(settings.CodexFlags) : "", "", "") : null;
        var plan = new StartPlan(sessionId, provider.ToString(), cmd, cwd, name, "", chat ? ChatStream.Kind : "", restore, profile);

        try { KillProcessTree(req.Pid); }
        catch (Exception ex)
        {
            LogError(ex);
            throw new InvalidOperationException("Could not stop the external session: " + ex.Message, ex);
        }
        return HostLaunchResult.Of(Spawn(plan));
    }

    /// <summary>The folder (empty for the CLI's own) whose projects hold this session's transcript, the CLI's own first, or null.</summary>
    string? TranscriptConfigDir(string sessionId, string cwd)
    {
        if (HasTranscript(sessionId, cwd, true, "")) return "";
        foreach (var dir in WrapperConfigDirs())
            if (HasTranscript(sessionId, cwd, true, dir)) return dir;
        return null;
    }

    static void KillTree(int pid)
    {
        using var p = Process.GetProcessById(pid);
        p.Kill(entireProcessTree: true);
        p.WaitForExit(5000);
    }

    // ---------------- AGY /mcp ----------------

    /// <summary><c>SessionsWindow.SpawnAgyMcpAuth</c>: an AGY terminal in the chat's folder that opens <c>/mcp</c>, where its OAuth login runs.</summary>
    public HostLaunchResult SpawnMcpAuth(HostRecord agyHost, string server)
    {
        string cwd = string.IsNullOrWhiteSpace(agyHost.Cwd) ? HomeDir : agyHost.Cwd;
        string named = (server ?? "").Trim();
        string title = named.Length == 0 ? "AGY /mcp" : $"AGY /mcp ({named})";
        var host = Spawn(new StartPlan("", "Agy", HostManager.NewAgyCommand(HostManager.AgyDefaultFlags), cwd, title, "/mcp"));
        return HostLaunchResult.Of(host);
    }

    // ---------------- links ----------------

    /// <summary><c>DeckBrowser</c>'s link click: <see cref="OutsideLink.Decide"/>, then exactly the launch the deck makes for that kind.</summary>
    public OpenLinkResult OpenLink(string uri)
    {
        var (kind, target) = OutsideLink.Decide(uri, FileExists, FolderExists);
        var psi = kind switch
        {
            OutsideLink.Kind.Web or OutsideLink.Kind.Open => new ProcessStartInfo(target) { UseShellExecute = true },
            OutsideLink.Kind.Show => new ProcessStartInfo("explorer.exe", $"/select,\"{target}\"") { UseShellExecute = false },
            OutsideLink.Kind.Folder => new ProcessStartInfo("explorer.exe", $"\"{target}\"") { UseShellExecute = false },
            _ => null,
        };
        string action = kind.ToString().ToLowerInvariant();
        if (psi == null) return new OpenLinkResult(action, target, false);
        try
        {
            Launch(psi);
            return new OpenLinkResult(action, target, true);
        }
        catch (Exception ex)
        {
            LogError(ex);
            return new OpenLinkResult(action, target, false);
        }
    }

    // ---------------- focus ----------------

    public bool FocusExternal(int pid, string sessionId, string cwd) =>
        FocusExternal(new SessionInfo { Pid = pid, SessionId = sessionId ?? "", Cwd = cwd ?? "" });

    /// <summary>Only for a session outside the deck: <see cref="WindowActivator"/> reads other windows through UI Automation.</summary>
    public bool FocusExternal(SessionInfo session)
    {
        if (session.Pid <= 0) return false;
        try { return Activate(session); }
        catch (Exception ex) { LogError(ex); return false; }
    }

    // ---------------- profiles ----------------

    public ProfilesResult ListProfiles()
    {
        var accounts = ClaudeProfiles.Discover(AccountsRoot)
            .Select(p => new ClaudeProfileDto(p.Name, AccountConfigDir(p.ScriptPath), p.Name))
            .ToList();
        return new ProfilesResult(HereticAvailable(), accounts);
    }

    static readonly Regex AccountConfigDirLine = new(@"^[ \t]*\$env:CLAUDE_CONFIG_DIR[ \t]*=[ \t]*(?:'([^'\r\n]*)'|""([^""$`\r\n]*)"")[ \t]*;?[ \t]*\r?$", RegexOptions.IgnoreCase | RegexOptions.Multiline | RegexOptions.Compiled);

    /// <summary>
    /// The config folder an account's launcher pins, when it says so in exactly one literal
    /// <c>$env:CLAUDE_CONFIG_DIR = '…'</c>; empty when it does not, rather than a guess.
    /// </summary>
    string AccountConfigDir(string scriptPath)
    {
        string script;
        try { script = ReadScript(scriptPath); }
        catch (Exception ex) when (ex is IOException or UnauthorizedAccessException) { return ""; }
        var set = AccountConfigDirLine.Matches(script);
        if (set.Count != 1) return "";
        string dir = set[0].Groups[1].Success ? set[0].Groups[1].Value : set[0].Groups[2].Value;
        dir = dir.Trim();
        return dir.Length > 0 && Path.IsPathFullyQualified(dir) ? dir : "";
    }

    // ---------------- firewall ----------------

    /// <summary><c>SettingsWindow.Firewall_Click</c>'s elevated launch. Encoded, not quoted: nested quotes inside <c>-Command</c> split the rule name into two arguments.</summary>
    internal static ProcessStartInfo BuildFirewallCommand(int port)
    {
        if (port <= 0 || port > 65535) throw new ArgumentOutOfRangeException(nameof(port), port, "A TCP port is 1 to 65535.");
        string script = $"netsh advfirewall firewall delete rule name=\"SessionDeck gateway\" ; netsh advfirewall firewall add rule name=\"SessionDeck gateway\" dir=in action=allow protocol=TCP localport={port} profile=private";
        string encoded = Convert.ToBase64String(Encoding.Unicode.GetBytes(script));
        return new ProcessStartInfo("powershell.exe", $"-NoProfile -WindowStyle Hidden -EncodedCommand {encoded}") { UseShellExecute = true, Verb = "runas" };
    }

    /// <summary><see cref="FirewallResult.Ok"/> means the elevated command was started (the UAC prompt was accepted), not that the rule was read back.</summary>
    public FirewallResult AllowFirewall(int port)
    {
        ProcessStartInfo psi;
        try { psi = BuildFirewallCommand(port); }
        catch (ArgumentOutOfRangeException ex) { return new FirewallResult(false, ex.Message); }
        try
        {
            Launch(psi);
            return new FirewallResult(true);
        }
        catch (Exception ex) when (ex is Win32Exception or InvalidOperationException)
        {
            return new FirewallResult(false, "Firewall rule not added: " + ex.Message);
        }
    }
}
