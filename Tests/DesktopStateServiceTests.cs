using System.Diagnostics;
using System.IO;
using System.Text.Json;
using SessionDeck.Daemon;
using SessionDeck.Gateway;
using SessionDeck.Host;
using Xunit;

namespace SessionDeck.Tests;

public class DesktopStateServiceTests : IDisposable
{
    static DateTime At(int minutes) => new DateTime(2026, 10, 29, 12, 0, 0, DateTimeKind.Utc).AddMinutes(minutes);
    static long Ms(DateTime at) => new DateTimeOffset(at).ToUnixTimeMilliseconds();

    readonly string _dir = Path.Combine(Path.GetTempPath(), "sd-desktop-state-" + Guid.NewGuid().ToString("N"));
    readonly List<DesktopStateService> _services = new();
    List<HostRecord> _hosts = new();
    List<SessionInfo> _sessions = new();
    int _scans;

    public DesktopStateServiceTests() => Directory.CreateDirectory(_dir);

    public void Dispose()
    {
        foreach (var s in _services) s.Dispose();
        try { Directory.Delete(_dir, recursive: true); } catch { }
    }

    string SettingsPath => Path.Combine(_dir, "settings.json");

    ScanResult Scan(bool prune)
    {
        Interlocked.Increment(ref _scans);
        return new ScanResult(new List<SessionInfo>(_sessions), new List<HostRecord>(_hosts), new Dictionary<int, int>(), new List<SessionInfo>(), 0, 0, 0);
    }

    DesktopStateService Service(string? settingsJson = "{\"ReadAt\":{}}")
    {
        if (settingsJson != null) File.WriteAllText(SettingsPath, settingsJson);
        var svc = new DesktopStateService(SettingsPath, Scan, manageRegistry: false, dataDir: _dir) { UtcNow = () => At(30) };
        _services.Add(svc);
        return svc;
    }

    static HostRecord Host(string id, string sessionId, string status = "idle", int protocol = 4, DateTime? statusAt = null, string provider = "Claude") => new()
    {
        Id = id, SessionId = sessionId, Provider = provider, Port = 5555, Token = "SECRETTOKEN", AgentStatus = status,
        LastEvent = "Stop", StatusAt = statusAt ?? At(0), Protocol = protocol, StartedAt = At(-60), ChildPid = 0,
    };

    static SessionInfo Info(string sessionId, string status, string name, DateTime? at = null, string kind = "interactive", long contextTokens = 0, int pid = 0, SessionProvider provider = SessionProvider.Claude)
    {
        var when = (at ?? At(0)).ToLocalTime();
        return new SessionInfo
        {
            SessionId = sessionId, Status = status, Kind = kind, Name = name, Provider = provider, Pid = pid,
            StatusUpdatedAt = when, UpdatedAt = when, ContextTokens = contextTokens, Model = "claude-opus-5",
        };
    }

    void Live(params (HostRecord Host, SessionInfo? Info)[] pairs)
    {
        _hosts = pairs.Select(p => p.Host).ToList();
        _sessions = pairs.Where(p => p.Info != null).Select(p => p.Info!).ToList();
    }

    static DesktopSessionEntry Entry(DesktopStateService svc, string hostId) => svc.DesktopSessions.Sessions.Single(e => e.HostId == hostId);

    // ---------------- ownership ----------------

    [Fact]
    public void Releasing_ownership_stops_every_settings_write_follows_the_file_and_a_retake_starts_from_it()
    {
        Live((Host("h1", "s1"), Info("s1", "idle", "one")));
        File.WriteAllText(SettingsPath, "{\"ReadAt\":{}}");
        var reader = new DesktopStateService(SettingsPath, Scan, manageRegistry: false, dataDir: _dir, desktopOwned: false);
        _services.Add(reader);
        Assert.False(reader.ReleaseOwnership());

        var svc = Service();
        int taken = 0, released = 0;
        svc.OwnershipTaken += () => taken++;
        svc.OwnershipReleased += () => released++;
        svc.Rebuild();
        Assert.True(svc.ReleaseOwnership());
        Assert.False(svc.DesktopOwned);
        Assert.False(svc.ReleaseOwnership());
        Assert.Equal(1, released);

        File.WriteAllText(SettingsPath, "{\"ReadAt\":{},\"SessionGroups\":[{\"Name\":\"Window group\",\"Members\":[\"s1\"]}]}");
        svc.Rebuild();
        Assert.Equal("Window group", svc.MobileCatalog.Single().Group);

        byte[] windows = File.ReadAllBytes(SettingsPath);
        Assert.True(svc.MarkRead("s1", At(40)));
        svc.UpdateLayout(new DeckLayout());
        svc.MutateSettings(s => s.RememberFolder(@"C:\elsewhere"));
        Assert.Equal(windows, File.ReadAllBytes(SettingsPath));

        File.WriteAllText(SettingsPath, "{\"ReadAt\":{},\"SessionGroups\":[{\"Name\":\"Later group\",\"Members\":[\"s1\"]}]}");
        Assert.True(svc.TakeOwnership());
        Assert.False(svc.TakeOwnership());
        Assert.Equal(1, taken);
        Assert.True(svc.DesktopOwned);
        Assert.Equal("Later group", svc.SettingsSnapshot().SessionGroups.Single().Name);
        Assert.True(svc.MarkRead("s1", At(50)));
        var saved = Settings.Peek(SettingsPath);
        Assert.Equal(Ms(At(50)), saved.ReadAt!["s1"]);
        Assert.Equal("Later group", saved.SessionGroups.Single().Name);
        Assert.Empty(saved.RecentFolders);
    }

    // ---------------- projection ----------------

    [Fact]
    public void Desktop_entries_carry_what_a_desktop_needs_and_the_mobile_catalog_carries_no_port_or_token()
    {
        var svc = Service();
        Live((Host("h1", "s1"), Info("s1", "idle", "alpha", contextTokens: 250_000)),
             (Host("h2", "s2", status: "busy", protocol: 3), Info("s2", "busy", "beta")));
        svc.Rebuild();

        var h1 = Entry(svc, "h1");
        Assert.Equal(5555, h1.Port);
        Assert.Equal("SECRETTOKEN", h1.Token);
        Assert.Equal(25, h1.ContextPct);
        Assert.Equal(250_000, h1.ContextTokens);
        Assert.Equal(SessionRow.ContextWindow, h1.ContextWindow);
        Assert.Equal("Completed", h1.State);
        Assert.Equal("idle", h1.RawStatus);
        Assert.True(h1.IsUnread);
        Assert.True(h1.CanRestart);
        Assert.False(h1.HostBehind);
        Assert.Contains("alpha", h1.RowTooltip);
        Assert.Contains("Context: 25%", h1.RowTooltip);
        Assert.Equal(Ms(At(0)), h1.StateUpdatedAtMs);

        var h2 = Entry(svc, "h2");
        Assert.True(h2.HostBehind);
        Assert.Equal(3, h2.Protocol);
        Assert.False(h2.IsUnread);

        Assert.Equal(new[] { "h2", "h1" }, svc.DesktopSessions.Sessions.Select(e => e.HostId));
        Assert.Equal(new[] { "h2", "h1" }, svc.MobileCatalog.Select(e => e.HostId));

        string mobile = SessionCatalog.ToJson(svc.MobileCatalog);
        Assert.DoesNotContain("SECRETTOKEN", mobile);
        Assert.DoesNotContain("5555", mobile);
        string desktop = DesktopJson.ToJson(svc.DesktopSessions);
        Assert.Contains("\"token\":\"SECRETTOKEN\"", desktop);
        Assert.Contains("\"port\":5555", desktop);
        Assert.Contains("\"rowTooltip\":", desktop);

        Assert.Equal("h1", svc.HostsById["h1"].Id);
        Assert.Equal(2, svc.HostsById.Count);
    }

    [Fact]
    public void Desktop_entries_carry_each_part_s_tooltip_both_pids_and_a_title_without_its_mark()
    {
        var svc = Service();
        var claude = Host("h1", "s1");
        claude.Title = "✳ local chess";
        claude.HostPid = 4100;
        claude.ChildPid = 4200;
        var working = Info("s1", "busy", "alpha");
        working.SubagentsActive = 2;
        working.SubagentsTotal = 5;
        var shell = new HostRecord { Id = "h2", Provider = "Shell", Title = @"C:\Program Files\PowerShell\7\pwsh.exe", Protocol = 4, HostPid = 51, ChildPid = 52 };
        var named = Host("h3", "s3");
        var titled = Info("s3", "idle", "gamma");
        titled.Title = "◐ Working";
        Live((claude, working), (shell, null), (named, titled));
        svc.Rebuild();

        var h1 = Entry(svc, "h1");
        Assert.Equal("local chess", h1.Title);
        Assert.Equal("Working", h1.StateTooltip);
        Assert.Equal("Claude Code · claude-opus-5", h1.ModelTooltip);
        Assert.Equal("2 subagents working · 5 this session", h1.SubagentTooltip);
        Assert.Equal((4100, 4200), (h1.HostPid, h1.ChildPid));

        var h2 = Entry(svc, "h2");
        Assert.Equal("pwsh", h2.Title);
        Assert.Equal((51, 52), (h2.HostPid, h2.ChildPid));
        Assert.Equal("", h2.ModelTooltip);
        Assert.Equal("", h2.SubagentTooltip);

        var h3 = Entry(svc, "h3");
        Assert.Equal("Working", h3.Title);
        Assert.Equal("Unread", h3.StateTooltip);

        string desktop = DesktopJson.ToJson(svc.DesktopSessions);
        foreach (var key in new[] { "\"stateTooltip\":", "\"modelTooltip\":", "\"subagentTooltip\":", "\"hostPid\":4100", "\"childPid\":4200" })
            Assert.Contains(key, desktop);
    }

    [Fact]
    public void The_mobile_catalog_is_exactly_what_SessionCatalog_builds_from_the_same_pairs()
    {
        var svc = Service("{\"ReadAt\":{\"s1\":" + Ms(At(5)) + "},\"SessionGroups\":[{\"Name\":\"tr\",\"Members\":[\"s3\"]}]}");
        (HostRecord, SessionInfo?)[] Fresh() => new (HostRecord, SessionInfo?)[]
        {
            (Host("h1", "s1"), Info("s1", "idle", "alpha")),
            (Host("h2", "s2", status: "busy"), Info("s2", "busy", "beta")),
            (Host("h3", "s3", status: "waiting"), Info("s3", "waiting", "gamma")),
            (new HostRecord { Id = "h4", Provider = "Shell", Title = "Terminal", Protocol = 4 }, null),
        };
        Live(Fresh());
        svc.Rebuild();

        Live(Fresh());
        var expected = new SessionCatalog().Build(SessionPipeline.Pair(Scan(true)), svc.SettingsSnapshot(), At(30));
        Assert.Equal(SessionCatalog.ToJson(expected), SessionCatalog.ToJson(svc.MobileCatalog));
        Assert.Equal(expected.Select(e => e.HostId), svc.DesktopSessions.Sessions.Select(e => e.HostId));
    }

    [Fact]
    public void A_rebuild_keeps_the_time_a_session_completed_so_a_read_session_stays_read()
    {
        var svc = Service();
        Live((Host("h1", "s1", statusAt: At(10)), Info("s1", "idle", "alpha", at: At(10))));
        svc.Rebuild();
        long since = Entry(svc, "h1").StateSinceMs;
        Assert.Equal(Ms(At(10)), since);
        Assert.True(svc.MarkRead("s1", At(10).AddSeconds(30)));

        // Claude's idle notification a minute later moves the record's time, not the state.
        Live((Host("h1", "s1", statusAt: At(10)), Info("s1", "idle", "alpha", at: At(11))));
        svc.Rebuild();
        var again = Entry(svc, "h1");
        Assert.Equal("Completed", again.State);
        Assert.Equal(since, again.StateSinceMs);
        Assert.False(again.IsUnread);
    }

    [Fact]
    public void Changed_is_raised_only_when_a_list_differs()
    {
        var svc = Service();
        int changed = 0;
        svc.Changed += () => changed++;
        Live((Host("h1", "s1"), Info("s1", "busy", "alpha")));
        svc.Rebuild();
        svc.Rebuild();
        Assert.Equal(1, changed);

        Live((Host("h1", "s1", status: "idle", statusAt: At(2)), Info("s1", "idle", "alpha", at: At(2))));
        svc.Rebuild();
        Assert.Equal(2, changed);
    }

    // ---------------- read ledger ----------------

    [Fact]
    public void MarkRead_and_MarkAllRead_clear_unread_persist_mirror_to_the_phone_file_and_raise_Changed()
    {
        var svc = Service();
        Live((Host("h1", "s1"), Info("s1", "idle", "alpha")),
             (Host("h2", "s2"), Info("s2", "idle", "beta")),
             (Host("h3", "s3", status: "busy"), Info("s3", "busy", "gamma")));
        svc.Rebuild();
        Assert.True(Entry(svc, "h1").IsUnread);
        Assert.True(Entry(svc, "h2").IsUnread);
        int changed = 0;
        svc.Changed += () => changed++;

        Assert.True(svc.MarkRead("s1", At(5)));
        Assert.Equal(1, changed);
        Assert.False(Entry(svc, "h1").IsUnread);
        Assert.Equal(Ms(At(5)), Entry(svc, "h1").ReadAtMs);
        Assert.Equal(Ms(At(5)), svc.MobileCatalog.Single(e => e.HostId == "h1").ReadAtMs);
        Assert.Equal(Ms(At(5)), Settings.Peek(SettingsPath).ReadAt!["s1"]);
        Assert.Equal(Ms(At(5)), PhoneReadStore.Read(Path.Combine(_dir, PhoneReadStore.FileName))["s1"]);
        Assert.False(svc.MarkRead("s1", At(4)));

        Assert.Equal(1, svc.MarkAllRead(At(6)));
        Assert.Equal(2, changed);
        Assert.False(Entry(svc, "h2").IsUnread);
        var saved = Settings.Peek(SettingsPath).ReadAt!;
        Assert.Equal(Ms(At(6)), saved["s2"]);
        Assert.False(saved.ContainsKey("s3"));
        Assert.Equal(0, svc.MarkAllRead(At(7)));
    }

    [Fact]
    public void The_first_scan_with_no_ledger_seeds_every_session_read_instead_of_flooding_unread()
    {
        var svc = Service(settingsJson: null);
        Assert.False(svc.MarkRead("s1", At(1)));
        Live((Host("h1", "s1"), Info("s1", "idle", "alpha")), (Host("h2", "s2"), Info("s2", "idle", "beta")));
        svc.Rebuild();
        Assert.All(svc.DesktopSessions.Sessions, e => Assert.False(e.IsUnread));
        var saved = Settings.Peek(SettingsPath).ReadAt!;
        Assert.Equal(Ms(At(30)), saved["s1"]);
        Assert.Equal(Ms(At(30)), saved["s2"]);
    }

    [Fact]
    public void Phone_read_marks_are_merged_at_startup_and_on_every_scan()
    {
        new PhoneReadStore(Path.Combine(_dir, PhoneReadStore.FileName)).Mark("s1", At(20));
        var svc = Service();
        Assert.Equal(Ms(At(20)), Settings.Peek(SettingsPath).ReadAt!["s1"]);

        Live((Host("h1", "s1"), Info("s1", "idle", "alpha")), (Host("h2", "s2"), Info("s2", "idle", "beta")));
        svc.Rebuild();
        Assert.False(Entry(svc, "h1").IsUnread);
        Assert.True(Entry(svc, "h2").IsUnread);

        new PhoneReadStore(Path.Combine(_dir, PhoneReadStore.FileName)).Mark("s2", At(21));
        svc.Rebuild();
        Assert.False(Entry(svc, "h2").IsUnread);
        Assert.Equal(Ms(At(21)), Settings.Peek(SettingsPath).ReadAt!["s2"]);
    }

    [Fact]
    public void A_desktop_mark_never_erases_a_phone_mark_written_after_the_service_started()
    {
        var svc = Service();
        Live((Host("h1", "s1"), Info("s1", "idle", "alpha")), (Host("h2", "s2"), Info("s2", "idle", "beta")));
        svc.Rebuild();
        string path = Path.Combine(_dir, PhoneReadStore.FileName);
        new PhoneReadStore(path).Mark("s1", At(20));

        Assert.True(svc.MarkRead("s2", At(21)));
        svc.Rebuild();

        Assert.Equal(Ms(At(20)), PhoneReadStore.Read(path)["s1"]);
        Assert.False(Entry(svc, "h1").IsUnread);
        Assert.False(Entry(svc, "h2").IsUnread);
    }

    [Fact]
    public void A_phone_read_store_handed_in_is_the_one_desktop_marks_go_through()
    {
        string path = Path.Combine(_dir, PhoneReadStore.FileName);
        var shared = new PhoneReadStore(path);
        File.WriteAllText(SettingsPath, "{\"ReadAt\":{}}");
        var svc = new DesktopStateService(SettingsPath, Scan, manageRegistry: false, dataDir: _dir, phoneRead: shared) { UtcNow = () => At(30) };
        _services.Add(svc);
        Assert.Same(shared, svc.PhoneRead);

        shared.Mark("s1", At(20));
        Assert.True(svc.MarkRead("s2", At(21)));
        var marks = shared.Snapshot();
        Assert.Equal(Ms(At(20)), marks["s1"]);
        Assert.Equal(Ms(At(21)), marks["s2"]);
        Assert.Equal(Ms(At(20)), PhoneReadStore.Read(path)["s1"]);
    }

    // ---------------- groups ----------------

    [Fact]
    public void UpdateGroups_persists_and_orders_grouped_rows_after_ungrouped_ones()
    {
        var svc = Service();
        Live((Host("h1", "s1"), Info("s1", "idle", "alpha")), (Host("h2", "s2"), Info("s2", "idle", "beta")));
        svc.Rebuild();
        Assert.Equal(new[] { "h1", "h2" }, svc.DesktopSessions.Sessions.Select(e => e.HostId));
        int changed = 0, settingsChanged = 0;
        svc.Changed += () => changed++;
        svc.SettingsChanged += () => settingsChanged++;

        var saved = svc.UpdateGroups(new() { new SessionGroup { Name = "tr", Members = new() { "s1" } } });
        Assert.Equal("tr", saved.Single().Name);
        Assert.Equal(new[] { "h2", "h1" }, svc.DesktopSessions.Sessions.Select(e => e.HostId));
        Assert.Equal(new[] { "h2", "h1" }, svc.MobileCatalog.Select(e => e.HostId));
        Assert.Equal("tr", Entry(svc, "h1").Group);
        Assert.Equal(1, Entry(svc, "h1").GroupOrder);
        Assert.Equal(1, changed);
        Assert.Equal(1, settingsChanged);
        Assert.Equal(new[] { "s1" }, Settings.Peek(SettingsPath).SessionGroups.Single().Members);

        Assert.Throws<ArgumentException>(() => svc.UpdateGroups(new() { new SessionGroup { Name = "a" }, new SessionGroup { Name = "a" } }));
        Assert.Throws<ArgumentException>(() => svc.UpdateGroups(new() { new SessionGroup { Name = " " } }));
        Assert.Equal("tr", svc.SettingsSnapshot().SessionGroups.Single().Name);
    }

    [Fact]
    public void A_group_member_follows_a_session_that_learns_its_id_and_the_move_is_saved()
    {
        var svc = Service("{\"ReadAt\":{},\"SessionGroups\":[{\"Name\":\"tr\",\"Members\":[\"h3\"]}]}");
        Live((Host("h3", ""), null));
        svc.Rebuild();
        Assert.Equal("tr", Entry(svc, "h3").Group);

        Live((Host("h3", "s3"), Info("s3", "idle", "gamma")));
        svc.Rebuild();
        Assert.Equal("tr", Entry(svc, "h3").Group);
        Assert.Equal(new[] { "s3" }, svc.SettingsSnapshot().SessionGroups.Single().Members);
        Assert.Equal(new[] { "s3" }, Settings.Peek(SettingsPath).SessionGroups.Single().Members);
    }

    [Fact]
    public void Name_order_sorts_alphabetically_with_exited_hosts_last()
    {
        var svc = Service("{\"ReadAt\":{},\"RowOrder\":\"Name\"}");
        var gone = Host("h3", "s3");
        gone.ExitCode = 0;
        Live((Host("h1", "s1", status: "busy"), Info("s1", "busy", "zeta")),
             (Host("h2", "s2"), Info("s2", "idle", "alpha")),
             (gone, Info("s3", "idle", "aardvark")));
        svc.Rebuild();
        Assert.Equal(new[] { "alpha", "zeta", "aardvark" }, svc.DesktopSessions.Sessions.Select(e => e.Name));
    }

    // ---------------- settings ----------------

    [Fact]
    public void PatchSettings_applies_partial_fields_detects_gateway_changes_and_keeps_unknown_fields()
    {
        var svc = Service("{\"ReadAt\":{},\"FutureThing\":{\"a\":1},\"Gateway\":{\"Enabled\":true,\"Port\":7420,\"Relay\":{\"Key\":\"K1\"},\"FutureGw\":5}}");
        int settingsChanged = 0;
        svc.SettingsChanged += () => settingsChanged++;

        var (updated, gatewayChanged) = svc.PatchSettings(Json("{\"theme\":\"Light\",\"zoom\":1.5,\"readAt\":{\"x\":1},\"windowLeft\":null}"));
        Assert.False(gatewayChanged);
        Assert.Equal("Light", updated.Theme);
        Assert.Equal(1.5, updated.Zoom);
        Assert.Null(updated.WindowLeft);
        Assert.False(updated.ReadAt!.ContainsKey("x"));
        Assert.Equal(1, settingsChanged);

        (updated, gatewayChanged) = svc.PatchSettings(Json("{\"gateway\":{\"port\":7421}}"));
        Assert.True(gatewayChanged);
        Assert.Equal(7421, updated.Gateway.Port);
        Assert.True(updated.Gateway.Enabled);
        Assert.Equal("K1", updated.Gateway.Relay.Key);

        (updated, gatewayChanged) = svc.PatchSettings(Json("{\"Gateway\":{\"relay\":{\"enabled\":true}}}"));
        Assert.True(gatewayChanged);
        Assert.True(updated.Gateway.Relay.Enabled);
        Assert.Equal("K1", updated.Gateway.Relay.Key);

        (_, gatewayChanged) = svc.PatchSettings(Json("{\"gateway\":{\"enabled\":false}}"));
        Assert.True(gatewayChanged);
        (_, gatewayChanged) = svc.PatchSettings(Json("{\"columnWidth\":{\"Pid\":80},\"TerminalScheme\":\"Deck\"}"));
        Assert.False(gatewayChanged);

        string onDisk = File.ReadAllText(SettingsPath);
        Assert.Contains("FutureThing", onDisk);
        Assert.Contains("FutureGw", onDisk);
        var saved = Settings.Peek(SettingsPath);
        Assert.Equal("Light", saved.Theme);
        Assert.Equal(7421, saved.Gateway.Port);
        Assert.False(saved.Gateway.Enabled);
        Assert.Equal("Deck", saved.TerminalScheme);
        Assert.Equal(80, saved.ColumnWidth["Pid"]);
        Assert.True(saved.Unknown!.ContainsKey("FutureThing"));

        // The ledger is the patched instance's: a mark after a patch is saved, not lost.
        Assert.True(svc.MarkRead("s9", At(40)));
        Assert.Equal(Ms(At(40)), Settings.Peek(SettingsPath).ReadAt!["s9"]);
    }

    [Fact]
    public void PatchSettings_sets_and_saves_the_desktop_layout_fields_and_clears_the_chat_column_width()
    {
        var svc = Service("{\"ReadAt\":{},\"Theme\":\"Dark\"}");
        int settingsChanged = 0;
        svc.SettingsChanged += () => settingsChanged++;
        var before = svc.SettingsSnapshot();
        Assert.Equal((0.0, 1.0, (double?)null), (before.SidebarWidth, before.ChatZoom, before.ChatColumnWidth));

        var (updated, gatewayChanged) = svc.PatchSettings(Json("{\"sidebarWidth\":296,\"chatZoom\":1.2,\"chatColumnWidth\":1040}"));
        Assert.False(gatewayChanged);
        Assert.Equal((296.0, 1.2, (double?)1040), (updated.SidebarWidth, updated.ChatZoom, updated.ChatColumnWidth));
        Assert.Equal("Dark", updated.Theme);
        var saved = Settings.Peek(SettingsPath);
        Assert.Equal((296.0, 1.2, (double?)1040), (saved.SidebarWidth, saved.ChatZoom, saved.ChatColumnWidth));

        (updated, _) = svc.PatchSettings(Json("{\"ChatColumnWidth\":null}"));
        Assert.Null(updated.ChatColumnWidth);
        Assert.Equal((296.0, 1.2), (updated.SidebarWidth, updated.ChatZoom));
        using (var doc = JsonDocument.Parse(File.ReadAllText(SettingsPath)))
            Assert.Equal(JsonValueKind.Null, doc.RootElement.GetProperty("ChatColumnWidth").ValueKind);
        Assert.Null(Settings.Peek(SettingsPath).ChatColumnWidth);
        Assert.Equal(2, settingsChanged);
    }

    [Fact]
    public void The_sidebar_width_and_chat_zoom_cannot_be_patched_to_null_or_a_non_number()
    {
        var svc = Service("{\"ReadAt\":{}}");
        svc.PatchSettings(Json("{\"sidebarWidth\":300,\"chatZoom\":1.1}"));
        Assert.Throws<ArgumentException>(() => svc.PatchSettings(Json("{\"sidebarWidth\":null}")));
        Assert.Throws<ArgumentException>(() => svc.PatchSettings(Json("{\"chatZoom\":null}")));
        Assert.Throws<ArgumentException>(() => svc.PatchSettings(Json("{\"chatZoom\":\"NaN\"}")));
        Assert.Throws<ArgumentException>(() => svc.PatchSettings(Json("{\"chatColumnWidth\":\"Infinity\"}")));
        var now = svc.SettingsSnapshot();
        Assert.Equal((300.0, 1.1, (double?)null), (now.SidebarWidth, now.ChatZoom, now.ChatColumnWidth));
    }

    [Fact]
    public void A_malformed_patch_changes_nothing()
    {
        var svc = Service("{\"ReadAt\":{},\"Theme\":\"Dark\"}");
        Assert.Throws<ArgumentException>(() => svc.PatchSettings(Json("{\"theme\":null}")));
        Assert.Throws<ArgumentException>(() => svc.PatchSettings(Json("{\"zoom\":\"big\"}")));
        Assert.Throws<ArgumentException>(() => svc.PatchSettings(Json("[1]")));
        Assert.Throws<ArgumentException>(() => svc.PatchSettings(Json("{\"gateway\":{\"port\":null}}")));
        var now = svc.SettingsSnapshot();
        Assert.Equal("Dark", now.Theme);
        Assert.Equal(1.0, now.Zoom);
        Assert.Equal(7420, now.Gateway.Port);
    }

    [Fact]
    public void MutateSettings_and_UpdateLayout_save_under_the_service()
    {
        var svc = Service();
        svc.MutateSettings(s => s.RememberFolder(@"C:\work"));
        svc.UpdateLayout(new DeckLayout { Focused = 1, Columns = new() { new DeckColumn { Hosts = new() { "h1" }, Fraction = 0.5 } } });
        var saved = Settings.Peek(SettingsPath);
        Assert.Equal(@"C:\work", saved.RecentFolders[0]);
        Assert.Equal(1, saved.Deck.Focused);
        Assert.Equal(new[] { "h1" }, saved.Deck.Columns.Single().Hosts);
    }

    static JsonElement Json(string text) => JsonDocument.Parse(text).RootElement.Clone();

    // ---------------- external sessions ----------------

    [Fact]
    public void Sessions_no_host_runs_are_external_and_never_rows()
    {
        var svc = Service();
        var outside = Info("s9", "busy", "outside", pid: 9999);
        var companion = Info("c1", "busy", "Codex Companion Task: review", kind: "companion", pid: 9998, provider: SessionProvider.Codex);
        _hosts = new() { Host("h1", "s1") };
        _sessions = new() { Info("s1", "idle", "alpha"), outside, companion };
        svc.Rebuild();

        Assert.Equal(new[] { "h1" }, svc.DesktopSessions.Sessions.Select(e => e.HostId));
        Assert.Equal(new[] { "h1" }, svc.MobileCatalog.Select(e => e.HostId));
        var external = svc.DesktopSessions.External;
        Assert.Equal(new[] { "s9", "c1" }, external.Select(e => e.SessionId));
        Assert.Equal(1, svc.DesktopSessions.ExternalCount);
        var s9 = external.Single(e => e.SessionId == "s9");
        Assert.Equal("Working", s9.State);
        Assert.Equal(9999, s9.Pid);
        Assert.Equal("Opus 5", s9.ModelChip);
        Assert.Equal("Claude", s9.Provider);
        Assert.Equal("companion", external.Single(e => e.SessionId == "c1").Kind);
    }

    // ---------------- phone ends ----------------

    [Fact]
    public void A_session_a_phone_ended_is_forgotten_and_its_host_ended_or_removed()
    {
        var svc = Service();
        var forgotten = new List<string>();
        var killed = new List<string>();
        var removed = new List<string>();
        svc.ForgetSession = forgotten.Add;
        svc.KillHost = h => killed.Add(h.Id);
        svc.ForgetHost = h => removed.Add(h.Id);
        var store = new PhoneEndStore(Path.Combine(_dir, PhoneEndStore.FileName));
        store.Mark("h1", "s1", DateTime.UtcNow);
        store.Mark("h2", "s2", DateTime.UtcNow);
        var exited = Host("h2", "s2");
        exited.ExitCode = 0;
        Live((Host("h1", "s1"), Info("s1", "idle", "alpha")), (exited, Info("s2", "idle", "beta")));

        // A removal asks for another scan at once; a host still running is ended again on every pass, as the window does.
        svc.Rebuild();
        Assert.NotEmpty(killed);
        Assert.All(killed, id => Assert.Equal("h1", id));
        Assert.Equal(new[] { "h2" }, removed);
        Assert.Contains("s1", forgotten);
        Assert.Contains("s2", forgotten);

        killed.Clear();
        removed.Clear();
        svc.Rebuild();
        Assert.Equal(new[] { "h1" }, killed);
        Assert.Empty(removed);
    }

    // ---------------- shutdown freeze ----------------

    [Fact]
    public void Logoff_and_shutdown_freeze_the_registry_and_nothing_else_does()
    {
        int frozen = 0;
        foreach (int type in new[] { 0, 1, 2 }) Assert.False(DesktopStateService.OnConsoleCtrl(type, () => frozen++));
        Assert.Equal(0, frozen);
        Assert.False(DesktopStateService.OnConsoleCtrl(5, () => frozen++));
        Assert.False(DesktopStateService.OnConsoleCtrl(6, () => frozen++));
        Assert.Equal(2, frozen);
    }

    [Fact]
    public void FreezeForShutdown_sets_the_registry_frozen()
    {
        // SessionRegistry fixes its file path when first touched; let SessionRegistryTests point it at its scratch dir first.
        System.Runtime.CompilerServices.RuntimeHelpers.RunClassConstructor(typeof(SessionRegistryTests).TypeHandle);
        bool was = SessionRegistry.Frozen;
        try
        {
            DesktopStateService.FreezeForShutdown();
            Assert.True(SessionRegistry.Frozen);
        }
        finally { SessionRegistry.Frozen = was; }
    }

    // ---------------- watchers, debounce, probe ----------------

    [Fact]
    public void The_debounce_waits_for_quiet_caps_the_wait_and_spaces_refreshes()
    {
        var q = TimeSpan.FromMilliseconds(200);
        var cap = TimeSpan.FromMilliseconds(500);
        var gap = TimeSpan.FromMilliseconds(500);
        var t0 = At(0);
        Assert.Equal(t0.AddMilliseconds(200), RefreshDebouncer.NextDue(t0, t0, DateTime.MinValue, q, cap, gap));
        Assert.Equal(t0.AddMilliseconds(500), RefreshDebouncer.NextDue(t0.AddMilliseconds(400), t0, DateTime.MinValue, q, cap, gap));
        Assert.Equal(t0.AddMilliseconds(900), RefreshDebouncer.NextDue(t0.AddMilliseconds(500), t0.AddMilliseconds(500), t0.AddMilliseconds(400), q, cap, gap));
    }

    [Fact]
    public void A_burst_of_kicks_refreshes_once_and_a_steady_stream_is_not_starved()
    {
        int fired = 0;
        var times = new List<long>();
        var clock = Stopwatch.StartNew();
        using var debouncer = new RefreshDebouncer(() => { lock (times) times.Add(clock.ElapsedMilliseconds); Interlocked.Increment(ref fired); });
        for (int i = 0; i < 20; i++) { debouncer.Kick(); Thread.Sleep(5); }
        Assert.True(WaitFor(() => Volatile.Read(ref fired) >= 1, 3000));
        Thread.Sleep(700);
        Assert.Equal(1, Volatile.Read(ref fired));

        var until = clock.ElapsedMilliseconds + 1800;
        while (clock.ElapsedMilliseconds < until) { debouncer.Kick(); Thread.Sleep(50); }
        Thread.Sleep(800);
        lock (times)
        {
            Assert.True(times.Count >= 3, $"fired {times.Count} times");
            for (int i = 1; i < times.Count; i++) Assert.True(times[i] - times[i - 1] >= 450, $"refreshes {times[i] - times[i - 1]}ms apart");
        }
    }

    [Fact]
    public void A_write_to_a_watched_folder_triggers_a_rebuild()
    {
        var claude = Directory.CreateDirectory(Path.Combine(_dir, "claude-sessions")).FullName;
        var hosts = Path.Combine(_dir, "hosts");
        var svc = Service();
        svc.StartWatchers(claude, hosts, Array.Empty<string>());
        Assert.Equal(0, Volatile.Read(ref _scans));

        File.WriteAllText(Path.Combine(hosts, "h1.json"), "{}");
        Assert.True(WaitFor(() => Volatile.Read(ref _scans) >= 1, 5000), "a host record write did not rebuild");

        int after = Volatile.Read(ref _scans);
        File.WriteAllText(Path.Combine(claude, "123.json"), "{}");
        Assert.True(WaitFor(() => Volatile.Read(ref _scans) > after, 5000), "a session record write did not rebuild");

        svc.Dispose();
        Thread.Sleep(100);
        int disposed = Volatile.Read(ref _scans);
        File.WriteAllText(Path.Combine(hosts, "h2.json"), "{}");
        Thread.Sleep(1000);
        Assert.Equal(disposed, Volatile.Read(ref _scans));
    }

    [Fact]
    public void The_codex_probe_runs_on_its_own_thread_until_disposed()
    {
        var svc = Service();
        int probes = 0;
        svc.StartCodexProbe(TimeSpan.FromMilliseconds(20), () => Interlocked.Increment(ref probes));
        Assert.True(WaitFor(() => Volatile.Read(ref probes) >= 2, 3000));
        svc.Dispose();
        int stopped = Volatile.Read(ref probes);
        Thread.Sleep(200);
        Assert.Equal(stopped, Volatile.Read(ref probes));
    }

    static bool WaitFor(Func<bool> condition, int timeoutMs)
    {
        var clock = Stopwatch.StartNew();
        while (clock.ElapsedMilliseconds < timeoutMs)
        {
            if (condition()) return true;
            Thread.Sleep(20);
        }
        return condition();
    }
}
