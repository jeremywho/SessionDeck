using System.IO;
using SessionDeck.Daemon;
using SessionDeck.Host;
using Xunit;

namespace SessionDeck.Tests;

public class DaemonServicesTests
{
    static readonly DateTime T0 = new(2026, 12, 18, 12, 0, 0, DateTimeKind.Utc);

    static UsageMeter Meter(string label, int percent, string note = "") =>
        new() { Label = label, Percent = percent, Severity = "normal", Note = note };

    static async Task WaitUntil(Func<bool> condition)
    {
        var deadline = DateTime.UtcNow.AddSeconds(5);
        while (!condition())
        {
            if (DateTime.UtcNow > deadline) throw new TimeoutException("condition not met within 5 s");
            await Task.Delay(10);
        }
    }

    // ---------------- UsageService ----------------

    sealed class UsageRig
    {
        public DateTime Now = T0;
        public bool Cpa;
        public CpaUsageSnapshot? CpaReading;
        public AccountInfo Account = new() { Email = "a@example.com", Organization = "Org", AccountUuid = "u1" };
        public Func<int, List<UsageMeter>?> Api = _ => null;
        public int ApiCalls;
        public List<UsageMeter> Codex = new() { Meter("Codex 5h", 10, "Codex plan") };
        public readonly List<UsageSnapshot> Events = new();

        public UsageService Build()
        {
            var svc = new UsageService(
                isCpaConfigured: () => Cpa,
                fetchCpa: _ => Task.FromResult(CpaReading),
                fetchApi: _ => Task.FromResult(Api(++ApiCalls)),
                readAccount: () => Account,
                readCodexMeters: () => Codex,
                utcNow: () => Now,
                startWatcher: false);
            svc.Changed += s => { lock (Events) Events.Add(s); };
            return svc;
        }
    }

    [Fact]
    public async Task Usage_cpa_mode_shows_the_selected_account_with_codex_meters_last_and_ages_to_stale()
    {
        var rig = new UsageRig
        {
            Cpa = true,
            CpaReading = new CpaUsageSnapshot
            {
                AccountKey = "cpa:b@example.com", Email = "b@example.com", ProxyUp = true, HasData = true,
                Meters = new() { Meter("5h", 40, "CPA · selected Claude account") },
            },
        };
        using var svc = rig.Build();

        await svc.RefreshAsync(force: true);

        var s = svc.Latest;
        Assert.Equal(("cpa", "b@example.com", "cpa:b@example.com", "· CPA", false, true), (s.Source, s.Email, s.AccountUuid, s.StateLabel, s.IsStale, s.ProxyUp));
        Assert.Equal(new[] { ("5h", 40), ("Codex 5h", 10) }, s.Meters.Select(m => (m.Label, m.Percent)));
        Assert.Null(s.Meters[0].ResetsAtUtc);
        Assert.Null(s.Meters[1].ReadAtUtc);
        Assert.Equal(0, rig.ApiCalls);

        rig.Now = T0 + TimeSpan.FromMinutes(6);
        await svc.RefreshAsync();
        Assert.Equal(("· CPA · 6m old", true), (svc.Latest.StateLabel, svc.Latest.IsStale));
        Assert.Equal(2, rig.Events.Count);
    }

    [Fact]
    public async Task Usage_cpa_mode_before_a_reading_is_connecting_and_never_the_direct_login()
    {
        var rig = new UsageRig { Cpa = true };
        using var svc = rig.Build();

        await svc.RefreshAsync(force: true);

        Assert.Equal(("cpa", "", "· connecting"), (svc.Latest.Source, svc.Latest.Email, svc.Latest.StateLabel));
        Assert.Equal(new[] { "Codex 5h" }, svc.Latest.Meters.Select(m => m.Label));
    }

    [Fact]
    public async Task Usage_direct_mode_prefers_the_api_and_appends_codex_meters()
    {
        var rig = new UsageRig { Api = _ => new() { Meter("Week", 20) } };
        rig.Account.Meters = new() { Meter("Week", 99) };
        using var svc = rig.Build();

        await svc.RefreshAsync(force: true);

        var s = svc.Latest;
        Assert.Equal(("api", "a@example.com", "Org", "u1", "", false), (s.Source, s.Email, s.Organization, s.AccountUuid, s.StateLabel, s.IsStale));
        Assert.Equal(T0, s.FetchedAtUtc);
        Assert.Equal(new[] { ("Week", 20), ("Codex 5h", 10) }, s.Meters.Select(m => (m.Label, m.Percent)));

        rig.Now = T0 + TimeSpan.FromMinutes(40);
        await svc.RefreshAsync();
        Assert.Equal(("· 40m old", true), (svc.Latest.StateLabel, svc.Latest.IsStale));
    }

    [Fact]
    public async Task Usage_direct_mode_falls_back_to_the_config_cache_when_the_api_fails()
    {
        var cachedAt = new DateTime(2026, 12, 18, 6, 30, 0, DateTimeKind.Local);
        var rig = new UsageRig { Api = _ => null };
        rig.Account.Meters = new() { Meter("5h", 55) };
        rig.Account.FetchedAt = cachedAt;
        using var svc = rig.Build();

        await svc.RefreshAsync(force: true);

        var s = svc.Latest;
        Assert.Equal(("cache", "· cached", false), (s.Source, s.StateLabel, s.IsStale));
        Assert.Equal(cachedAt.ToUniversalTime(), s.FetchedAtUtc);
        Assert.Equal(new[] { ("5h", 55), ("Codex 5h", 10) }, s.Meters.Select(m => (m.Label, m.Percent)));
        Assert.Equal(1, rig.ApiCalls);
    }

    [Fact]
    public async Task Usage_an_account_switch_during_the_fetch_discards_that_response_and_polls_again()
    {
        var rig = new UsageRig();
        rig.Api = call =>
        {
            if (call == 1)
            {
                rig.Account = new AccountInfo { Email = "c@example.com", AccountUuid = "u2", Meters = new() { Meter("5h", 3) } };
                return new() { Meter("5h", 77) };
            }
            return new() { Meter("5h", 11) };
        };
        using var svc = rig.Build();

        await svc.RefreshAsync(force: true);

        Assert.Equal(2, rig.ApiCalls);
        Assert.Equal(("api", "c@example.com", "u2"), (svc.Latest.Source, svc.Latest.Email, svc.Latest.AccountUuid));
        Assert.Equal(new[] { ("5h", 11), ("Codex 5h", 10) }, svc.Latest.Meters.Select(m => (m.Label, m.Percent)));
        Assert.DoesNotContain(rig.Events, e => e.Meters.Any(m => m.Percent == 77));
    }

    [Fact]
    public async Task Usage_an_unchanged_reading_does_not_raise_changed_again()
    {
        var rig = new UsageRig { Api = _ => new() { Meter("5h", 30) } };
        using var svc = rig.Build();

        await svc.RefreshAsync(force: true);
        Assert.Single(rig.Events);

        rig.Now = T0 + TimeSpan.FromMinutes(1);
        await svc.RefreshAsync();
        rig.Codex = new() { Meter("Codex 5h", 10, "Codex plan") };
        await svc.RefreshAsync();

        Assert.Single(rig.Events);
        Assert.Equal(T0, svc.Latest.FetchedAtUtc);
    }

    // ---------------- PrBoardService ----------------

    sealed class PrRig
    {
        public DateTime Now = T0;
        public DateTime FetchedAt = T0;
        public IReadOnlyList<PullRequest> Prs = Array.Empty<PullRequest>();
        public int Fetches;
        public int Mutations;
        public readonly Settings Settings = new() { PrRepoRoots = new(), PrExpandedSeries = new(), PrCollapsedSections = new() };
        public readonly List<PrBoardUpdate> Events = new();

        public PrBoardService Build(bool visible = true, bool hasPrPane = true)
        {
            var svc = new PrBoardService(
                getSettings: () => Settings,
                mutateSettings: change => { lock (Settings) { change(Settings); Mutations++; } },
                getSources: () => Array.Empty<SessionSource>(),
                describeSession: _ => null,
                fetchGithub: _ =>
                {
                    Interlocked.Increment(ref Fetches);
                    return Task.FromResult(new PrSnapshot(PrSourceStatus.Ok, Prs, Array.Empty<string>(), "", FetchedAt));
                },
                scanWorktrees: (_, _) => (new List<Worktree>(), new Dictionary<string, LocalState>()),
                utcNow: () => Now,
                visible: visible,
                hasPrPane: hasPrPane);
            svc.Changed += u => { lock (Events) Events.Add(u); };
            return svc;
        }
    }

    static PullRequest Pr(int number, string title, string head) => new()
    {
        Id = "PR_" + number, Repo = "Owner/Repo", Number = number, Title = title, Url = $"https://github.com/Owner/Repo/pull/{number}",
        CreatedAt = T0.AddDays(-1), BaseRef = "main", HeadRef = head, HeadOid = "oid" + number,
    };

    static IReadOnlyList<PullRequest> SeriesPair() => new[] { Pr(1, "Ship it", "ship-1"), Pr(2, "Ship it", "ship-2") };

    [Fact]
    public void Pr_cadence_and_signature_match_the_desktop_controller()
    {
        foreach (bool visible in new[] { true, false })
            Assert.Equal(PrPaneController.IntervalsFor(visible), PrBoardService.IntervalsFor(visible));
        Assert.Equal(PrPaneController.PastMinGap(T0, T0.AddSeconds(14)), PrBoardService.PastMinGap(T0, T0.AddSeconds(14)));
        Assert.Equal(PrPaneController.PastMinGap(T0, T0.AddSeconds(15)), PrBoardService.PastMinGap(T0, T0.AddSeconds(15)));
        var board = new Board("ok", "", Array.Empty<string>(), T0, 150, 0, Array.Empty<BoardSection>());
        Assert.Equal(PrPaneController.Signature(board), PrBoardService.Signature(board));
    }

    [Fact]
    public void Pr_polling_slows_down_when_the_desktop_is_hidden()
    {
        var rig = new PrRig();
        using var svc = rig.Build(visible: true);
        svc.Start();
        Assert.Equal(PrBoardService.IntervalsFor(visible: true), svc.CurrentIntervals);

        svc.SetVisibility(visible: false, hasPrPane: true);

        var hidden = svc.CurrentIntervals;
        Assert.Equal((TimeSpan.FromMinutes(5), TimeSpan.FromSeconds(60), TimeSpan.FromMinutes(15)), hidden);
    }

    [Fact]
    public async Task Pr_nothing_is_polled_without_a_pull_requests_column_and_the_first_one_fetches_at_once()
    {
        var rig = new PrRig();
        using var svc = rig.Build(visible: true, hasPrPane: false);
        svc.Start();
        await svc.RequestRefreshAsync(force: true);

        Assert.Equal(0, rig.Fetches);
        Assert.Equal("loading", svc.Current.Status);

        svc.SetVisibility(visible: true, hasPrPane: true);
        await WaitUntil(() => svc.Current.Status == "ok");
        Assert.Equal(1, rig.Fetches);
    }

    [Fact]
    public async Task Pr_github_keeps_a_minimum_gap_unless_forced()
    {
        var rig = new PrRig();
        using var svc = rig.Build();

        await svc.RequestRefreshAsync(force: false);
        await svc.RequestRefreshAsync(force: false);
        Assert.Equal(1, rig.Fetches);

        await svc.RequestRefreshAsync(force: true);
        Assert.Equal(2, rig.Fetches);

        rig.Now = T0 + TimeSpan.FromSeconds(15);
        await svc.RequestRefreshAsync(force: false);
        Assert.Equal(3, rig.Fetches);
    }

    [Fact]
    public async Task Pr_toggles_persist_through_the_settings_owner_and_are_full_changes()
    {
        var rig = new PrRig { Prs = SeriesPair() };
        using var svc = rig.Build();
        await svc.RequestRefreshAsync();
        var series = Assert.Single(Assert.Single(svc.Current.Sections).Rows);
        Assert.Equal(("series:owner/repo|Ship it", false), (series.Key, series.Expanded));
        lock (rig.Events) rig.Events.Clear();
        int mutationsBefore = rig.Mutations;

        var collapsed = svc.ToggleSection("Live");

        Assert.Equal(new[] { "Live" }, rig.Settings.PrCollapsedSections);
        Assert.True(Assert.Single(collapsed.Sections).Collapsed);
        var update = Assert.Single(rig.Events);
        Assert.True(update.FullChange);
        Assert.Equal(PrBoardService.Signature(collapsed), update.Signature);

        var expanded = svc.ToggleSeries("owner/repo|Ship it");

        Assert.Equal(new[] { "owner/repo|Ship it" }, rig.Settings.PrExpandedSeries);
        Assert.True(Assert.Single(Assert.Single(expanded.Sections).Rows).Expanded);
        Assert.Equal(2, rig.Events.Count);
        Assert.True(rig.Events[1].FullChange);
        Assert.Equal(mutationsBefore + 2, rig.Mutations);

        svc.ToggleSection("Live");
        Assert.Empty(rig.Settings.PrCollapsedSections);
        Assert.False(Assert.Single(svc.Current.Sections).Collapsed);
    }

    [Fact]
    public async Task Pr_the_same_data_fetched_later_is_not_a_full_change()
    {
        var rig = new PrRig { Prs = SeriesPair() };
        using var svc = rig.Build();
        await svc.RequestRefreshAsync();
        Assert.True(Assert.Single(rig.Events).FullChange);

        rig.FetchedAt = T0 + TimeSpan.FromMinutes(1);
        await svc.RequestRefreshAsync(force: true);

        Assert.Equal(2, rig.Events.Count);
        var update = rig.Events[1];
        Assert.False(update.FullChange);
        Assert.Equal(rig.FetchedAt, update.Board.FetchedAt);
        Assert.Equal(rig.Events[0].Signature, update.Signature);
    }

    [Fact]
    public async Task Pr_expanded_series_that_are_gone_are_pruned_once()
    {
        var rig = new PrRig { Prs = SeriesPair() };
        rig.Settings.PrExpandedSeries.AddRange(new[] { "owner/repo|Ship it", "owner/repo|Gone" });
        using var svc = rig.Build();

        await svc.RequestRefreshAsync(force: true);
        Assert.Equal(new[] { "owner/repo|Ship it" }, rig.Settings.PrExpandedSeries);
        Assert.Equal(1, rig.Mutations);

        await svc.RequestRefreshAsync(force: true);
        Assert.Equal(1, rig.Mutations);
    }

    // ---------------- UpkeepService ----------------

    const string Installed = "2.0.1";

    static UpkeepCandidate Candidate(string host = "h1", string session = "s1", SessionState state = SessionState.Completed, TimeSpan? idleFor = null,
        string version = Installed, int protocol = -1, int chatRevision = 0, bool isChat = false, bool exited = false, bool envBehind = false,
        bool canRestart = true, SessionProvider provider = SessionProvider.Claude) =>
        new(host, session, provider, version, protocol < 0 ? HostRecord.CurrentProtocol : protocol, chatRevision, isChat, exited, state,
            T0 - (idleFor ?? TimeSpan.FromMinutes(10)), envBehind, canRestart);

    static string InstalledOf(SessionProvider p) => p == SessionProvider.Claude ? Installed : "";

    static string EnvOf(SessionProvider p) => $"env-{FreshEnvironment.RoutingVarFor(p.ToString())}=http://127.0.0.1:8317";

    static List<UpkeepDecision> Select(AutoRestartLedger ledger, IReadOnlyList<UpkeepCandidate> candidates, string? active = null, bool focused = false,
        bool enabled = true) =>
        UpkeepService.SelectAutoRestarts(candidates, ledger, active, focused, enabled, InstalledOf, T0, null, EnvOf);

    sealed class TempLedger : IDisposable
    {
        public readonly string Path = System.IO.Path.Combine(System.IO.Path.GetTempPath(), $"sd-upkeep-{Guid.NewGuid():N}.json");
        public AutoRestartLedger Open() => new(Path);
        public void Dispose() { try { File.Delete(Path); } catch { } }
    }

    [Fact]
    public void Upkeep_selects_nothing_when_auto_restart_is_off()
    {
        using var tmp = new TempLedger();
        Assert.Empty(Select(tmp.Open(), new[] { Candidate(version: "2.0.0") }, enabled: false));
    }

    [Fact]
    public void Upkeep_picks_each_kind_of_behind_idle_host_with_the_desktops_ledger_targets()
    {
        using var tmp = new TempLedger();
        var ledger = tmp.Open();

        var cli = Assert.Single(Select(ledger, new[] { Candidate(version: "2.0.0") }));
        Assert.Equal(("h1", "s1", UpkeepService.ReasonCli, AutoRestartLedger.Cli, Installed), (cli.HostId, cli.SessionId, cli.Reason, cli.LedgerKind, cli.LedgerTarget));

        var host = Assert.Single(Select(ledger, new[] { Candidate(protocol: HostRecord.CurrentProtocol - 1) }));
        Assert.Equal((UpkeepService.ReasonHost, AutoRestartLedger.HostProtocol, $"host-protocol-{HostRecord.CurrentProtocol}"), (host.Reason, host.LedgerKind, host.LedgerTarget));

        var chat = Assert.Single(Select(ledger, new[] { Candidate(isChat: true, chatRevision: ChatStream.Revision - 1) }));
        Assert.Equal((UpkeepService.ReasonChat, AutoRestartLedger.ChatHost, $"chat-host-{ChatStream.Revision}"), (chat.Reason, chat.LedgerKind, chat.LedgerTarget));

        var env = Assert.Single(Select(ledger, new[] { Candidate(envBehind: true) }));
        Assert.Equal((UpkeepService.ReasonEnv, AutoRestartLedger.EnvKind(SessionProvider.Claude), "env-ANTHROPIC_BASE_URL=http://127.0.0.1:8317"),
            (env.Reason, env.LedgerKind, env.LedgerTarget));

        Assert.Empty(Select(ledger, new[] { Candidate(), Candidate(isChat: true, chatRevision: ChatStream.Revision) }));
    }

    [Fact]
    public void Upkeep_never_restarts_the_active_tab_of_a_focused_desktop()
    {
        using var tmp = new TempLedger();
        var ledger = tmp.Open();
        var candidates = new[] { Candidate("h1", "s1", version: "2.0.0"), Candidate("h2", "s2", version: "2.0.0") };

        Assert.Equal(new[] { "h2" }, Select(ledger, candidates, active: "h1", focused: true).Select(d => d.HostId));
        Assert.Equal(new[] { "h1", "h2" }, Select(ledger, candidates, active: "h1", focused: false).Select(d => d.HostId));
    }

    [Theory]
    [InlineData("Working")]
    [InlineData("Awaiting")]
    [InlineData("Error")]
    [InlineData("Scheduled")]
    [InlineData("Idle")]
    public void Upkeep_only_touches_sessions_that_finished_their_turn(string state)
    {
        using var tmp = new TempLedger();
        Assert.Empty(Select(tmp.Open(), new[] { Candidate(state: Enum.Parse<SessionState>(state), version: "2.0.0") }));
    }

    [Fact]
    public void Upkeep_skips_hosts_inside_the_idle_grace_exited_or_not_restartable()
    {
        using var tmp = new TempLedger();
        var ledger = tmp.Open();
        Assert.Empty(Select(ledger, new[] { Candidate(version: "2.0.0", idleFor: TimeSpan.FromSeconds(90)) }));
        Assert.Single(Select(ledger, new[] { Candidate(version: "2.0.0", idleFor: UpkeepService.IdleBeforeRestart) }));
        Assert.Empty(Select(ledger, new[] { Candidate(version: "2.0.0", exited: true) }));
        Assert.Empty(Select(ledger, new[] { Candidate(version: "2.0.0", canRestart: false) }));
    }

    [Fact]
    public void Upkeep_respects_the_ledger_per_kind()
    {
        using var tmp = new TempLedger();
        var ledger = tmp.Open();
        ledger.Record("s1", Installed, AutoRestartLedger.Cli);

        Assert.Empty(Select(ledger, new[] { Candidate(version: "2.0.0") }));
        var host = Assert.Single(Select(ledger, new[] { Candidate(version: "2.0.0", protocol: HostRecord.CurrentProtocol - 1) }));
        Assert.Equal(AutoRestartLedger.HostProtocol, host.LedgerKind);
    }

    [Fact]
    public void Upkeep_targets_are_the_same_strings_the_desktop_records()
    {
        foreach (var (protocol, isChat, revision) in new[] { (HostRecord.CurrentProtocol, true, 0), (HostRecord.CurrentProtocol - 1, true, 0), (3, false, 0),
                     (HostRecord.CurrentProtocol, false, 0), (HostRecord.CurrentProtocol, true, ChatStream.Revision) })
        {
            var record = new HostRecord { Id = "h", SessionId = "s", Protocol = protocol, ChatRevision = revision, Kind = isChat ? ChatStream.Kind : "" };
            Assert.Equal(SessionRow.UpkeepTarget(record), UpkeepService.HostTarget(protocol, isChat));
            Assert.Equal(SessionRow.IsBehind(record), UpkeepService.IsHostBehind(protocol, revision, isChat));
        }

        foreach (var provider in new[] { SessionProvider.Claude, SessionProvider.Codex, SessionProvider.Agy, SessionProvider.OpenCode })
        foreach (string? value in new[] { "http://127.0.0.1:8317", null })
        {
            Func<string, string?> read = _ => value;
            var record = new HostRecord { Id = "h", Provider = provider.ToString() };
            Assert.Equal(SessionRow.EnvTarget(provider, record, read).Target, UpkeepService.EnvTargetFor(provider, read));
        }
    }

    static UpkeepService UpkeepWith(TempLedger tmp, Func<UpkeepDecision, Task<bool>> onRestart, Func<DateTime> now) => new(
        onRestart: onRestart,
        autoRestartEnabled: () => true,
        ledger: tmp.Open(),
        installedVersionOf: InstalledOf,
        envTargetOf: EnvOf,
        refreshVersions: () => { },
        codexNeedsUpdate: () => false,
        ensureCodexCurrent: () => Task.FromResult(true),
        refreshEnvironment: () => { },
        utcNow: now);

    [Fact]
    public async Task Upkeep_restarts_one_host_at_a_time_and_records_every_reason_once_it_succeeds()
    {
        using var tmp = new TempLedger();
        var restarts = new List<UpkeepDecision>();
        var release = new TaskCompletionSource<bool>(TaskCreationOptions.RunContinuationsAsynchronously);
        using var svc = UpkeepWith(tmp, d => { lock (restarts) restarts.Add(d); return release.Task; }, () => T0);
        var candidates = new[] { Candidate("h1", "s1", version: "2.0.0", envBehind: true), Candidate("h2", "s2", version: "2.0.0") };

        var first = svc.RunCheckAsync(candidates);
        await WaitUntil(() => { lock (restarts) return restarts.Count == 1; });
        await svc.RunCheckAsync(candidates);

        Assert.Equal("h1", Assert.Single(restarts).HostId);
        Assert.False(tmp.Open().Done("s1", Installed, AutoRestartLedger.Cli));

        release.SetResult(true);
        await first;
        var persisted = tmp.Open();
        Assert.True(persisted.Done("s1", Installed, AutoRestartLedger.Cli));
        Assert.True(persisted.Done("s1", EnvOf(SessionProvider.Claude), AutoRestartLedger.EnvKind(SessionProvider.Claude)));
        Assert.False(persisted.Done("s2", Installed, AutoRestartLedger.Cli));

        await svc.RunCheckAsync(candidates);
        Assert.Equal(new[] { "h1", "h2" }, restarts.Select(d => d.HostId));
        await svc.RunCheckAsync(candidates);
        Assert.Equal(2, restarts.Count);
    }

    [Fact]
    public async Task Upkeep_a_restart_that_fails_records_nothing_and_backs_off_without_blocking_others()
    {
        using var tmp = new TempLedger();
        var now = T0;
        var restarts = new List<string>();
        using var svc = UpkeepWith(tmp, d =>
        {
            lock (restarts) restarts.Add(d.HostId);
            return d.HostId == "h1" ? Task.FromResult(false) : throw new InvalidOperationException("spawn failed");
        }, () => now);
        var candidates = new[] { Candidate("h1", "s1", version: "2.0.0"), Candidate("h2", "s2", version: "2.0.0") };

        await svc.RunCheckAsync(candidates);
        Assert.False(tmp.Open().Done("s1", Installed, AutoRestartLedger.Cli));

        await svc.RunCheckAsync(candidates);
        Assert.False(tmp.Open().Done("s2", Installed, AutoRestartLedger.Cli));
        await svc.RunCheckAsync(candidates);
        Assert.Equal(new[] { "h1", "h2" }, restarts);

        now = T0 + UpkeepService.RetryFailedAfter;
        await svc.RunCheckAsync(candidates);
        Assert.Equal(new[] { "h1", "h2", "h1" }, restarts);
    }

    [Fact]
    public async Task Upkeep_does_not_restart_the_active_focused_host_through_the_service()
    {
        using var tmp = new TempLedger();
        int restarts = 0;
        using var svc = UpkeepWith(tmp, _ => { Interlocked.Increment(ref restarts); return Task.FromResult(true); }, () => T0);
        var candidates = new[] { Candidate("h1", "s1", version: "2.0.0") };

        svc.SetDesktopFocus("h1", focused: true);
        await svc.RunCheckAsync(candidates);
        Assert.Equal(0, restarts);

        svc.SetDesktopFocus("h1", focused: false);
        await svc.RunCheckAsync(candidates);
        Assert.Equal(1, restarts);
    }
}
