using SessionDeck.Daemon;
using SessionDeck.Host;
using Xunit;

namespace SessionDeck.Tests;

[Collection("HostManager exe locators")]
public class OrphanRestoreTests : IDisposable
{
    readonly Func<string?> _claude = HostManager.ClaudeExeLocator;
    readonly Func<string?> _codex = HostManager.CodexExeLocator;
    readonly Func<string?> _agy = HostManager.AgyExeLocator;
    readonly Func<string?> _opencode = HostManager.OpenCodeExeLocator;
    readonly Func<string?> _heretic = ClaudeProfiles.HereticScriptLocator;

    static readonly long Now = new DateTimeOffset(2026, 12, 20, 9, 0, 0, TimeSpan.Zero).ToUnixTimeMilliseconds();
    static readonly long Day = (long)TimeSpan.FromDays(1).TotalMilliseconds;

    const string ClaudeId = "11111111-1111-4111-8111-111111111111";
    const string CodexId = "22222222-2222-4222-8222-222222222222";
    const string AgyId = "33333333-3333-4333-8333-333333333333";
    const string ChatId = "44444444-4444-4444-8444-444444444444";
    const string ChildId = "55555555-5555-4555-8555-555555555555";

    public OrphanRestoreTests()
    {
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
    }

    static SavedSession Saved(string id, SessionProvider provider = SessionProvider.Claude, long ageMs = 60_000, string kind = "", string profile = "", string name = "", string cwd = @"C:\work") =>
        new() { Id = id, Provider = provider, LastSeen = Now - ageMs, Kind = kind, Profile = profile, Name = name, Cwd = cwd };

    static HashSet<string> None() => new(StringComparer.OrdinalIgnoreCase);

    static Func<string, bool> NoCodexLive => _ => false;

    [Fact]
    public void A_daemon_restarted_beside_its_running_hosts_resumes_nothing()
    {
        var saved = new[] { Saved(ClaudeId), Saved(AgyId, SessionProvider.Agy), Saved(ChatId, kind: ChatStream.Kind), Saved(CodexId, SessionProvider.Codex) };
        var running = new[]
        {
            new HostRecord { Id = "h1", SessionId = ClaudeId, Provider = "Claude" },
            new HostRecord { Id = "h2", SessionId = ChatId, Provider = "Claude", Kind = ChatStream.Kind },
            new HostRecord { Id = "h3", SessionId = CodexId, Provider = "Codex" },
            new HostRecord { Id = "h4", SessionId = AgyId, Provider = "Codex" },
        };
        var live = OrphanRestore.LiveIds(Array.Empty<string>(), OrphanRestore.HostedConversations(running), OrphanRestore.ChildConversations(running));

        Assert.Empty(OrphanRestore.ComputeOrphaned(saved, live, NoCodexLive, Now));
        Assert.Equal(4, OrphanRestore.ComputeOrphaned(saved, None(), NoCodexLive, Now).Count);
    }

    [Fact]
    public void A_codex_thread_under_a_running_host_is_live_even_when_no_process_is_seen_holding_its_rollout()
    {
        var saved = new[] { Saved(CodexId, SessionProvider.Codex) };
        Assert.Empty(OrphanRestore.ComputeOrphaned(saved, new HashSet<string>(new[] { CodexId }), NoCodexLive, Now));
        Assert.Empty(OrphanRestore.ComputeOrphaned(saved, None(), id => id == CodexId, Now));
        Assert.Single(OrphanRestore.ComputeOrphaned(saved, None(), NoCodexLive, Now));
    }

    [Fact]
    public void A_conversation_a_live_pane_fanned_out_to_is_never_resumed()
    {
        var pane = new HostRecord { Id = "p", SessionId = "", Provider = "Codex", ChildConversations = { ChildId.ToUpperInvariant() } };
        var live = OrphanRestore.LiveIds(Array.Empty<string>(), Array.Empty<string>(), OrphanRestore.ChildConversations(new[] { pane }));
        var saved = new[] { Saved(ChildId, SessionProvider.Agy), Saved(ClaudeId) };

        var orphans = OrphanRestore.ComputeOrphaned(saved, live, NoCodexLive, Now);

        Assert.Equal(new[] { ClaudeId }, orphans.Select(s => s.Id));
    }

    [Fact]
    public void Sessions_last_seen_more_than_a_week_ago_are_left_alone()
    {
        var saved = new[]
        {
            Saved(ClaudeId, ageMs: 7 * Day - 1),
            Saved(CodexId, SessionProvider.Codex, ageMs: 7 * Day),
            Saved(AgyId, SessionProvider.Agy, ageMs: 7 * Day + 1),
            Saved(ChatId, ageMs: 30 * Day),
        };

        var orphans = OrphanRestore.ComputeOrphaned(saved, None(), NoCodexLive, Now);

        Assert.Equal(new[] { ClaudeId, CodexId }, orphans.Select(s => s.Id));
    }

    [Fact]
    public void A_scanned_session_counts_as_live_and_ids_compare_without_case()
    {
        var saved = new[] { Saved(ClaudeId), Saved(ChatId) };
        var live = OrphanRestore.LiveIds(new[] { ClaudeId.ToUpperInvariant(), "" }, Array.Empty<string>(), Array.Empty<string>());

        Assert.Equal(new[] { ChatId }, OrphanRestore.ComputeOrphaned(saved, live, NoCodexLive, Now).Select(s => s.Id));
        Assert.DoesNotContain("", live);
    }

    [Fact]
    public void An_entry_without_an_id_is_never_resumed()
    {
        Assert.Empty(OrphanRestore.ComputeOrphaned(new[] { Saved("") }, None(), NoCodexLive, Now));
    }

    [Fact]
    public void After_a_reboot_every_session_comes_back_as_what_it_was()
    {
        var settings = new Settings { ResumeFlags = "--claude-flag", CodexFlags = "--codex-flag" };
        var saved = new[]
        {
            Saved(ClaudeId, name: "api work", profile: "work"),
            Saved(CodexId, SessionProvider.Codex, name: "codex thing"),
            Saved(AgyId, SessionProvider.Agy, name: "agy pane"),
            Saved(ChatId, kind: ChatStream.Kind, name: "a chat", cwd: ""),
        };
        var orphans = OrphanRestore.ComputeOrphaned(saved, None(), NoCodexLive, Now);
        var spawned = new List<StartPlan>();
        var asked = new List<(string Id, string Cwd, bool Chat)>();

        var hosts = OrphanRestore.ResumeAll(orphans,
            s => OrphanRestore.PlanResume(s, settings, @"C:\Users\me",
                (id, cwd, chat, _) => { asked.Add((id, cwd, chat)); return id == ClaudeId; },
                profile => profile == "work" ? @"C:\accounts\work\claude.cmd" : ""),
            plan => { spawned.Add(plan); return new HostRecord { Id = "h" + spawned.Count, SessionId = plan.SessionId }; },
            _ => false, _ => { }, (s, ex) => throw new Xunit.Sdk.XunitException($"{s.Id}: {ex}"));

        Assert.Equal(4, hosts.Count);
        Assert.Equal(new[] { ClaudeId, CodexId, AgyId, ChatId }, spawned.Select(p => p.SessionId));
        Assert.Equal(new[] { "Claude", "Codex", "Agy", "Claude" }, spawned.Select(p => p.Provider));
        Assert.Equal(new[] { @"C:\work", @"C:\work", @"C:\work", @"C:\Users\me" }, spawned.Select(p => p.Cwd));
        Assert.Equal(new[] { "api work", "codex thing", "agy pane", "a chat" }, spawned.Select(p => p.Title));
        Assert.Equal(new[] { "", "", "", ChatStream.Kind }, spawned.Select(p => p.Kind));
        Assert.Equal(new[] { "work", "", "", "" }, spawned.Select(p => p.Profile));
        Assert.All(spawned, p => Assert.Equal("", p.Prompt));

        Assert.StartsWith(@"C:\accounts\work\claude.cmd --resume " + ClaudeId + " --claude-flag", spawned[0].Command);
        Assert.StartsWith($"codex resume {CodexId} --codex-flag", spawned[1].Command);
        Assert.StartsWith($"agy --conversation {AgyId} {HostManager.AgyDefaultFlags}", spawned[2].Command);
        Assert.Contains($"--session-id {ChatId}", spawned[3].Command);
        Assert.Contains("--name \"a chat\"", spawned[3].Command);
        Assert.StartsWith("\"C:\\Tools\\claude.exe\"", spawned[3].Command);
        Assert.All(spawned, p => Assert.Null(p.Restore));
        Assert.Equal(new[] { (ClaudeId, @"C:\work", false), (ChatId, @"C:\Users\me", true) }, asked);
    }

    [Fact]
    public void A_translated_chat_comes_back_on_its_agent_with_its_model()
    {
        var settings = new Settings { CodexFlags = "--dangerously-bypass-approvals-and-sandbox" };
        var codexChat = Saved(CodexId, SessionProvider.Codex, kind: ChatStream.Kind, name: "codex chat");
        codexChat.Model = "gpt-6";
        var openCode = Saved(ChatId, SessionProvider.OpenCode, kind: ChatStream.Kind);

        var plan = OrphanRestore.PlanResume(codexChat, settings, @"C:\Users\me", (_, _, _, _) => throw new InvalidOperationException("no transcript asked for"));
        var other = OrphanRestore.PlanResume(openCode, settings, @"C:\Users\me", (_, _, _, _) => throw new InvalidOperationException("no transcript asked for"));

        Assert.Equal(("Codex", ChatStream.Kind, "codex chat"), (plan.Provider, plan.Kind, plan.Title));
        Assert.Equal("\"C:\\Tools\\codex.exe\" app-server", plan.Command);
        Assert.Equal(new HostManager.ChatRestore(HostManager.CodexChatMode(settings.CodexFlags), "", "gpt-6"), plan.Restore);
        Assert.Equal("\"C:\\Tools\\opencode.exe\" acp", other.Command);
        Assert.Equal(new HostManager.ChatRestore("", "", ""), other.Restore);
    }

    [Fact]
    public void A_claude_session_with_nothing_said_starts_fresh_under_its_own_id_and_name()
    {
        var plan = OrphanRestore.PlanResume(Saved(ClaudeId, name: "fresh"), new Settings(), @"C:\Users\me", (_, _, _, _) => false, _ => "");
        Assert.StartsWith($"claude --session-id {ClaudeId} --name \"fresh\"", plan.Command);
    }

    [Fact]
    public void A_session_a_host_took_meanwhile_is_skipped_and_one_that_fails_does_not_stop_the_rest()
    {
        var orphans = new[] { Saved(ClaudeId), Saved(CodexId, SessionProvider.Codex), Saved(AgyId, SessionProvider.Agy) };
        var spawned = new List<string>();
        var failed = new List<string>();
        var log = new List<string>();

        var hosts = OrphanRestore.ResumeAll(orphans,
            s => s.Id == CodexId ? throw new InvalidOperationException("claude-heretic was not found") : new StartPlan(s.Id, s.Provider.ToString(), "cmd", @"C:\work", s.Name, ""),
            plan => { spawned.Add(plan.SessionId); return new HostRecord { SessionId = plan.SessionId }; },
            id => id == ClaudeId, log.Add, (s, _) => failed.Add(s.Id));

        Assert.Equal(new[] { AgyId }, spawned);
        Assert.Equal(new[] { AgyId }, hosts.Select(h => h.SessionId));
        Assert.Equal(new[] { CodexId }, failed);
        Assert.Contains(log, l => l.Contains("skip") && l.Contains(ClaudeId));
        Assert.Contains(log, l => l.Contains("sessions=3 started=1"));
    }

    [Fact]
    public void Nothing_to_resume_logs_nothing_and_spawns_nothing()
    {
        var log = new List<string>();
        var hosts = OrphanRestore.ResumeAll(Array.Empty<SavedSession>(), _ => throw new InvalidOperationException(),
            _ => throw new InvalidOperationException(), _ => false, log.Add, (_, _) => { });
        Assert.Empty(hosts);
        Assert.Empty(log);
    }

    [Theory]
    [InlineData(true, null, false, true)]
    [InlineData(true, "", false, true)]
    [InlineData(true, "0", false, true)]
    [InlineData(true, "1", false, false)]
    [InlineData(true, null, true, false)]
    [InlineData(false, null, false, false)]
    public void Only_the_daemon_resumes_and_only_when_neither_turned_off_nor_beside_the_wpf_window(bool daemon, string? disable, bool wpf, bool expected) =>
        Assert.Equal(expected, OrphanRestore.DaemonShouldResume(daemon, disable, wpf));

    [Fact]
    public void The_wpf_window_is_told_from_the_native_deck_holding_the_shared_lock_after_cutover()
    {
        string wpf = Settings.WpfDeckMutexName, shared = Settings.InstanceMutexName, native = Settings.NativeDeckMutexName;
        Assert.Equal(4, new HashSet<string> { wpf, shared, native, Settings.ResumeMutexName }.Count);

        Assert.True(OrphanRestore.WpfDeckRunning(n => n == wpf), "a WPF window that holds its own lock");
        Assert.True(OrphanRestore.WpfDeckRunning(n => n == shared || n == native), "an older WPF window beside the native deck");
        Assert.False(OrphanRestore.WpfDeckRunning(n => n == shared), "the native deck after cutover holds the shared lock alone");
        Assert.False(OrphanRestore.WpfDeckRunning(n => n == native), "the native deck beside no WPF window");
        Assert.False(OrphanRestore.WpfDeckRunning(_ => false));
    }

    [Fact]
    public void A_session_a_phone_ended_after_it_was_last_seen_stays_ended()
    {
        var saved = new[] { Saved(ClaudeId, ageMs: 10 * 60_000), Saved(CodexId, SessionProvider.Codex, ageMs: 10 * 60_000), Saved(AgyId, SessionProvider.Agy) };
        var ended = new Dictionary<string, long>(StringComparer.OrdinalIgnoreCase)
        {
            [ClaudeId.ToUpperInvariant()] = Now - 5 * 60_000,
            [CodexId] = Now - 10 * 60_000,
            [AgyId] = Now - 2 * 60_000,
        };

        var orphans = OrphanRestore.ComputeOrphaned(saved, None(), NoCodexLive, Now, ended);

        Assert.Equal(new[] { AgyId }, orphans.Select(s => s.Id));
        Assert.Equal(3, OrphanRestore.ComputeOrphaned(saved, None(), NoCodexLive, Now).Count);
    }

    [Fact]
    public void The_phone_end_file_gives_each_session_its_latest_end()
    {
        var ended = OrphanRestore.EndedByPhone(new Dictionary<string, SessionDeck.Gateway.PhoneEndStore.Ended>
        {
            ["host-a"] = new(ClaudeId, 100),
            ["host-b"] = new(ClaudeId.ToUpperInvariant(), 300),
            ["host-c"] = new(CodexId, 200),
            ["host-d"] = new("", 900),
        });

        Assert.Equal(2, ended.Count);
        Assert.Equal(300, ended[ClaudeId]);
        Assert.Equal(200, ended[CodexId]);
    }

    [Fact]
    public void Each_look_and_start_happens_inside_the_shared_lock_and_a_lock_that_fails_skips_only_its_session()
    {
        var steps = new List<string>();
        var failed = new List<string>();
        int locks = 0;
        var orphans = new[] { Saved(ClaudeId), Saved(CodexId, SessionProvider.Codex), Saved(AgyId, SessionProvider.Agy) };

        var hosts = OrphanRestore.ResumeAll(orphans,
            s => new StartPlan(s.Id, s.Provider.ToString(), "cmd", @"C:\work", s.Name, ""),
            plan => { steps.Add("spawn " + plan.SessionId[0]); return new HostRecord { SessionId = plan.SessionId }; },
            id => { steps.Add("look " + id[0]); return false; },
            _ => { }, (s, _) => failed.Add(s.Id),
            () =>
            {
                if (++locks == 2) throw new TimeoutException("another Session Deck has been resuming sessions for 30 s");
                steps.Add("lock");
                return new Released(() => steps.Add("unlock"));
            });

        Assert.Equal(new[] { "lock", "look 1", "spawn 1", "unlock", "lock", "look 3", "spawn 3", "unlock" }, steps);
        Assert.Equal(new[] { ClaudeId, AgyId }, hosts.Select(h => h.SessionId));
        Assert.Equal(new[] { CodexId }, failed);
    }

    [Fact]
    public void A_session_found_held_inside_the_lock_still_lets_the_lock_go()
    {
        var steps = new List<string>();
        OrphanRestore.ResumeAll(new[] { Saved(ClaudeId) }, _ => throw new InvalidOperationException("never planned"),
            _ => throw new InvalidOperationException("never spawned"), _ => true, _ => { },
            (s, ex) => throw new Xunit.Sdk.XunitException($"{s.Id}: {ex}"),
            () => { steps.Add("lock"); return new Released(() => steps.Add("unlock")); });

        Assert.Equal(new[] { "lock", "unlock" }, steps);
    }

    [Fact]
    public void The_resume_lock_waits_for_the_deck_holding_it_and_is_handed_on_when_that_deck_dies()
    {
        string name = "SessionDeck_OrphanRestoreTests_" + Guid.NewGuid().ToString("N");
        using var holding = new ManualResetEventSlim();
        using var letGo = new ManualResetEventSlim();
        var holder = new Thread(() =>
        {
            using (OrphanRestore.ResumeLock(name))
            {
                holding.Set();
                letGo.Wait();
            }
        });
        holder.Start();
        Assert.True(holding.Wait(TimeSpan.FromSeconds(10)));

        using var acquired = new ManualResetEventSlim();
        var waiter = new Thread(() =>
        {
            using (OrphanRestore.ResumeLock(name)) acquired.Set();
        });
        waiter.Start();
        Assert.False(acquired.Wait(TimeSpan.FromMilliseconds(300)), "a second deck went ahead while the first held the lock");
        letGo.Set();
        Assert.True(acquired.Wait(TimeSpan.FromSeconds(10)), "the lock was not handed on once released");
        Assert.True(holder.Join(TimeSpan.FromSeconds(10)) && waiter.Join(TimeSpan.FromSeconds(10)));

        var dying = new Thread(() => OrphanRestore.ResumeLock(name));
        dying.Start();
        Assert.True(dying.Join(TimeSpan.FromSeconds(10)));
        using (OrphanRestore.ResumeLock(name)) { }
    }

    sealed class Released(Action onDispose) : IDisposable
    {
        public void Dispose() => onDispose();
    }

    [Fact]
    public void A_held_mutex_is_seen_and_a_released_one_is_not()
    {
        string name = "SessionDeck_OrphanRestoreTests_" + Guid.NewGuid().ToString("N");
        Assert.False(OrphanRestore.MutexExists(name));
        using (new Mutex(true, name)) Assert.True(OrphanRestore.MutexExists(name));
        Assert.False(OrphanRestore.MutexExists(name));
    }
}
