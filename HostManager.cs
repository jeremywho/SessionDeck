using System.Diagnostics;
using System.IO;
using System.Text.Json;
using SessionDeck.Host;

namespace SessionDeck;

/// <summary>
/// Spawns and rediscovers pty-host processes. Each host is <c>SessionDeck.exe --host</c> with a
/// <see cref="HostSpec"/> on stdin; it writes <c>hosts/&lt;id&gt;.json</c> and stays up until its
/// child exits, whether or not this app is running.
/// </summary>
internal static class HostManager
{
    public static string HostsDir => Path.Combine(Settings.DataDir, "hosts");

    /// <summary>The claude launch for a brand-new session with a preassigned id, so the transcript
    /// is known before the first byte is written.</summary>
    public static string NewClaudeCommand(string sessionId, string? name, string extraFlags, string model = "", string effort = "", string launcher = "")
    {
        string cmd = $"{ClaudeExe(launcher)} --session-id {sessionId}";
        if (!string.IsNullOrWhiteSpace(name)) cmd += $" --name \"{name.Replace("\"", "\\\"")}\"";
        if (!string.IsNullOrWhiteSpace(model)) cmd += $" --model \"{model.Trim()}\"";
        if (!string.IsNullOrWhiteSpace(effort)) cmd += $" --effort {effort.Trim()}";
        if (!string.IsNullOrWhiteSpace(extraFlags)) cmd += " " + extraFlags.Trim();
        return cmd + ClaudeHookArgs;
    }

    /// <summary>
    /// A session run through a wrapper script: new or resumed, in a terminal or as a chat. A chat's child is a
    /// process on pipes, and a script is not one, so it is run by <c>cmd</c>; a terminal runs it in its pwsh, which
    /// also hands a <c>.cmd</c> to <c>cmd</c>. Either way <c>cmd</c> reads the line again, so nothing a person typed
    /// goes on it: a name is passed only when it is plain (<see cref="CmdSafe"/>), and the id must be one.
    /// The model is the wrapper's and none is passed.
    /// </summary>
    public static string WrapperCommand(ClaudeWrapper wrapper, string sessionId, bool resume, bool chat, string? name = null)
    {
        if (sessionId != ChatSessions.SessionPlaceholder && !ChatSessions.IsSessionId(sessionId)) throw new ArgumentException("not a session id", nameof(sessionId));
        string session = resume ? $"--resume {sessionId}" : $"--session-id {sessionId}";
        if (!resume && name != null && CmdSafe(name.Trim())) session += $" --name \"{name.Trim()}\"";
        if (!chat) return $"{wrapper.ShellCommand} {session} {ClaudeWrapper.Flags}" + ClaudeHookArgs;
        string cmd = Path.Combine(Environment.SystemDirectory, "cmd.exe");
        return $"\"{cmd}\" /d /s /c \"\"{wrapper.ScriptPath}\" {ChatStream.ProtocolFlags} {session} {ClaudeWrapper.Flags}\"";
    }

    /// <summary>Text <c>cmd</c> reads as it is written inside double quotes: letters, digits, spaces and a few marks. Anything else (a quote, <c>&amp;</c>, <c>%</c>, <c>^</c>, <c>!</c>) can end the quoting or be expanded.</summary>
    internal static bool CmdSafe(string text) => text.Length > 0 && text.All(c => char.IsLetterOrDigit(c) || c is ' ' or '-' or '_' or '.' or ',' or ':' or '#' or '+' or '@');

    public static string ResumeClaudeCommand(string sessionId, string extraFlags, string launcher = "")
    {
        string cmd = $"{ClaudeExe(launcher)} --resume {sessionId}";
        if (!string.IsNullOrWhiteSpace(extraFlags)) cmd += " " + extraFlags.Trim();
        return cmd + ClaudeHookArgs;
    }

    /// <summary>
    /// A chat session: the same CLI and conversation as <see cref="NewClaudeCommand"/>, spoken to in
    /// stream-json over pipes instead of drawn in a terminal. No hook settings: the stream itself
    /// says what the hooks would.
    /// </summary>
    /// <summary>
    /// The name a chat started fresh under its own id is told. A Claude chat renamed before anything was said has no
    /// transcript for the CLI to have kept the name in (measured, 2.1.x: started again under the same id it has
    /// none, and with <c>--name</c> it has), so the fresh start loses the name unless it is handed on. A terminal's
    /// title is its CLI's to set, and is not a name.
    /// </summary>
    internal static string? NameCarried(HostRecord host) => host.IsChat && host.Title.Trim().Length > 0 ? host.Title.Trim() : null;

    /// <summary>
    /// The model a new chat starts on when none was picked: the CLI's own "Default" entry, by its alias. Without
    /// it the CLI starts on the <c>model</c> saved in the person's settings, which is whatever <c>/model</c> last
    /// chose in any session, so new chats followed the last terminal. The alias is for the session only (measured,
    /// 2.1.325: it resolves to the account's default and leaves the settings file as it was).
    /// </summary>
    public const string DefaultChatModel = "default";

    /// <summary>Whether flags name a model themselves: then that is the choice, and none is added.</summary>
    internal static bool NamesModel(string flags) => System.Text.RegularExpressions.Regex.IsMatch(flags ?? "", @"(^|\s)--model(\s|=|$)");

    public static string NewClaudeChatCommand(string sessionId, string? name, string extraFlags, string model = "", string effort = "")
    {
        string cmd = $"{ClaudeBinaryForChat()} {ChatStream.ProtocolFlags} --session-id {sessionId}";
        if (!string.IsNullOrWhiteSpace(name)) cmd += $" --name \"{name.Replace("\"", "\\\"")}\"";
        if (string.IsNullOrWhiteSpace(model) && !NamesModel(extraFlags)) model = DefaultChatModel;
        if (!string.IsNullOrWhiteSpace(model)) cmd += $" --model \"{model.Trim()}\"";
        if (!string.IsNullOrWhiteSpace(effort)) cmd += $" --effort {effort.Trim()}";
        if (!string.IsNullOrWhiteSpace(extraFlags)) cmd += " " + extraFlags.Trim();
        return cmd;
    }

    /// <summary>
    /// <paramref name="model"/> is the one the session was on: a restart is the same conversation, so it
    /// goes on with the same model. It goes last because the CLI takes the last <c>--model</c> it is
    /// given, and the deck's own flags may name a default one.
    /// </summary>
    public static string ResumeClaudeChatCommand(string sessionId, string extraFlags, string model = "")
    {
        string cmd = $"{ClaudeBinaryForChat()} {ChatStream.ProtocolFlags} --resume {sessionId}";
        if (!string.IsNullOrWhiteSpace(extraFlags)) cmd += " " + extraFlags.Trim();
        if (!string.IsNullOrWhiteSpace(model)) cmd += $" --model \"{model.Trim()}\"";
        return cmd;
    }

    /// <summary>The permission mode and effort a restarted chat session comes back with (see <see cref="HostSpec.RestoreMode"/>).</summary>
    internal sealed record ChatRestore(string Mode, string Effort, string Model = "")
    {
        /// <summary>What the host being replaced last recorded; null for a terminal, which has neither.</summary>
        public static ChatRestore? Of(HostRecord host) => host.IsChat ? new ChatRestore(host.PermissionMode, host.Effort, host.Model) : null;
    }

    /// <summary>
    /// A Codex chat: the app server on plain pipes (<see cref="CodexChat"/>). The same command starts
    /// a conversation and comes back to one; which it is goes in the host's spec, not here.
    /// </summary>
    public static string CodexChatCommand() =>
        CodexExeLocator() is { } exe
            ? $"\"{exe}\" app-server"
            : throw new InvalidOperationException("Codex chat sessions need codex.exe on PATH");

    /// <summary>Test seam: where codex.exe is, without depending on what the machine has installed.</summary>
    internal static Func<string?> CodexExeLocator { get; set; } = () =>
        FindCodexExe(Environment.GetEnvironmentVariable("PATH") ?? "", Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData), File.Exists);

    internal static string? FindCodexExe(string path, string localAppData, Func<string, bool> exists)
    {
        var dirs = path.Split(';', StringSplitOptions.RemoveEmptyEntries | StringSplitOptions.TrimEntries).Select(d => d.Trim('"'))
            .Append(Path.Combine(localAppData, "Programs", "OpenAI", "Codex", "bin"));
        foreach (var dir in dirs)
        {
            string candidate;
            try { candidate = Path.Combine(dir, "codex.exe"); }
            catch (ArgumentException) { continue; }
            if (exists(candidate)) return candidate;
        }
        return null;
    }

    /// <summary>How a new Codex chat treats commands and file changes: as the deck's Codex terminals do. Flags that skip approval mean full access; anything else asks first.</summary>
    public static string CodexChatMode(string codexFlags) =>
        codexFlags.Contains("--dangerously-bypass-approvals-and-sandbox", StringComparison.Ordinal) || codexFlags.Contains("--yolo", StringComparison.Ordinal)
            ? CodexChat.Full : CodexChat.Ask;

    /// <summary>
    /// A chat host starts the CLI itself, with no shell in between to find it, so the binary is named
    /// in full. Only a real executable can be started on pipes; an npm shim (<c>claude.cmd</c>) cannot.
    /// </summary>
    static string ClaudeBinaryForChat() =>
        ClaudeExeLocator() is { } exe
            ? $"\"{exe}\""
            : throw new InvalidOperationException("chat sessions need claude.exe (the native install) on PATH");

    /// <summary>Test seam: where claude.exe is, without depending on what the machine has installed.</summary>
    internal static Func<string?> ClaudeExeLocator { get; set; } = () =>
        FindClaudeExe(Environment.GetEnvironmentVariable("PATH") ?? "", Environment.GetFolderPath(Environment.SpecialFolder.UserProfile), File.Exists);

    internal static string? FindClaudeExe(string path, string home, Func<string, bool> exists)
    {
        var dirs = path.Split(';', StringSplitOptions.RemoveEmptyEntries | StringSplitOptions.TrimEntries).Select(d => d.Trim('"'))
            .Append(Path.Combine(home, ".local", "bin"));
        foreach (var dir in dirs)
        {
            string candidate;
            try { candidate = Path.Combine(dir, "claude.exe"); }
            catch (ArgumentException) { continue; }
            if (exists(candidate)) return candidate;
        }
        return null;
    }

    /// <summary>Plain <c>claude</c>, or a profile's launcher standing in for it (see <see cref="ClaudeProfiles"/>).</summary>
    static string ClaudeExe(string launcher) => string.IsNullOrWhiteSpace(launcher) ? "claude" : launcher.Trim();

    public static string NewCodexCommand(string extraFlags, string model = "", string effort = "")
    {
        string cmd = "codex";
        if (!string.IsNullOrWhiteSpace(model)) cmd += $" -m \"{model.Trim()}\"";
        if (!string.IsNullOrWhiteSpace(effort)) cmd += $" -c model_reasoning_effort=\"{effort.Trim()}\"";
        if (!string.IsNullOrWhiteSpace(extraFlags)) cmd += " " + extraFlags.Trim();
        return cmd + CodexHookArgs;
    }

    public static string ResumeCodexCommand(string threadId, string extraFlags)
    {
        string cmd = $"codex resume {threadId}";
        if (!string.IsNullOrWhiteSpace(extraFlags)) cmd += " " + extraFlags.Trim();
        return cmd + CodexHookArgs;
    }

    public const string AgyDefaultFlags = "--dangerously-skip-permissions";
    public const string AgyDefaultModel = "gemini-4-neon";
    public const string AgyDefaultEffort = "xhigh";

    public static ChatRestore AgyChatDefaults(string model = "", string effort = "") =>
        new("", string.IsNullOrWhiteSpace(effort) ? AgyDefaultEffort : effort.Trim(),
            string.IsNullOrWhiteSpace(model) ? AgyDefaultModel : model.Trim());

    /// <summary>
    /// An Antigravity chat: its Agent Client Protocol server on plain pipes (<see cref="AcpChat"/>).
    /// The flags are the CLI's own, and the one that skips permission prompts holds in this mode too
    /// (measured, agy 1.5.8: no <c>session/request_permission</c> with it).
    /// </summary>
    public static string AgyChatCommand(string extraFlags) =>
        AgyExeLocator() is { } exe
            ? $"\"{exe}\" acp" + (string.IsNullOrWhiteSpace(extraFlags) ? "" : " " + extraFlags.Trim())
            : throw new InvalidOperationException("AGY chat sessions need agy.exe on PATH");

    /// <summary>An OpenCode chat: its Agent Client Protocol server on plain pipes (<see cref="AcpChat"/>).</summary>
    public static string OpenCodeChatCommand() =>
        OpenCodeExeLocator() is { } exe
            ? $"\"{exe}\" acp"
            : throw new InvalidOperationException("OpenCode chat sessions need opencode on PATH");

    /// <summary>An AEH (Agentic Elemental Harness) chat: its Agent Client Protocol server on plain pipes (<see cref="AcpChat"/>).</summary>
    public static string AehChatCommand() =>
        AehExeLocator() is { } exe
            ? $"\"{exe}\" acp"
            : throw new InvalidOperationException("AEH chat sessions need aeh.exe on PATH");

    /// <summary>The command that runs a chat whose agent the host translates for (<see cref="IChatAgent"/>): the same one starts a conversation and comes back to one.</summary>
    public static string TranslatedChatCommand(SessionProvider provider) => provider switch
    {
        SessionProvider.Codex => CodexChatCommand(),
        SessionProvider.Agy => AgyChatCommand(AgyDefaultFlags),
        SessionProvider.OpenCode => OpenCodeChatCommand(),
        SessionProvider.Aeh => AehChatCommand(),
        _ => throw new InvalidOperationException($"{provider} has no translated chat"),
    };

    /// <summary>Test seams: where each agent's executable is, without depending on what the machine has installed.</summary>
    internal static Func<string?> AgyExeLocator { get; set; } = () =>
        FindOnPath("agy.exe", Environment.GetEnvironmentVariable("PATH") ?? "", File.Exists, Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData), "agy", "bin"));

    internal static Func<string?> OpenCodeExeLocator { get; set; } = () =>
        FindOpenCodeExe(Environment.GetEnvironmentVariable("PATH") ?? "", File.Exists);

    internal static Func<string?> AehExeLocator { get; set; } = () =>
        FindOnPath("aeh.exe", Environment.GetEnvironmentVariable("PATH") ?? "", File.Exists, Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.UserProfile), ".local", "bin"));

    /// <summary>The first folder on the path (then any given after it) that holds the file.</summary>
    internal static string? FindOnPath(string file, string path, Func<string, bool> exists, params string[] alsoIn)
    {
        foreach (var dir in path.Split(';', StringSplitOptions.RemoveEmptyEntries | StringSplitOptions.TrimEntries).Select(d => d.Trim('"')).Concat(alsoIn))
        {
            string candidate;
            try { candidate = Path.Combine(dir, file); }
            catch (ArgumentException) { continue; }
            if (exists(candidate)) return candidate;
        }
        return null;
    }

    /// <summary>
    /// OpenCode installs through npm: what is on the path is a <c>.cmd</c> shim, and a chat host starts
    /// its child without a shell, so the executable the shim runs is found beside it.
    /// </summary>
    internal static string? FindOpenCodeExe(string path, Func<string, bool> exists)
    {
        if (FindOnPath("opencode.exe", path, exists) is { } exe) return exe;
        if (FindOnPath("opencode.cmd", path, exists) is not { } shim) return null;
        string native = Path.Combine(Path.GetDirectoryName(shim)!, "node_modules", "@opencode", "cli", "bin", "opencode.exe");
        return exists(native) ? native : null;
    }

    public static string NewAgyCommand(string extraFlags)
    {
        string cmd = "agy";
        if (!string.IsNullOrWhiteSpace(extraFlags)) cmd += " " + extraFlags.Trim();
        return cmd + AgyHookArgs;
    }

    public static string ResumeAgyCommand(string conversationId, string extraFlags)
    {
        string cmd = $"agy --conversation {conversationId}";
        if (!string.IsNullOrWhiteSpace(extraFlags)) cmd += " " + extraFlags.Trim();
        return cmd + AgyHookArgs;
    }

    /// <summary>Filled in by the host once it knows its port and token — see <see cref="Host.Hooks"/>.</summary>
    const string ClaudeHookArgs = " --settings \"" + Host.Hooks.ClaudeSettingsPlaceholder + "\"";
    static readonly string CodexHookArgs = " " + Host.Hooks.CodexArgs(Host.Hooks.CommandPlaceholder);
    const string AgyHookArgs = " --add-dir \"" + Host.Hooks.AgyHooksDirPlaceholder + "\"";

    /// <summary>
    /// The host runs the CLI under pwsh so its own PATH resolution and profile apply, exactly as a
    /// Windows Terminal tab would. <c>-NoExit</c> keeps the pane readable after the CLI exits.
    /// </summary>
    static string WrapInShell(string cmd) =>
        cmd.Length == 0
            ? $"\"{SessionLauncher.ResolvePowerShell()}\" -NoLogo"
            : $"\"{SessionLauncher.ResolvePowerShell()}\" -NoLogo -NoExit -Command \"{cmd.Replace("\"", "\\\"")}\"";

    public static HostRecord Spawn(string sessionId, SessionProvider provider, string command, string cwd, string? title, string initialPrompt = "", string profile = "", string kind = "", ChatRestore? restore = null) =>
        Spawn(sessionId, provider.ToString(), command, cwd, title, initialPrompt, profile, kind, restore);

    /// <summary>A pane with just a shell in it: nothing launched, no hooks, no session id.</summary>
    public static HostRecord SpawnShell(string cwd) => Spawn("", "Shell", "", cwd, "Terminal");

    public static HostRecord Spawn(string sessionId, string provider, string command, string cwd, string? title, string initialPrompt = "", string profile = "", string kind = "", ChatRestore? restore = null)
    {
        Directory.CreateDirectory(HostsDir);
        string id = Guid.NewGuid().ToString("N")[..12];
        // A chat the host translates for (Codex, an ACP agent) has no Claude transcript to read and no Claude command to switch with.
        bool chat = kind == ChatStream.Kind, codexChat = chat && provider != "Claude";
        // A session of a wrapper keeps its files in the wrapper's folder, and moves between conversations on the wrapper.
        var wrapper = ClaudeProfiles.IsWrapper(profile ?? "") ? ClaudeProfiles.Require(profile!) : null;
        string folder = string.IsNullOrWhiteSpace(cwd) ? Environment.GetFolderPath(Environment.SpecialFolder.UserProfile) : cwd;
        var spec = new HostSpec
        {
            Id = id,
            SessionId = sessionId,
            Provider = provider,
            CommandLine = chat ? command : WrapInShell(command),
            Cwd = folder,
            HostsDir = HostsDir,
            InitialPrompt = initialPrompt ?? "",
            Title = title ?? "",
            Profile = profile ?? "",
            Kind = kind ?? "",
            HistoryPath = chat && !codexChat ? SessionScanner.TranscriptPathFor(sessionId, folder, Path.Combine(wrapper?.ConfigDir ?? ClaudeProfiles.DefaultConfigDir, "projects")) : "",
            ClaudeSessionsDir = wrapper?.SessionsDir ?? "",
            ChatModelFixed = wrapper != null,
            RestoreMode = chat ? restore?.Mode ?? "" : "",
            RestoreEffort = chat ? restore?.Effort ?? "" : "",
            RestoreModel = codexChat ? restore?.Model ?? "" : "",
            // Built here, for every chat host however it is started, so none is left unable to switch conversations.
            // (A Codex chat switches inside its app server and needs no command for it.)
            ChatResumeCommand = !chat || codexChat ? ""
                : wrapper != null ? WrapperCommand(wrapper, ChatSessions.SessionPlaceholder, resume: true, chat: true)
                : ResumeClaudeChatCommand(ChatSessions.SessionPlaceholder, Settings.Peek().ResumeFlags),
        };

        var psi = new ProcessStartInfo(HostExe())
        {
            UseShellExecute = false,
            RedirectStandardInput = true,
            RedirectStandardOutput = true,
            CreateNoWindow = true,
            WorkingDirectory = spec.Cwd,
        };
        psi.ArgumentList.Add("--host");
        FreshEnvironment.ApplyTo(psi);
        SessionLauncher.StripFromChild(psi, SessionLauncher.InjectedColorKillSwitchesForChild());
        SessionLauncher.StripFromChild(psi, InheritedSessionMarkers(psi.Environment.Keys));
        var p = Process.Start(psi) ?? throw new InvalidOperationException("could not start host");
        p.StandardInput.Write(JsonSerializer.Serialize(spec));
        p.StandardInput.Close();

        string? ready = p.StandardOutput.ReadLine();
        if (ready != "ready")
            throw new InvalidOperationException($"host did not start (exit {(p.HasExited ? p.ExitCode : -1)})");

        return ReadRecord(Path.Combine(HostsDir, id + ".json")) ?? throw new InvalidOperationException("host wrote no record");
    }

    /// <summary>
    /// The binary a host runs from. Never the app's own exe: a host lives for hours and holds its
    /// image open, which would pin the build in a dev tree and block an installed update from
    /// swapping the exe. Each build is copied once into a stamped folder under the data dir, keyed
    /// by the app exe's write time, and hosts run from there. Stale stamped folders whose hosts
    /// have all exited are removed on the way.
    /// </summary>
    internal static string HostExe()
    {
        string src = Environment.ProcessPath!;
        string srcDir = Path.GetDirectoryName(src)!;
        string stamp = File.GetLastWriteTimeUtc(src).Ticks.ToString();
        string root = Path.Combine(Path.GetDirectoryName(HostsDir)!, "host-bin");
        string dst = Path.Combine(root, stamp);
        string exe = Path.Combine(dst, Path.GetFileName(src));
        if (!File.Exists(exe))
        {
            CopyTree(srcDir, dst);
            if (!File.Exists(exe)) throw new InvalidOperationException("host binary copy failed: " + exe);
        }
        PruneHostBins(root, dst);
        return exe;
    }

    static void CopyTree(string from, string to)
    {
        string tmp = to + ".tmp";
        if (Directory.Exists(tmp)) Directory.Delete(tmp, true);
        foreach (var dir in Directory.GetDirectories(from, "*", SearchOption.AllDirectories))
            Directory.CreateDirectory(Path.Combine(tmp, Path.GetRelativePath(from, dir)));
        Directory.CreateDirectory(tmp);
        foreach (var file in Directory.GetFiles(from, "*", SearchOption.AllDirectories))
        {
            if (file.EndsWith(".pdb", StringComparison.OrdinalIgnoreCase)) continue;
            string rel = Path.GetRelativePath(from, file);
            Directory.CreateDirectory(Path.GetDirectoryName(Path.Combine(tmp, rel))!);
            File.Copy(file, Path.Combine(tmp, rel), overwrite: true);
        }
        Directory.Move(tmp, to);
    }

    /// <summary>
    /// Drop stamped copies nothing runs from any more. A copy a live host reports, or whose exe is
    /// locked by a process, stays whole: a recursive delete would strip the runtime config and
    /// dependencies around a locked exe, and the host's next hook forwarder would then die on the
    /// ".NET Desktop Runtime" dialog.
    /// </summary>
    static void PruneHostBins(string root, string keep)
    {
        var inUse = new HashSet<string>(StringComparer.OrdinalIgnoreCase) { Path.GetFullPath(keep) };
        foreach (var rec in Discover(prune: false))
            if (rec.HostBin.Length > 0) inUse.Add(Path.GetFullPath(rec.HostBin));
        foreach (var dir in Directory.GetDirectories(root))
        {
            if (inUse.Contains(Path.GetFullPath(dir))) continue;
            if (Directory.GetFiles(dir, "*.exe").Any(IsLocked)) continue;
            try { Directory.Delete(dir, true); } catch { }
        }
    }

    /// <summary>Can the file be opened for exclusive access? A running exe cannot.</summary>
    internal static bool IsLocked(string file)
    {
        try
        {
            using var f = File.Open(file, FileMode.Open, FileAccess.ReadWrite, FileShare.None);
            return false;
        }
        catch (IOException) { return true; }
        catch (UnauthorizedAccessException) { return true; }
    }

    /// <summary>
    /// Variables a running Claude or Codex session stamps on its children. If this app was itself
    /// started from inside one (an agent launching it to test, say), every session it hosts would
    /// inherit them and the CLI would believe it was nested. <c>ANTHROPIC_*</c> is deliberately not
    /// on this list: the CPA proxy is configured through it and must reach every session.
    /// </summary>
    public static IEnumerable<string> InheritedSessionMarkers(IEnumerable<string> names) =>
        names.Where(n => n.Equals("CLAUDECODE", StringComparison.OrdinalIgnoreCase)
                      || n.StartsWith("CLAUDE_CODE_", StringComparison.OrdinalIgnoreCase)
                      || n.Equals("CLAUDE_PID", StringComparison.OrdinalIgnoreCase)
                      || n.Equals("CLAUDE_EFFORT", StringComparison.OrdinalIgnoreCase)
                      || n.Equals("CLAUDE_PLUGIN_DATA", StringComparison.OrdinalIgnoreCase)
                      || n.Equals("CODEX_THREAD_ID", StringComparison.OrdinalIgnoreCase))
             .ToList();

    /// <summary>Every host record on disk whose process is still alive. Dead hosts' records are
    /// removed as they are found, so the folder is self-cleaning; a reader that does not own the
    /// folder (the gateway) passes <paramref name="prune"/> false and deletes nothing.</summary>
    public static List<HostRecord> Discover(bool prune = true) => Discover(HostsDir, prune);

    internal static List<HostRecord> Discover(string hostsDir, bool prune)
    {
        var list = new List<HostRecord>();
        if (!Directory.Exists(hostsDir)) return list;
        long boot = HostLiveness.BootTicksUtc();
        foreach (var f in Directory.GetFiles(hostsDir, "*.json"))
        {
            var rec = ReadRecord(f);
            if (rec == null)
            {
                // Unreadable and older than this boot: whatever wrote it died with the previous one.
                if (prune) try { if (File.GetLastWriteTimeUtc(f).Ticks < boot) File.Delete(f); } catch { }
                continue;
            }
            if (IsAlive(rec)) list.Add(rec);
            else if (prune) { try { File.Delete(f); } catch { } }
        }
        return list;
    }

    /// <summary>
    /// Alive means the recorded pid is running and, when the start time can be read, it matches the
    /// record — pid reuse after a reboot must not resurrect a stale record. A start time that cannot
    /// be read (access denied, process exiting) is treated as a match: dropping a live host's record
    /// on a transient read is worse than keeping a dead one for one more scan.
    /// </summary>
    public static bool IsAlive(HostRecord rec)
    {
        Process p;
        try { p = Process.GetProcessById(rec.HostPid); }
        catch { return false; }
        using (p)
        {
            try { if (p.HasExited) return false; } catch { }
            long? start = null;
            try { start = p.StartTime.ToUniversalTime().Ticks; } catch { }
            string name = "";
            try { name = p.ProcessName; } catch { }
            return HostLiveness.Alive(rec.HostStartTicks, start, name, HostLiveness.BootTicksUtc());
        }
    }

    /// <summary>
    /// Tell a host to end its child. One short WebSocket round trip on a background thread; the
    /// host's own job object does the actual killing, so this works with no viewer attached.
    /// </summary>
    public static void Kill(HostRecord rec)
    {
        _ = Task.Run(async () =>
        {
            try
            {
                using var ws = new System.Net.WebSockets.ClientWebSocket();
                using var cts = new CancellationTokenSource(TimeSpan.FromSeconds(5));
                await ws.ConnectAsync(new Uri($"ws://127.0.0.1:{rec.Port}/attach?token={rec.Token}&after={long.MaxValue}"), cts.Token);
                var msg = System.Text.Encoding.UTF8.GetBytes("{\"type\":\"kill\"}");
                await ws.SendAsync(msg, System.Net.WebSockets.WebSocketMessageType.Text, true, cts.Token);
                await Task.Delay(200, cts.Token);
            }
            catch (Exception ex) { App.LogError(ex); }
        });
    }

    /// <summary>The record as the host last wrote it, or null once it is gone.</summary>
    public static HostRecord? Reload(HostRecord rec) => ReadRecord(Path.Combine(HostsDir, rec.Id + ".json"));

    /// <summary>Drop an exited host's record so its row goes away.</summary>
    public static void Forget(HostRecord rec)
    {
        try { File.Delete(Path.Combine(HostsDir, rec.Id + ".json")); } catch { }
    }

    public static HostRecord? ReadRecord(string path)
    {
        for (int i = 0; i < 5; i++)
        {
            try { return JsonSerializer.Deserialize<HostRecord>(File.ReadAllText(path)); }
            catch (IOException) { Thread.Sleep(20); }
            catch { return null; }
        }
        return null;
    }
}
