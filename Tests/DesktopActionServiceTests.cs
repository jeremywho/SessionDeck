using System.ComponentModel;
using System.Diagnostics;
using System.IO;
using System.Text;
using SessionDeck.Daemon;
using SessionDeck.Host;
using Xunit;

namespace SessionDeck.Tests;

[Collection("HostManager exe locators")]
public class DesktopActionServiceTests : IDisposable
{
    readonly string _dir = Path.Combine(Path.GetTempPath(), "sd-actions-" + Guid.NewGuid().ToString("N"));
    readonly string _work;
    readonly string _accounts;
    readonly Func<string?> _claude = HostManager.ClaudeExeLocator;
    readonly Func<string?> _codex = HostManager.CodexExeLocator;
    readonly Func<string?> _agy = HostManager.AgyExeLocator;
    readonly Func<string?> _opencode = HostManager.OpenCodeExeLocator;
    readonly Func<string?> _heretic = ClaudeProfiles.HereticScriptLocator;

    const string Id = "0b6f1c1e-5a53-4e0b-9a0a-3f2f8a6f1d11";

    readonly List<string> _calls = new();
    readonly List<StartPlan> _spawned = new();
    readonly List<ProcessStartInfo> _launched = new();

    public DesktopActionServiceTests()
    {
        _work = Path.Combine(_dir, "work");
        _accounts = Path.Combine(_dir, "accounts");
        Directory.CreateDirectory(_work);
        Directory.CreateDirectory(_accounts);
        HostManager.ClaudeExeLocator = () => @"C:\Tools\claude.exe";
        HostManager.CodexExeLocator = () => @"C:\Tools\codex.exe";
        HostManager.AgyExeLocator = () => @"C:\Tools\agy.exe";
        HostManager.OpenCodeExeLocator = () => @"C:\Tools\opencode.exe";
        ClaudeProfiles.HereticScriptLocator = () => null;
        ClaudeProfiles.ForgetWrappers();
    }

    public void Dispose()
    {
        HostManager.ClaudeExeLocator = _claude;
        HostManager.CodexExeLocator = _codex;
        HostManager.AgyExeLocator = _agy;
        HostManager.OpenCodeExeLocator = _opencode;
        ClaudeProfiles.HereticScriptLocator = _heretic;
        ClaudeProfiles.ForgetWrappers();
        try { Directory.Delete(_dir, true); } catch (IOException) { }
    }

    static Settings Flags() => new() { ResumeFlags = "--claude-flag", CodexFlags = "--codex-flag" };

    /// <summary>A service whose every side effect is recorded, in order, and none is real.</summary>
    DesktopActionService Service(
        Func<string, bool, bool>? canResume = null,
        Func<string, string, bool, string, bool>? hasTranscript = null,
        Func<Task<bool>>? ensureCodex = null,
        Func<HostRecord, HostRecord?>? reload = null,
        Func<HostRecord, bool>? hostAlive = null,
        Action<int>? killTree = null,
        Func<StartPlan, HostRecord>? spawn = null,
        Func<string, bool>? fileExists = null,
        Func<string, bool>? folderExists = null,
        Action<ProcessStartInfo>? launch = null,
        Func<SessionInfo, bool>? activate = null,
        Func<IReadOnlyList<string>>? wrapperDirs = null,
        Func<string, string>? profileOfDir = null,
        Func<bool>? hereticAvailable = null) => new()
    {
        Spawn = spawn ?? (plan =>
        {
            _spawned.Add(plan);
            _calls.Add("spawn");
            return new HostRecord { Id = "new" + _spawned.Count, Port = 40000 + _spawned.Count, Token = "TOK", Kind = plan.Kind, Provider = plan.Provider, SessionId = plan.SessionId, Cwd = plan.Cwd };
        }),
        KillHost = h => _calls.Add("kill:" + h.Id),
        ForgetHost = h => _calls.Add("forget-host:" + h.Id),
        ReloadHost = reload ?? (h => null),
        HostAlive = hostAlive ?? (_ => false),
        ForgetSession = id => _calls.Add("forget-session:" + id),
        EnsureCodexCurrent = ensureCodex ?? (() => { _calls.Add("codex-update"); return Task.FromResult(true); }),
        CanResume = canResume ?? ((_, _) => true),
        HasTranscript = hasTranscript ?? ((_, _, _, _) => true),
        WrapperConfigDirs = wrapperDirs ?? (() => Array.Empty<string>()),
        ProfileOfConfigDir = profileOfDir ?? (_ => ""),
        ConfigDirFor = p => p.Length == 0 ? "" : @"C:\cfg\" + p,
        HereticAvailable = hereticAvailable ?? (() => false),
        AccountsRoot = _accounts,
        KillProcessTree = killTree ?? (pid => _calls.Add("kill-tree:" + pid)),
        FileExists = fileExists ?? (_ => false),
        FolderExists = folderExists ?? (_ => false),
        Launch = launch ?? (psi => { _launched.Add(psi); _calls.Add("launch"); }),
        Activate = activate ?? (_ => true),
        Delay = _ => Task.CompletedTask,
        Log = _ => { },
        LogError = _ => { },
        HomeDir = _work,
    };

    // ---------------- OpenLink ----------------

    [Fact]
    public void A_web_address_goes_to_the_browser()
    {
        var r = Service().OpenLink("https://example.com/a?b=1");
        Assert.Equal(new OpenLinkResult("web", "https://example.com/a?b=1", true), r);
        var psi = Assert.Single(_launched);
        Assert.Equal("https://example.com/a?b=1", psi.FileName);
        Assert.True(psi.UseShellExecute);
    }

    [Theory]
    [InlineData(@"C:\work\notes.md")]
    [InlineData(@"C:\work\shot.png")]
    [InlineData("file:///C:/work/shot.png")]
    public void A_file_that_is_looked_at_opens_with_its_default_program(string link)
    {
        var r = Service(fileExists: p => p.EndsWith(".md") || p.EndsWith(".png")).OpenLink(link);
        Assert.Equal("open", r.Action);
        Assert.True(r.Opened);
        var psi = Assert.Single(_launched);
        Assert.Equal(r.Target, psi.FileName);
        Assert.StartsWith(@"C:\work\", psi.FileName);
        Assert.True(psi.UseShellExecute);
    }

    [Theory]
    [InlineData(@"C:\work\run.ps1")]
    [InlineData(@"C:\work\setup.exe")]
    public void A_file_that_could_run_is_only_shown_in_its_folder(string link)
    {
        var r = Service(fileExists: _ => true).OpenLink(link);
        Assert.Equal(new OpenLinkResult("show", link, true), r);
        var psi = Assert.Single(_launched);
        Assert.Equal("explorer.exe", psi.FileName);
        Assert.Equal($"/select,\"{link}\"", psi.Arguments);
        Assert.False(psi.UseShellExecute);
    }

    [Fact]
    public void A_folder_opens_in_explorer_and_a_missing_file_opens_the_folder_it_would_be_in()
    {
        var svc = Service(folderExists: p => p == @"C:\work");
        Assert.Equal(new OpenLinkResult("folder", @"C:\work", true), svc.OpenLink(@"C:\work"));
        Assert.Equal(new OpenLinkResult("folder", @"C:\work", true), svc.OpenLink(@"C:\work\not-yet.png"));
        Assert.All(_launched, psi =>
        {
            Assert.Equal("explorer.exe", psi.FileName);
            Assert.Equal("\"C:\\work\"", psi.Arguments);
            Assert.False(psi.UseShellExecute);
        });
        Assert.Equal(2, _launched.Count);
    }

    [Theory]
    [InlineData(@"\\server\share\a.png")]
    [InlineData("file://server/share/a.png")]
    [InlineData(@"C:\a.exe:b.png")]
    [InlineData("ftp://example.com/a")]
    [InlineData("")]
    public void A_share_a_stream_or_another_scheme_is_never_opened_or_even_asked_about(string link)
    {
        var asked = new List<string>();
        var r = Service(fileExists: p => { asked.Add(p); return true; }, folderExists: p => { asked.Add(p); return true; }).OpenLink(link);
        Assert.Equal(new OpenLinkResult("none", "", false), r);
        Assert.Empty(_launched);
        Assert.Empty(asked);
    }

    [Fact]
    public void A_launch_that_fails_is_reported_as_not_opened()
    {
        var r = Service(launch: _ => throw new Win32Exception(2)).OpenLink("https://example.com");
        Assert.Equal(new OpenLinkResult("web", "https://example.com", false), r);
    }

    // ---------------- StartSession ----------------

    [Fact]
    public void A_claude_terminal_is_planned_spawned_and_its_folder_remembered()
    {
        var remembered = new List<string>();
        var r = Service().StartSession(new DesktopStartRequest("Claude", _work, Name: "fix it"), Flags(), remembered.Add);

        var plan = Assert.Single(_spawned);
        Assert.Equal("Claude", plan.Provider);
        Assert.True(Guid.TryParse(plan.SessionId, out _));
        Assert.StartsWith($"claude --session-id {plan.SessionId} --name \"fix it\" --claude-flag", plan.Command);
        Assert.Equal(_work, plan.Cwd);
        Assert.Equal("fix it", plan.Title);
        Assert.Equal("", plan.Kind);
        Assert.Equal(new[] { _work }, remembered);
        Assert.Equal(new HostLaunchResult("new1", 40001, "TOK", "", "Claude"), r);
    }

    [Fact]
    public void A_claude_chat_runs_the_cli_itself()
    {
        Service().StartSession(new DesktopStartRequest("claude", _work, Chat: true), Flags());
        var plan = Assert.Single(_spawned);
        Assert.Equal(ChatStream.Kind, plan.Kind);
        Assert.StartsWith("\"C:\\Tools\\claude.exe\" ", plan.Command);
        Assert.Contains("--session-id " + plan.SessionId, plan.Command);
    }

    [Fact]
    public void Codex_agy_opencode_and_shell_are_planned_as_the_desktop_plans_them()
    {
        var svc = Service();
        svc.StartSession(new DesktopStartRequest("Codex", _work, Model: "gpt-x"), Flags());
        svc.StartSession(new DesktopStartRequest("Agy", _work), Flags());
        svc.StartSession(new DesktopStartRequest("Agy", _work, Chat: true), Flags());
        svc.StartSession(new DesktopStartRequest("OpenCode", _work, Chat: true), Flags());
        svc.StartSession(new DesktopStartRequest("Shell", _work), Flags());
        svc.StartSession(new DesktopStartRequest("Terminal", _work), Flags());

        Assert.Equal(new[] { "Codex", "Agy", "Agy", "OpenCode", "Shell", "Shell" }, _spawned.Select(p => p.Provider));
        Assert.StartsWith("codex -m \"gpt-x\" --codex-flag", _spawned[0].Command);
        Assert.Equal("", _spawned[0].SessionId);
        Assert.StartsWith("agy --dangerously-skip-permissions", _spawned[1].Command);
        Assert.Equal("AGY", _spawned[1].Title);
        Assert.Equal("\"C:\\Tools\\agy.exe\" acp --dangerously-skip-permissions", _spawned[2].Command);
        Assert.Equal(ChatStream.Kind, _spawned[2].Kind);
        Assert.Equal(HostManager.AgyDefaultModel, _spawned[2].Restore!.Model);
        Assert.Equal("\"C:\\Tools\\opencode.exe\" acp", _spawned[3].Command);
        Assert.Equal("", _spawned[4].Command);
        Assert.Equal("Terminal", _spawned[4].Title);
    }

    [Fact]
    public void A_blank_folder_starts_at_home_and_is_not_remembered()
    {
        var remembered = new List<string>();
        Service().StartSession(new DesktopStartRequest("Shell"), Flags(), remembered.Add);
        Assert.Equal(Environment.GetFolderPath(Environment.SpecialFolder.UserProfile), Assert.Single(_spawned).Cwd);
        Assert.Empty(remembered);
    }

    [Fact]
    public void A_folder_that_is_not_there_or_an_unknown_provider_starts_nothing()
    {
        var remembered = new List<string>();
        var svc = Service();
        Assert.Null(svc.StartSession(new DesktopStartRequest("Claude", Path.Combine(_dir, "missing")), Flags(), remembered.Add));
        Assert.Null(svc.StartSession(new DesktopStartRequest("Gemini", _work), Flags(), remembered.Add));
        Assert.Empty(_spawned);
        Assert.Empty(remembered);
    }

    [Fact]
    public void A_missing_cli_is_an_error_not_a_session()
    {
        HostManager.ClaudeExeLocator = () => null;
        var ex = Assert.Throws<InvalidOperationException>(() => Service().StartSession(new DesktopStartRequest("Claude", _work, Chat: true), Flags()));
        Assert.Contains("claude.exe", ex.Message);
        Assert.Empty(_spawned);
    }

    [Fact]
    public void A_named_account_runs_its_launcher_with_the_same_flags_and_records_the_profile()
    {
        string script = WriteAccount("work", "$env:CLAUDE_CONFIG_DIR = 'C:\\accounts\\work\\home'\r\nclaude @args\r\n");
        Service().StartSession(new DesktopStartRequest("Claude", _work, Profile: "work"), Flags());
        var plan = Assert.Single(_spawned);
        Assert.Equal("work", plan.Profile);
        Assert.Equal("Claude", plan.Provider);
        Assert.StartsWith($"& '{script}' --session-id {plan.SessionId} --claude-flag", plan.Command);
    }

    [Fact]
    public void A_named_account_that_is_gone_or_asked_for_as_a_chat_never_falls_back_to_the_default_login()
    {
        WriteAccount("work", "claude @args\r\n");
        var svc = Service();
        Assert.Contains("No launcher", Assert.Throws<InvalidOperationException>(() => svc.StartSession(new DesktopStartRequest("Claude", _work, Profile: "gone"), Flags())).Message);
        Assert.Throws<InvalidOperationException>(() => svc.StartSession(new DesktopStartRequest("Claude", _work, Chat: true, Profile: "work"), Flags()));
        Assert.Throws<InvalidOperationException>(() => svc.StartSession(new DesktopStartRequest("Codex", _work, Profile: "work"), Flags()));
        Assert.Empty(_spawned);
    }

    [Fact]
    public void The_heretic_profile_starts_through_its_wrapper_and_is_an_error_without_it()
    {
        var svc = Service();
        Assert.Throws<InvalidOperationException>(() => svc.StartSession(new DesktopStartRequest("Claude", _work, Profile: ClaudeProfiles.Heretic), Flags()));
        Assert.Empty(_spawned);

        string script = Path.Combine(_dir, "claude-heretic.cmd");
        File.WriteAllText(script, "@echo off\r\nclaude %*\r\n");
        ClaudeProfiles.HereticScriptLocator = () => script;
        ClaudeProfiles.ForgetWrappers();
        svc.StartSession(new DesktopStartRequest("Claude", _work, Profile: ClaudeProfiles.Heretic, Chat: true), Flags());
        var plan = Assert.Single(_spawned);
        Assert.Equal(ClaudeProfiles.Heretic, plan.Profile);
        Assert.Equal(ChatStream.Kind, plan.Kind);
        Assert.Contains(script, plan.Command);
        Assert.Contains(ClaudeWrapper.Flags, plan.Command);
        Assert.DoesNotContain("--claude-flag", plan.Command);
    }

    [Fact]
    public void Null_fields_from_json_are_read_as_empty()
    {
        Service().StartSession(new DesktopStartRequest("Shell", _work, null!, null!, null!, null!, false, null!), Flags());
        Assert.Equal("Shell", Assert.Single(_spawned).Provider);
    }

    string WriteAccount(string name, string body)
    {
        string dir = Path.Combine(_accounts, name);
        Directory.CreateDirectory(dir);
        string script = Path.Combine(dir, $"claude-{name}.ps1");
        File.WriteAllText(script, body);
        return script;
    }

    // ---------------- RestartSessionAsync ----------------

    HostRecord LiveHost(string provider = "Claude", string kind = "", string sessionId = Id) =>
        new() { Id = "old", SessionId = sessionId, Provider = provider, Cwd = _work, Title = "named", Kind = kind, Port = 1, Token = "OLD", TranscriptPath = @"C:\t\" + Id + ".jsonl" };

    [Fact]
    public async Task A_restart_kills_waits_spawns_the_resumed_session_then_forgets_the_old_host()
    {
        int reloads = 0;
        var svc = Service(reload: h => ++reloads < 3 ? new HostRecord { Id = h.Id, HostPid = 1 } : null, hostAlive: _ => true);

        var r = await svc.RestartSessionAsync(LiveHost(), null, Flags());

        Assert.Equal(new[] { "kill:old", "spawn", "forget-host:old" }, _calls);
        Assert.Equal(3, reloads);
        var plan = Assert.Single(_spawned);
        Assert.Equal(Id, plan.SessionId);
        Assert.StartsWith($"claude --resume {Id} --claude-flag", plan.Command);
        Assert.Equal(_work, plan.Cwd);
        Assert.Equal("named", plan.Title);
        Assert.Equal(new HostRestartResult("old", "new1", 40001, "TOK", "", "Claude"), r);
    }

    [Fact]
    public async Task The_live_session_id_and_transcript_win_over_the_host_record()
    {
        const string moved = "1c9f0d2e-6b64-4f1c-8b1b-4a3a9b7a2e22";
        string? asked = null;
        var svc = Service(canResume: (path, _) => { asked = path; return false; });
        var info = new SessionInfo { SessionId = moved, Provider = SessionProvider.Claude, TranscriptPath = @"C:\t\moved.jsonl" };
        await svc.RestartSessionAsync(LiveHost(), info, Flags());
        Assert.Equal(@"C:\t\moved.jsonl", asked);
        var plan = Assert.Single(_spawned);
        Assert.Equal(moved, plan.SessionId);
        Assert.StartsWith($"claude --session-id {moved}", plan.Command);
    }

    [Fact]
    public async Task An_exited_host_is_not_killed_again()
    {
        var host = LiveHost();
        host.ExitCode = 0;
        await Service().RestartSessionAsync(host, null, Flags());
        Assert.Equal(new[] { "spawn", "forget-host:old" }, _calls);
    }

    [Fact]
    public async Task A_codex_restart_updates_codex_first_and_goes_on_when_the_update_fails()
    {
        var svc = Service(ensureCodex: () => { _calls.Add("codex-update"); return Task.FromResult(false); });
        var r = await svc.RestartSessionAsync(LiveHost("Codex"), null, Flags());
        Assert.Equal(new[] { "codex-update", "kill:old", "spawn", "forget-host:old" }, _calls);
        Assert.StartsWith($"codex resume {Id} --codex-flag", Assert.Single(_spawned).Command);
        Assert.Equal("Codex", r.Provider);
    }

    [Fact]
    public async Task A_chat_comes_back_as_a_chat_on_its_model_mode_and_effort()
    {
        var host = LiveHost(kind: ChatStream.Kind);
        host.Model = "claude-opus-5";
        host.PermissionMode = "plan";
        host.Effort = "high";
        await Service().RestartSessionAsync(host, null, Flags());
        var plan = Assert.Single(_spawned);
        Assert.Equal(ChatStream.Kind, plan.Kind);
        Assert.Equal($"\"C:\\Tools\\claude.exe\" {ChatStream.ProtocolFlags} --resume {Id} --claude-flag --model \"claude-opus-5\"", plan.Command);
        Assert.Equal(new HostManager.ChatRestore("plan", "high", "claude-opus-5"), plan.Restore);
    }

    [Theory]
    [InlineData("Agy", "\"C:\\Tools\\agy.exe\" acp --dangerously-skip-permissions")]
    [InlineData("Codex", "\"C:\\Tools\\codex.exe\" app-server")]
    [InlineData("OpenCode", "\"C:\\Tools\\opencode.exe\" acp")]
    public async Task A_translated_chat_restarts_its_agent_server_under_the_same_session(string provider, string command)
    {
        await Service().RestartSessionAsync(LiveHost(provider, ChatStream.Kind), null, Flags());
        var plan = Assert.Single(_spawned);
        Assert.Equal(command, plan.Command);
        Assert.Equal(Id, plan.SessionId);
        Assert.Equal(provider, plan.Provider);
    }

    [Fact]
    public async Task An_agy_terminal_resumes_its_conversation()
    {
        await Service().RestartSessionAsync(LiveHost("Agy"), null, Flags());
        Assert.StartsWith($"agy --conversation {Id} --dangerously-skip-permissions", Assert.Single(_spawned).Command);
    }

    [Fact]
    public async Task A_shell_restarts_as_a_fresh_shell_in_its_folder()
    {
        var host = LiveHost("Shell", sessionId: "");
        host.Title = "Terminal";
        var r = await Service().RestartSessionAsync(host, null, Flags());
        var plan = Assert.Single(_spawned);
        Assert.Equal(("Shell", "", "", _work), (plan.Provider, plan.Command, plan.SessionId, plan.Cwd));
        Assert.Equal("old", r.OldHostId);
    }

    [Fact]
    public async Task A_session_with_no_id_is_refused_before_anything_is_killed()
    {
        await Assert.ThrowsAsync<InvalidOperationException>(() => Service().RestartSessionAsync(LiveHost("Agy", ChatStream.Kind, sessionId: ""), null, Flags()));
        Assert.Empty(_calls);
    }

    [Fact]
    public async Task A_failed_spawn_leaves_the_old_record_in_place()
    {
        var svc = Service(spawn: _ => throw new InvalidOperationException("host did not start"));
        await Assert.ThrowsAsync<InvalidOperationException>(() => svc.RestartSessionAsync(LiveHost(), null, Flags()));
        Assert.DoesNotContain(_calls, c => c.StartsWith("forget-host"));
    }

    [Fact]
    public async Task A_spawn_override_gets_the_built_command_and_replaces_the_default_spawn()
    {
        string? given = null;
        var r = await Service().RestartSessionAsync(LiveHost("Codex"), null, Flags(),
            cmd => { given = cmd; _calls.Add("override"); return new HostRecord { Id = "ovr", Port = 9, Token = "T", Provider = "Codex" }; });
        Assert.StartsWith($"codex resume {Id} --codex-flag", given);
        Assert.Empty(_spawned);
        Assert.Equal(new[] { "codex-update", "kill:old", "override", "forget-host:old" }, _calls);
        Assert.Equal(new HostRestartResult("old", "ovr", 9, "T", "", "Codex"), r);
    }

    [Fact]
    public async Task A_spawn_override_that_starts_nothing_leaves_the_old_record_in_place()
    {
        await Assert.ThrowsAsync<InvalidOperationException>(() => Service().RestartSessionAsync(LiveHost(), null, Flags(), _ => null));
        Assert.DoesNotContain(_calls, c => c.StartsWith("forget-host"));
    }

    [Fact]
    public async Task A_second_restart_of_the_same_host_is_refused_while_the_first_runs()
    {
        var gate = new TaskCompletionSource<bool>();
        var svc = Service(ensureCodex: () => gate.Task);
        var first = svc.RestartSessionAsync(LiveHost("Codex"), null, Flags());
        await Assert.ThrowsAsync<InvalidOperationException>(() => svc.RestartSessionAsync(LiveHost("Codex"), null, Flags()));
        gate.SetResult(true);
        await first;
        Assert.Single(_spawned);
        await svc.RestartSessionAsync(LiveHost("Codex"), null, Flags());
        Assert.Equal(2, _spawned.Count);
    }

    // ---------------- end / remove ----------------

    [Fact]
    public void Ending_a_session_forgets_its_live_id_and_kills_its_host()
    {
        Service().EndSession(LiveHost(), "live-id");
        Assert.Equal(new[] { "forget-session:live-id", "kill:old" }, _calls);
    }

    [Fact]
    public void Ending_an_exited_host_forgets_the_session_and_its_record()
    {
        var host = LiveHost();
        host.ExitCode = 1;
        Service().EndSession(host);
        Assert.Equal(new[] { "forget-session:" + Id, "forget-host:old" }, _calls);
    }

    [Fact]
    public void Forgetting_an_exited_host_drops_its_session_and_its_record()
    {
        Service().ForgetExitedHost(LiveHost(), null);
        Assert.Equal(new[] { "forget-session:" + Id, "forget-host:old" }, _calls);
    }

    // ---------------- AdoptExternal ----------------

    [Fact]
    public void Adopting_kills_the_external_tree_before_resuming_it_in_a_host()
    {
        var r = Service().AdoptExternal(new AdoptRequest(Id, 4242, "Claude", _work, "outside"), Flags());
        Assert.Equal(new[] { "kill-tree:4242", "spawn" }, _calls);
        var plan = Assert.Single(_spawned);
        Assert.StartsWith($"claude --resume {Id} --claude-flag", plan.Command);
        Assert.Equal(("Claude", _work, "outside", ""), (plan.Provider, plan.Cwd, plan.Title, plan.Kind));
        Assert.Equal("new1", r.HostId);
    }

    [Fact]
    public void Adopting_a_claude_session_with_no_conversation_on_disk_kills_nothing()
    {
        var ex = Assert.Throws<InvalidOperationException>(() =>
            Service(hasTranscript: (_, _, _, _) => false).AdoptExternal(new AdoptRequest(Id, 4242, "Claude", _work), Flags()));
        Assert.Contains("nothing to resume", ex.Message);
        Assert.Empty(_calls);
    }

    [Fact]
    public void Adopting_a_codex_thread_resumes_it_with_the_codex_flags()
    {
        Service(hasTranscript: (_, _, _, _) => false).AdoptExternal(new AdoptRequest(Id, 7, "Codex", _work), Flags());
        Assert.Equal(new[] { "kill-tree:7", "spawn" }, _calls);
        Assert.StartsWith($"codex resume {Id} --codex-flag", Assert.Single(_spawned).Command);
    }

    [Fact]
    public void A_session_found_in_a_wrappers_folder_comes_back_on_that_wrapper()
    {
        string script = Path.Combine(_dir, "claude-heretic.cmd");
        File.WriteAllText(script, "@echo off\r\nclaude %*\r\n");
        ClaudeProfiles.HereticScriptLocator = () => script;
        ClaudeProfiles.ForgetWrappers();
        var svc = Service(
            hasTranscript: (_, _, _, dir) => dir == @"D:\heretic",
            wrapperDirs: () => new[] { @"D:\heretic" },
            profileOfDir: dir => dir == @"D:\heretic" ? ClaudeProfiles.Heretic : "");
        svc.AdoptExternal(new AdoptRequest(Id, 9, "Claude", _work), Flags());
        var plan = Assert.Single(_spawned);
        Assert.Equal(ClaudeProfiles.Heretic, plan.Profile);
        Assert.Contains(script, plan.Command);
        Assert.Contains("--resume " + Id, plan.Command);
    }

    [Fact]
    public void A_kill_that_fails_starts_nothing()
    {
        var svc = Service(killTree: _ => throw new ArgumentException("no such process"));
        var ex = Assert.Throws<InvalidOperationException>(() => svc.AdoptExternal(new AdoptRequest(Id, 5, "Codex", _work), Flags()));
        Assert.Contains("Could not stop the external session", ex.Message);
        Assert.Empty(_spawned);
    }

    [Theory]
    [InlineData("not-an-id; calc", 5, "Codex")]
    [InlineData("{" + Id + "}", 5, "Codex")]
    [InlineData("(" + Id + ")", 5, "Codex")]
    [InlineData("0b6f1c1e5a534e0b9a0a3f2f8a6f1d11", 5, "Codex")]
    [InlineData(Id, 0, "Codex")]
    [InlineData(Id, 5, "Gemini")]
    [InlineData(Id, 5, "OpenCode")]
    public void An_adopt_request_that_cannot_be_right_kills_nothing(string sessionId, int pid, string provider)
    {
        Assert.ThrowsAny<Exception>(() => Service().AdoptExternal(new AdoptRequest(sessionId, pid, provider, _work), Flags()));
        Assert.Empty(_calls);
    }

    // ---------------- SpawnMcpAuth ----------------

    [Fact]
    public void The_mcp_login_is_an_agy_terminal_in_the_chats_folder_that_opens_mcp()
    {
        var r = Service().SpawnMcpAuth(LiveHost("Agy", ChatStream.Kind), "github");
        var plan = Assert.Single(_spawned);
        Assert.Equal(("Agy", "", _work, "AGY /mcp (github)", "/mcp", ""), (plan.Provider, plan.SessionId, plan.Cwd, plan.Title, plan.Prompt, plan.Kind));
        Assert.StartsWith("agy --dangerously-skip-permissions", plan.Command);
        Assert.Equal(new HostLaunchResult("new1", 40001, "TOK", "", "Agy"), r);
    }

    [Fact]
    public void The_mcp_login_with_no_server_or_folder_is_plain_and_at_home()
    {
        var host = LiveHost("Agy", ChatStream.Kind);
        host.Cwd = "";
        Service().SpawnMcpAuth(host, "");
        var plan = Assert.Single(_spawned);
        Assert.Equal(("AGY /mcp", _work), (plan.Title, plan.Cwd));
    }

    // ---------------- FocusExternal ----------------

    [Fact]
    public void Focusing_hands_the_session_to_the_window_activator()
    {
        SessionInfo? seen = null;
        var svc = Service(activate: s => { seen = s; return true; });
        Assert.True(svc.FocusExternal(321, Id, _work));
        Assert.Equal((321, Id, _work), (seen!.Pid, seen.SessionId, seen.Cwd));
        Assert.False(svc.FocusExternal(0, Id, _work));
        Assert.False(Service(activate: _ => throw new InvalidOperationException()).FocusExternal(1, Id, _work));
    }

    // ---------------- ListProfiles ----------------

    [Fact]
    public void Profiles_list_the_accounts_and_say_whether_heretic_is_there()
    {
        WriteAccount("work", "$env:CLAUDE_CONFIG_DIR = 'C:\\accounts\\work\\home'\r\n& claude @args\r\n");
        WriteAccount("alpha", "& claude @args\r\n");
        WriteAccount("twice", "$env:CLAUDE_CONFIG_DIR = 'C:\\a'\r\n$env:CLAUDE_CONFIG_DIR = 'C:\\b'\r\n");
        WriteAccount("relative", "$env:CLAUDE_CONFIG_DIR = 'home'\r\n");
        Directory.CreateDirectory(Path.Combine(_accounts, "noscript"));

        var r = Service(hereticAvailable: () => true).ListProfiles();
        Assert.True(r.HereticAvailable);
        Assert.Equal(new[]
        {
            new ClaudeProfileDto("alpha", "", "alpha"),
            new ClaudeProfileDto("relative", "", "relative"),
            new ClaudeProfileDto("twice", "", "twice"),
            new ClaudeProfileDto("work", @"C:\accounts\work\home", "work"),
        }, r.Accounts);
        Assert.False(Service().ListProfiles().HereticAvailable);
    }

    // ---------------- firewall ----------------

    [Theory]
    [InlineData(1)]
    [InlineData(7420)]
    [InlineData(65535)]
    public void The_firewall_command_is_the_settings_windows_elevated_rule(int port)
    {
        var psi = DesktopActionService.BuildFirewallCommand(port);
        Assert.Equal("powershell.exe", psi.FileName);
        Assert.True(psi.UseShellExecute);
        Assert.Equal("runas", psi.Verb);
        const string prefix = "-NoProfile -WindowStyle Hidden -EncodedCommand ";
        Assert.StartsWith(prefix, psi.Arguments);
        string script = Encoding.Unicode.GetString(Convert.FromBase64String(psi.Arguments[prefix.Length..]));
        Assert.Equal(
            $"netsh advfirewall firewall delete rule name=\"SessionDeck gateway\" ; netsh advfirewall firewall add rule name=\"SessionDeck gateway\" dir=in action=allow protocol=TCP localport={port} profile=private",
            script);
    }

    [Theory]
    [InlineData(0)]
    [InlineData(-1)]
    [InlineData(65536)]
    public void A_port_out_of_range_is_refused_and_nothing_is_launched(int port)
    {
        Assert.Throws<ArgumentOutOfRangeException>(() => DesktopActionService.BuildFirewallCommand(port));
        var r = Service().AllowFirewall(port);
        Assert.False(r.Ok);
        Assert.NotEmpty(r.Error);
        Assert.Empty(_launched);
    }

    [Fact]
    public void Allowing_the_firewall_launches_it_and_a_declined_prompt_is_not_ok()
    {
        var ok = Service().AllowFirewall(7420);
        Assert.Equal(new FirewallResult(true), ok);
        Assert.Equal("runas", Assert.Single(_launched).Verb);

        var declined = Service(launch: _ => throw new Win32Exception(1223)).AllowFirewall(7420);
        Assert.False(declined.Ok);
        Assert.StartsWith("Firewall rule not added: ", declined.Error);
    }
}
