using System.IO;
using Xunit;

namespace SessionDeck.Tests;

public class SessionRegistryTests
{
    static readonly string DataDir;

    static SessionRegistryTests()
    {
        // Redirect the registry BEFORE anything touches SessionRegistry — its paths are resolved
        // in a static initializer. Keeps the tests away from the real %APPDATA% file, which the
        // installed instance may be rewriting at that very moment.
        DataDir = Path.Combine(Path.GetTempPath(), "csm-tests-" + Guid.NewGuid().ToString("N"));
        Environment.SetEnvironmentVariable("SD_DATA_DIR", DataDir);
    }

    static string RegistryFile => Path.Combine(DataDir, "active-sessions.json");

    static SessionInfo Session(string id) => new() { SessionId = id, Cwd = @"C:\x", Name = id };

    // Regression for the graceful-shutdown wipe: Windows Update restarted the box, the claude
    // processes died first, and the still-pumping app snapshotted the empty live set over
    // active-sessions.json — so the post-reboot launch had nothing to offer for restore.
    [Fact]
    public void Frozen_snapshot_preserves_the_last_live_set()
    {
        // Seed two live sessions. This first write also proves the SD_DATA_DIR redirect works —
        // everything below would be meaningless (and dangerous) if writes hit the real %APPDATA%.
        SessionRegistry.Snapshot(new[] { Session("aaa"), Session("bbb") });
        Assert.True(File.Exists(RegistryFile), "registry file was not written to the redirected dir");
        var seeded = File.ReadAllText(RegistryFile);
        Assert.Contains("aaa", seeded);
        Assert.Contains("bbb", seeded);

        SessionRegistry.Frozen = true;
        try
        {
            // The shutdown scenario: every session gone in one scan. The file must survive.
            SessionRegistry.Snapshot(Array.Empty<SessionInfo>());
            Assert.Equal(seeded, File.ReadAllText(RegistryFile));

            // Any other frozen write is ignored too.
            SessionRegistry.Snapshot(new[] { Session("ccc") });
            Assert.Equal(seeded, File.ReadAllText(RegistryFile));
        }
        finally
        {
            SessionRegistry.Frozen = false;
        }

        // Unfrozen: a session that vanishes is kept for a while (the OS kills the CLIs before it
        // announces the shutdown), then ages out; "ccc" was only ever offered while frozen.
        SessionRegistry.Snapshot(Array.Empty<SessionInfo>());
        var after = File.ReadAllText(RegistryFile);
        Assert.Contains("aaa", after);
        Assert.DoesNotContain("ccc", after);
        SessionRegistry.Snapshot(Array.Empty<SessionInfo>(), DateTime.UtcNow + SessionRegistry.KeepAfterLoss + TimeSpan.FromSeconds(1));
        Assert.DoesNotContain("aaa", File.ReadAllText(RegistryFile));
    }

    // Regression for the reboot that lost three sessions: Windows killed their CLIs a minute before
    // the shutdown notice, one scan saw them gone, and the file was rewritten without them.
    [Fact]
    public void A_session_killed_just_before_a_reboot_is_still_offered_for_restore_unless_the_user_ended_it()
    {
        SessionRegistry.ResetForTests();
        var t0 = DateTime.UtcNow;
        SessionRegistry.Snapshot(new[] { Session("kept"), Session("ended"), Session("stays") }, t0);

        SessionRegistry.Forget("ended");
        SessionRegistry.Snapshot(new[] { Session("stays") }, t0 + TimeSpan.FromMinutes(1));
        var text = File.ReadAllText(RegistryFile);
        Assert.Contains("kept", text);
        Assert.Contains("stays", text);
        Assert.DoesNotContain("ended", text);

        SessionRegistry.Snapshot(new[] { Session("stays") }, t0 + TimeSpan.FromMinutes(12));
        text = File.ReadAllText(RegistryFile);
        Assert.DoesNotContain("kept", text);
        Assert.Contains("stays", text);

        // A forgotten session that comes back live is a session again.
        SessionRegistry.Snapshot(new[] { Session("stays"), Session("ended") }, t0 + TimeSpan.FromMinutes(13));
        Assert.Contains("ended", File.ReadAllText(RegistryFile));
    }

    [Fact]
    public void The_kept_entries_are_read_from_the_file_the_previous_run_left()
    {
        SessionRegistry.ResetForTests();
        var t0 = DateTime.UtcNow;
        SessionRegistry.Snapshot(new[] { Session("old-run") }, t0);
        SessionRegistry.ResetForTests();
        SessionRegistry.Snapshot(new[] { Session("new-run") }, t0 + TimeSpan.FromSeconds(30));
        var text = File.ReadAllText(RegistryFile);
        Assert.Contains("old-run", text);
        Assert.Contains("new-run", text);
    }

    // The snapshot used to be keyed on the id-SET alone, so a rename (or cwd/model change) with an
    // unchanged set was never persisted — and a set that stayed identical past the 7-day restore
    // cutoff aged itself out because LastSeen never advanced (hence the periodic checkpoint too,
    // which is time-based and pinned only by its existence here).
    [Fact]
    public void A_rename_with_an_unchanged_id_set_is_persisted()
    {
        SessionRegistry.ResetForTests();
        var s = Session("rename-me");
        SessionRegistry.Snapshot(new[] { s });

        var renamed = Session("rename-me");
        renamed.Name = "better name";
        SessionRegistry.Snapshot(new[] { renamed });

        Assert.Contains("better name", File.ReadAllText(RegistryFile));
    }

    static DateTime At(int h, int m) => new DateTime(2026, 9, 25, h, m, 0, DateTimeKind.Local);

    [Fact]
    public void Settled_times_are_saved_and_read_back_by_the_next_launch()
    {
        SessionRegistry.ResetForTests();
        var a = Session("settled-a");
        var b = Session("settled-b");
        SessionRegistry.Snapshot(new[] { a, b }, s => s == a ? At(16, 40) : At(16, 30));

        SessionRegistry.ResetForTests();
        Assert.Equal(At(16, 40), SessionRegistry.SettledAt("settled-a"));
        Assert.Equal(At(16, 30), SessionRegistry.SettledAt("settled-b"));
    }

    [Fact]
    public void Reload_reads_what_another_writer_saved_and_the_next_snapshot_keeps_it()
    {
        SessionRegistry.ResetForTests();
        var a = Session("reload-a");
        SessionRegistry.Snapshot(new[] { a }, _ => At(16, 40));
        long now = DateTimeOffset.UtcNow.ToUnixTimeMilliseconds();
        long settled = new DateTimeOffset(At(17, 10)).ToUnixTimeMilliseconds();
        File.WriteAllText(RegistryFile, System.Text.Json.JsonSerializer.Serialize(new[]
        {
            new SavedSession { Id = "reload-a", Cwd = @"C:\x", Name = "reload-a", LastSeen = now, LastChanged = settled },
            new SavedSession { Id = "reload-window", Cwd = @"C:\x", Name = "reload-window", LastSeen = now, LastChanged = settled },
        }));
        Assert.Equal(At(16, 40), SessionRegistry.SettledAt("reload-a"));

        SessionRegistry.Reload();
        Assert.Equal(At(17, 10), SessionRegistry.SettledAt("reload-a"));
        SessionRegistry.Snapshot(new[] { a }, _ => null);
        Assert.Contains(SessionRegistry.Load(), s => s.Id == "reload-window");
    }

    [Fact]
    public void A_working_session_keeps_the_time_it_last_settled()
    {
        SessionRegistry.ResetForTests();
        var a = Session("busy-a");
        SessionRegistry.Snapshot(new[] { a }, _ => At(16, 40));
        SessionRegistry.Snapshot(new[] { a }, _ => null);
        Assert.Equal(At(16, 40), SessionRegistry.SettledAt("busy-a"));
    }

    [Fact]
    public void A_session_restarting_out_of_the_live_set_keeps_its_settled_time()
    {
        SessionRegistry.ResetForTests();
        var a = Session("restarting-a");
        var b = Session("restarting-b");
        SessionRegistry.Snapshot(new[] { a, b }, _ => At(16, 40));
        SessionRegistry.Snapshot(new[] { b }, _ => At(16, 40));
        Assert.Equal(At(16, 40), SessionRegistry.SettledAt("restarting-a"));
    }

    /// <summary>After a reboot every session is resumed in a new host at about the same moment; their order in a group must not become the resume order.</summary>
    [Fact]
    public void After_a_reboot_resumed_rows_keep_their_order_within_their_group()
    {
        SessionRegistry.ResetForTests();
        var ids = new[] { "reboot-1", "reboot-2", "reboot-3" };
        var settled = new[] { At(16, 40), At(16, 30), At(16, 20) };
        var infos = ids.Select(Session).ToArray();
        SessionRegistry.Snapshot(infos, s => settled[Array.IndexOf(infos, s)]);
        SessionRegistry.ResetForTests();

        var boot = new DateTime(2026, 9, 25, 18, 0, 0, DateTimeKind.Local);
        var rows = ids.Select((id, i) =>
        {
            var host = new Host.HostRecord { Id = "h-" + id, SessionId = id, StartedAt = boot.ToUniversalTime(), LastEvent = "SessionStart" };
            var row = new SessionRow(host, new SessionInfo { SessionId = id, Status = "idle", StatusUpdatedAt = boot.AddSeconds(5 + i), Name = id });
            row.Hold(SessionRegistry.SettledAt(row.LiveSessionId));
            return row;
        }).ToList();
        Assert.Equal(ids.Reverse(), rows.OrderByDescending(r => r.Info.StatusUpdatedAt).Select(r => r.LiveSessionId));
        Assert.Equal(ids, rows.OrderByDescending(r => r.LastChanged).Select(r => r.LiveSessionId));
    }

    /// <summary>A damaged registry after a crash must not cost the sessions a reboot would bring back.</summary>
    [Fact]
    public void A_damaged_registry_falls_back_to_its_last_good_copy_and_is_kept_aside()
    {
        SessionRegistry.ResetForTests();
        foreach (var f in Directory.GetFiles(DataDir, "active-sessions.json*")) File.Delete(f);
        SessionRegistry.Snapshot(new[] { Session("good-1"), Session("good-2") });
        SessionRegistry.Snapshot(new[] { Session("good-1"), Session("good-2"), Session("good-3") });
        File.WriteAllText(RegistryFile, "[{\"Id\":\"good-1\",\"Cw");

        Assert.Equal(new[] { "good-1", "good-2" }, SessionRegistry.Load().Select(s => s.Id));
        Assert.Contains(Directory.GetFiles(DataDir, "active-sessions.json.corrupt-*"), f => File.ReadAllText(f) == "[{\"Id\":\"good-1\",\"Cw");
        Assert.Equal(new[] { "good-1", "good-2" }, SessionRegistry.Load().Select(s => s.Id));
    }

    [Fact]
    public void Saved_sessions_keep_keys_this_build_does_not_know()
    {
        string json = "[{\"Id\":\"x\",\"LastChanged\":5,\"FutureField\":{\"k\":1}}]";
        var list = System.Text.Json.JsonSerializer.Deserialize<List<SavedSession>>(json)!;
        Assert.Equal(5, list[0].LastChanged);
        Assert.Contains("\"FutureField\":{\"k\":1}", System.Text.Json.JsonSerializer.Serialize(list));
    }

    /// <summary>SD_DATA_DIR must move every file and lock the instance owns, or a test instance shares state with the installed deck.</summary>
    [Fact]
    public void An_isolated_instance_keeps_its_settings_hosts_and_lock_apart()
    {
        Assert.Equal(DataDir, Settings.DataDir);
        Assert.Equal(Path.Combine(DataDir, "hosts"), HostManager.HostsDir);
        Assert.StartsWith("SessionDeck_SingleInstance_", Settings.InstanceMutexName);
    }

    [Fact]
    public void A_chat_session_is_saved_as_one_so_it_comes_back_as_one()
    {
        SessionRegistry.ResetForTests();
        SessionRegistry.Frozen = false;
        SessionRegistry.Snapshot(new[] { Session("term-1"), Session("chat-1") }, kindOf: s => s.SessionId == "chat-1" ? Host.ChatStream.Kind : "");
        var saved = SessionRegistry.Load().ToDictionary(s => s.Id, s => s.Kind);
        Assert.Equal(Host.ChatStream.Kind, saved["chat-1"]);
        Assert.Equal("", saved["term-1"]);

        // The same sessions with the kind flipped is a change worth writing.
        SessionRegistry.Snapshot(new[] { Session("term-1"), Session("chat-1") }, kindOf: _ => "");
        Assert.Equal("", SessionRegistry.Load().Single(s => s.Id == "chat-1").Kind);

        var old = System.Text.Json.JsonSerializer.Deserialize<List<SavedSession>>("[{\"Id\":\"x\"}]")!;
        Assert.Equal("", old[0].Kind);
    }

    [Fact]
    public void An_identical_set_within_the_checkpoint_window_is_not_rewritten()
    {
        SessionRegistry.ResetForTests();
        SessionRegistry.Snapshot(new[] { Session("same") });
        var first = File.GetLastWriteTimeUtc(RegistryFile);

        SessionRegistry.Snapshot(new[] { Session("same") });   // identical, seconds later
        Assert.Equal(first, File.GetLastWriteTimeUtc(RegistryFile));
    }

    [Fact]
    public void A_conversation_is_left_behind_when_its_host_names_another_and_no_host_names_it()
    {
        var before = new Dictionary<string, string> { ["h1"] = "A", ["h2"] = "B", ["h3"] = "", ["h4"] = "D", ["h5"] = "E" };
        var now = new Dictionary<string, string>
        {
            ["h1"] = "X",   // moved: A is left
            ["h2"] = "B",   // stayed
            ["h3"] = "C",   // only just learned its id: nothing was left
            ["h4"] = "",    // lost its id for a moment: D is not thrown away on that
            ["h6"] = "F",   // new host
        };                  // h5 went away with its conversation: ending a session is not moving it
        Assert.Equal(new[] { "A" }, SessionRegistry.LeftBehind(before, now));
        // Two hosts swap conversations, or one takes over another's: each is still held by a host.
        Assert.Empty(SessionRegistry.LeftBehind(new Dictionary<string, string> { ["h1"] = "A", ["h2"] = "B" }, new Dictionary<string, string> { ["h1"] = "B", ["h2"] = "A" }));
        Assert.Empty(SessionRegistry.LeftBehind(new Dictionary<string, string> { ["h1"] = "A" }, new Dictionary<string, string> { ["h1"] = "a" }));
        Assert.Empty(SessionRegistry.LeftBehind(new Dictionary<string, string>(), now));
    }
}
