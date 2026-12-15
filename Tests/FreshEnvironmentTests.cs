using System.Diagnostics;
using System.IO;
using Xunit;

namespace SessionDeck.Tests;

public class FreshEnvironmentTests
{
    [Fact]
    public void Apply_adds_registry_vars_lets_user_override_machine_and_merges_PATH()
    {
        var target = new Dictionary<string, string?>(StringComparer.OrdinalIgnoreCase)
        {
            ["USERNAME"] = "Jeremy",
            ["PATH"] = @"C:\stale",
            ["SD_DATA_DIR"] = @"C:\custom-test-dir",
            ["SHARED"] = "old",
        };
        var machine = new Dictionary<string, string>(StringComparer.OrdinalIgnoreCase)
        {
            ["PATH"] = @"C:\Windows\System32;C:\Program Files\Git\cmd;",
            ["SHARED"] = "from-machine",
            ["MACHINE_ONLY"] = "m1",
            ["SD_DATA_DIR"] = @"C:\should-not-overwrite",
        };
        var user = new Dictionary<string, string>(StringComparer.OrdinalIgnoreCase)
        {
            ["PATH"] = @"C:\Users\Jeremy\.local\bin;;C:\Tools\bin",
            ["SHARED"] = "from-user",
            ["CLOUD_CODE_URL"] = "http://127.0.0.1:8330",
        };

        FreshEnvironment.Apply(target, machine, user);

        Assert.Equal("Jeremy", target["USERNAME"]);
        Assert.Equal(@"C:\custom-test-dir", target["SD_DATA_DIR"]);
        Assert.Equal("from-user", target["SHARED"]);
        Assert.Equal("m1", target["MACHINE_ONLY"]);
        Assert.Equal("http://127.0.0.1:8330", target["CLOUD_CODE_URL"]);
        Assert.Equal(@"C:\Windows\System32;C:\Program Files\Git\cmd;C:\Users\Jeremy\.local\bin;C:\Tools\bin", target["PATH"]);
    }

    [Fact]
    public void Apply_removes_routing_and_previously_known_registry_vars_when_deleted_from_registry()
    {
        var target = new Dictionary<string, string?>(StringComparer.OrdinalIgnoreCase)
        {
            ["USERNAME"] = "Jeremy",
            ["PATH"] = @"C:\existing",
            ["CLOUD_CODE_URL"] = "http://127.0.0.1:8330",
            ["ANTHROPIC_BASE_URL"] = "http://127.0.0.1:8317",
            ["CUSTOM_USER_VAR"] = "was-set",
        };
        var machine = new Dictionary<string, string>(StringComparer.OrdinalIgnoreCase);
        var user = new Dictionary<string, string>(StringComparer.OrdinalIgnoreCase)
        {
            ["ANTHROPIC_BASE_URL"] = "http://127.0.0.1:8317",
        };

        FreshEnvironment.Apply(target, machine, user, new[] { "CUSTOM_USER_VAR" });

        Assert.False(target.ContainsKey("CLOUD_CODE_URL"));
        Assert.False(target.ContainsKey("CUSTOM_USER_VAR"));
        Assert.Equal("http://127.0.0.1:8317", target["ANTHROPIC_BASE_URL"]);
        Assert.Equal("Jeremy", target["USERNAME"]);
        Assert.Equal(@"C:\existing", target["PATH"]);
    }

    [Theory]
    [InlineData("Agy", "CLOUD_CODE_URL", "http://127.0.0.1:8330", "CLOUD_CODE_URL=http://127.0.0.1:8330")]
    [InlineData("Agy", "CLOUD_CODE_URL", "  ", "")]
    [InlineData("Claude", "ANTHROPIC_BASE_URL", "http://127.0.0.1:8317", "ANTHROPIC_BASE_URL=http://127.0.0.1:8317")]
    [InlineData("Codex", "OPENAI_BASE_URL", "http://127.0.0.1:9000", "OPENAI_BASE_URL=http://127.0.0.1:9000")]
    [InlineData("OpenCode", "CLOUD_CODE_URL", "http://127.0.0.1:8330", "")]
    [InlineData("Shell", "CLOUD_CODE_URL", "http://127.0.0.1:8330", "")]
    public void RoutingEnvFor_tracks_only_each_providers_own_endpoint_variable(string provider, string varName, string val, string expected)
    {
        string actual = FreshEnvironment.RoutingEnvFor(provider, n => n == varName ? val : null);
        Assert.Equal(expected, actual);
    }

    [Fact]
    public void ReadHostProcessEnvVar_reads_present_and_absent_vars_from_live_process_PEB()
    {
        const string Present = "SD_TEST_PEB_PRESENT_VAR";
        const string Absent = "SD_TEST_PEB_ABSENT_VAR_9F3A";
        string? prior = Environment.GetEnvironmentVariable(Present);
        try
        {
            Environment.SetEnvironmentVariable(Present, "http://127.0.0.1:8330");
            using var self = Process.GetCurrentProcess();
            long ticks = self.StartTime.ToUniversalTime().Ticks;

            Assert.Equal("http://127.0.0.1:8330", FreshEnvironment.ReadHostProcessEnvVar(self.Id, ticks, Present));
            Assert.Equal("", FreshEnvironment.ReadHostProcessEnvVar(self.Id, ticks, Absent));
            Assert.Null(FreshEnvironment.ReadHostProcessEnvVar(0, 0, Present));
        }
        finally
        {
            Environment.SetEnvironmentVariable(Present, prior);
        }
    }

    [Fact]
    public void IsEnvBehind_detects_drift_for_recorded_and_legacy_hosts_without_touching_profiles()
    {
        Func<string, string?> reg = n => n switch
        {
            "CLOUD_CODE_URL" => "http://127.0.0.1:8330",
            "ANTHROPIC_BASE_URL" => "http://127.0.0.1:8317",
            _ => null,
        };

        // New Agy host missing CLOUD_CODE_URL -> behind; matching -> up to date.
        var agyStale = new SessionDeck.Host.HostRecord { Id = "h1", Provider = "Agy", RoutingEnv = "" };
        var agyOk = new SessionDeck.Host.HostRecord { Id = "h2", Provider = "Agy", RoutingEnv = "CLOUD_CODE_URL=http://127.0.0.1:8330" };
        Assert.True(SessionRow.IsEnvBehind(agyStale, reg));
        Assert.False(SessionRow.IsEnvBehind(agyOk, reg));

        // Removing CLOUD_CODE_URL from Registry marks hosts still pointing at the proxy as behind.
        Assert.True(SessionRow.IsEnvBehind(agyOk, _ => null));

        // Legacy host (RoutingEnv == null) inspects PEB via legacyReader.
        var legacyAgyMissing = new SessionDeck.Host.HostRecord { Id = "h3", Provider = "Agy", HostPid = 42, RoutingEnv = null };
        Assert.True(SessionRow.IsEnvBehind(legacyAgyMissing, reg, _ => ""));

        // Legacy Claude host that already has ANTHROPIC_BASE_URL -> NOT behind (zero needless restarts).
        var legacyClaudeOk = new SessionDeck.Host.HostRecord { Id = "h4", Provider = "Claude", HostPid = 43, RoutingEnv = null };
        Assert.False(SessionRow.IsEnvBehind(legacyClaudeOk, reg, _ => "http://127.0.0.1:8317"));

        // Unreadable legacy host (null) or HostPid == 0 stays conservative (never blind-restarts).
        Assert.False(SessionRow.IsEnvBehind(legacyAgyMissing, reg, _ => null));
        Assert.False(SessionRow.IsEnvBehind(new SessionDeck.Host.HostRecord { Id = "h5", Provider = "Agy", HostPid = 0, RoutingEnv = null }, reg, _ => ""));

        // Profile/wrapper Claude sessions own their own endpoint and are excluded.
        var heretic = new SessionDeck.Host.HostRecord { Id = "h6", Provider = "Claude", Profile = "heretic", RoutingEnv = "" };
        Assert.False(SessionRow.IsEnvBehind(heretic, reg));
    }

    [Fact]
    public void AutoRestartLedger_env_kinds_stay_isolated_per_provider()
    {
        string dir = Path.Combine(Path.GetTempPath(), "sd-env-ledger-" + Guid.NewGuid().ToString("N"));
        Directory.CreateDirectory(dir);
        try
        {
            string path = Path.Combine(dir, "auto-restarts.json");
            var ledger = new AutoRestartLedger(path);
            string agyKind = AutoRestartLedger.EnvKind(SessionProvider.Agy);
            string claudeKind = AutoRestartLedger.EnvKind(SessionProvider.Claude);

            ledger.Record("s-agy", "env-CLOUD_CODE_URL=http://127.0.0.1:8330", agyKind);
            ledger.Record("s-claude", "env-ANTHROPIC_BASE_URL=http://127.0.0.1:8317", claudeKind);

            // Both remain recorded and neither overwrites the other.
            Assert.True(ledger.Done("s-agy", "env-CLOUD_CODE_URL=http://127.0.0.1:8330", agyKind));
            Assert.True(ledger.Done("s-claude", "env-ANTHROPIC_BASE_URL=http://127.0.0.1:8317", claudeKind));

            // Changing Agy's env target clears older Agy entries without affecting Claude.
            ledger.Record("s-agy-2", "env-none", agyKind);
            Assert.False(ledger.Done("s-agy", "env-CLOUD_CODE_URL=http://127.0.0.1:8330", agyKind));
            Assert.True(ledger.Done("s-agy-2", "env-none", agyKind));
            Assert.True(ledger.Done("s-claude", "env-ANTHROPIC_BASE_URL=http://127.0.0.1:8317", claudeKind));
        }
        finally
        {
            try { Directory.Delete(dir, true); } catch { }
        }
    }

    [Fact]
    public void CanAutoResume_checks_AgyDisk_transcript_for_Agy_and_InstalledVersions_ignores_Agy()
    {
        string brain = Path.Combine(Path.GetTempPath(), "sd-agy-disk-" + Guid.NewGuid().ToString("N"));
        string uuid = Guid.NewGuid().ToString("D");
        try
        {
            var disk = new SessionDeck.Host.AgyDisk(brain);
            Assert.False(disk.HasTranscript(uuid));
            Assert.False(SessionsWindow.CanAutoResume(SessionProvider.Agy, uuid, "", isChat: true, disk.HasTranscript));

            string logs = Path.Combine(brain, uuid, ".system_generated", "logs");
            Directory.CreateDirectory(logs);
            File.WriteAllText(Path.Combine(logs, "transcript.jsonl"), "{}\n");

            Assert.True(disk.HasTranscript(uuid));
            Assert.True(SessionsWindow.CanAutoResume(SessionProvider.Agy, uuid, "", isChat: true, disk.HasTranscript));
            Assert.False(SessionsWindow.CanAutoResume(SessionProvider.Agy, "not-a-uuid", "", isChat: true, disk.HasTranscript));
            Assert.Equal("", InstalledVersions.For(SessionProvider.Agy));
            Assert.Equal("", InstalledVersions.For(SessionProvider.OpenCode));
        }
        finally
        {
            try { Directory.Delete(brain, true); } catch { }
        }
    }
}
