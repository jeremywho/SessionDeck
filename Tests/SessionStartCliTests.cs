using System.IO;
using System.Net;
using SessionDeck.Gateway;
using Xunit;

namespace SessionDeck.Tests;

public class SessionStartCliTests
{
    static readonly string Home = Environment.GetFolderPath(Environment.SpecialFolder.UserProfile);

    [Fact]
    public void Defaults_to_an_Agy_chat_in_the_current_directory()
    {
        var (req, err) = SessionStartCli.Parse(Array.Empty<string>(), currentDir: () => Home);
        Assert.Null(err);
        Assert.NotNull(req);
        Assert.Equal(("Agy", Home, "", "", "", "", true), (req!.Provider, req.Cwd, req.Name, req.Prompt, req.Model, req.Effort, req.Chat));
    }

    [Fact]
    public void Parses_flags_and_prompt_sources_cleanly()
    {
        var (inline, e1) = SessionStartCli.Parse(new[] { "--provider", "Claude", "--cwd", Home, "--title", "Auth fix", "--prompt", "Investigate token refresh", "--model", "opus", "--effort", "high" });
        Assert.Null(e1);
        Assert.Equal(("Claude", Home, "Auth fix", "Investigate token refresh", "opus", "high", true),
            (inline!.Provider, inline.Cwd, inline.Name, inline.Prompt, inline.Model, inline.Effort, inline.Chat));

        var (fromFile, e2) = SessionStartCli.Parse(new[] { "--cwd", Home, "--prompt-file", "handoff.md", "--terminal" }, readFile: p => p == "handoff.md" ? "line 1\nline 2\n" : throw new FileNotFoundException());
        Assert.Null(e2);
        Assert.Equal(("Agy", Home, "line 1\nline 2", false), (fromFile!.Provider, fromFile.Cwd, fromFile.Prompt, fromFile.Chat));

        var (fromStdin, e3) = SessionStartCli.Parse(new[] { "--cwd", Home, "--prompt-stdin" }, readStdin: () => "  continue here  ");
        Assert.Null(e3);
        Assert.Equal("continue here", fromStdin!.Prompt);
    }

    [Fact]
    public void Rejects_unknown_flags_missing_values_and_multiple_prompt_sources()
    {
        Assert.Contains("unknown option", SessionStartCli.Parse(new[] { "--bogus" }).Error);
        Assert.Contains("missing value", SessionStartCli.Parse(new[] { "--prompt" }).Error);
        Assert.Contains("at most one", SessionStartCli.Parse(new[] { "--prompt", "a", "--prompt-stdin" }, readStdin: () => "b").Error);
    }

    [Fact]
    public async Task Posts_to_a_running_gateway_with_admin_token_and_falls_back_when_offline()
    {
        StartRequest? received = null;
        string dir = Path.Combine(Path.GetTempPath(), "sd-cli-test-" + Guid.NewGuid().ToString("N"));
        Directory.CreateDirectory(dir);
        try
        {
            var devices = new DeviceStore(Path.Combine(dir, "devices.json"));
            const string adminToken = "test-admin-token";
            await using var server = new GatewayServer(
                IPAddress.Loopback, 0, devices,
                () => Array.Empty<CatalogEntry>(), _ => null, _ => null, adminToken);
            server.StartSession = req => { received = req; return "host12345678"; };
            await server.StartAsync();

            var gw = new GatewayRecord(Environment.ProcessId, 0, server.Port, "", adminToken);
            var req = new StartRequest("Agy", Home, "Continue work", "Pick up from step 3", Chat: true);
            var (ok, hostId, via, err) = SessionStartCli.Dispatch(req, () => gw, SessionStartCli.PostToGateway, _ => throw new InvalidOperationException("should not fall back"));
            Assert.True(ok, err);
            Assert.Equal(("host12345678", "gateway"), (hostId, via));
            Assert.Equal(req, received);

            var fallback = SessionStartCli.Dispatch(req, () => null, SessionStartCli.PostToGateway, _ => (true, "direct999999", null));
            Assert.Equal((true, "direct999999", "direct", (string?)null), fallback);
        }
        finally
        {
            try { Directory.Delete(dir, true); } catch { }
        }
    }

    [Fact]
    public async Task Posts_through_the_desktop_listener_when_phones_are_off()
    {
        StartRequest? received = null;
        string dir = Path.Combine(Path.GetTempPath(), "sd-cli-test-" + Guid.NewGuid().ToString("N"));
        Directory.CreateDirectory(dir);
        try
        {
            var devices = new DeviceStore(Path.Combine(dir, "devices.json"));
            const string adminToken = "test-admin-token";
            await using var server = new GatewayServer(
                IPAddress.Loopback, -1, devices,
                () => Array.Empty<CatalogEntry>(), _ => null, _ => null, adminToken, desktopPort: 0);
            server.StartSession = req => { received = req; return "host87654321"; };
            await server.StartAsync();
            Assert.Equal(0, server.Port);

            var gw = new GatewayRecord(Environment.ProcessId, 0, server.Port, "", adminToken, server.DesktopPort);
            var req = new StartRequest("Claude", Home, "Loopback only");
            var (ok, hostId, via, err) = SessionStartCli.Dispatch(req, () => gw, SessionStartCli.PostToGateway, _ => throw new InvalidOperationException("should not fall back"));
            Assert.True(ok, err);
            Assert.Equal(("host87654321", "gateway"), (hostId, via));
            Assert.Equal(req, received);

            var wrongToken = SessionStartCli.PostToGateway(gw with { AdminToken = "nope" }, req);
            Assert.Equal((true, false), (wrongToken.Reachable, wrongToken.Ok));
        }
        finally
        {
            try { Directory.Delete(dir, true); } catch { }
        }
    }
}
