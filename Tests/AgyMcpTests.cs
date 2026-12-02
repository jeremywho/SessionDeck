using System.IO;
using System.Text.Json;
using SessionDeck;
using SessionDeck.Host;
using Xunit;

namespace SessionDeck.Tests;

public sealed class AgyMcpTests : IDisposable
{
    readonly string _dir = Path.Combine(Path.GetTempPath(), "sd-agymcp-" + Guid.NewGuid().ToString("N")[..8]);
    readonly AgyMcpPaths _paths;

    public AgyMcpTests()
    {
        Directory.CreateDirectory(_dir);
        _paths = new AgyMcpPaths(
            GlobalConfig: Path.Combine(_dir, "gemini", "config", "mcp_config.json"),
            GlobalPluginsDir: Path.Combine(_dir, "gemini", "config", "plugins"),
            AppDataDir: Path.Combine(_dir, "gemini", "antigravity-cli"));
    }

    public void Dispose() { try { Directory.Delete(_dir, true); } catch { } }

    static void WriteFile(string path, string content)
    {
        Directory.CreateDirectory(Path.GetDirectoryName(path)!);
        File.WriteAllText(path, content);
    }

    [Fact]
    public async Task Reads_global_workspace_and_plugin_servers_with_secret_redaction_and_cached_tools()
    {
        string repo = Path.Combine(_dir, "repo");
        string sub = Path.Combine(repo, "src", "app");
        Directory.CreateDirectory(Path.Combine(repo, ".git"));
        Directory.CreateDirectory(sub);

        WriteFile(_paths.GlobalConfig, JsonSerializer.Serialize(new
        {
            mcpServers = new Dictionary<string, object>
            {
                ["suno"] = new { serverUrl = "https://api.suno.com/mcp", timeoutSeconds = 300 },
                ["shared"] = new { serverUrl = "https://global.example.com/mcp", headers = new { Authorization = "Bearer TOP_SECRET_TOKEN" } },
                ["localfs"] = new { command = "npx", args = new[] { "-y", "@mcp/fs" }, env = new { API_KEY = "SUPER_SECRET_ENV" } },
            },
        }));

        WriteFile(Path.Combine(repo, ".agents", "mcp_config.json"), JsonSerializer.Serialize(new
        {
            mcpServers = new Dictionary<string, object>
            {
                ["shared"] = new { serverUrl = "https://workspace.example.com/mcp" },
            },
        }));

        WriteFile(Path.Combine(_paths.GlobalPluginsDir, "demo-plugin", "mcp_config.json"), JsonSerializer.Serialize(new
        {
            mcpServers = new Dictionary<string, object>
            {
                ["plugsrv"] = new { command = "plugbin", disabled = true },
            },
        }));

        WriteFile(Path.Combine(_paths.AppDataDir, "mcp", "suno", "audio-create.json"),
            JsonSerializer.Serialize(new { name = "audio-create", description = "Create audio\n\nLonger detail." }));
        WriteFile(Path.Combine(_paths.AppDataDir, "mcp", "orphan_srv", "foo.json"),
            JsonSerializer.Serialize(new { name = "foo", description = "Old cached tool" }));

        Task<McpProbeResult> Probe(string url, CancellationToken _) => Task.FromResult(url switch
        {
            "https://api.suno.com/mcp" => new McpProbeResult(401, true, ""),
            "https://workspace.example.com/mcp" => new McpProbeResult(200, false, ""),
            _ => new McpProbeResult(500, false, ""),
        });

        string json = await AgyMcp.ReadSnapshotAsync(_paths, sub, probeRemote: true, probe: Probe, commandExists: (cmd, _) => cmd == "npx");

        Assert.DoesNotContain("TOP_SECRET_TOKEN", json);
        Assert.DoesNotContain("SUPER_SECRET_ENV", json);

        using var doc = JsonDocument.Parse(json);
        var root = doc.RootElement;
        Assert.Equal(Path.Combine(repo, ".agents", "mcp_config.json"), root.GetProperty("workspaceConfigPath").GetString());
        Assert.True(root.GetProperty("hasWorkspaceConfig").GetBoolean());

        var servers = root.GetProperty("servers").EnumerateArray().ToList();
        Assert.Equal(5, servers.Count);

        var wsShared = servers.Single(s => s.GetProperty("name").GetString() == "shared" && s.GetProperty("scope").GetString() == "workspace");
        Assert.False(wsShared.GetProperty("shadowed").GetBoolean());
        Assert.Equal("reachable", wsShared.GetProperty("status").GetString());

        var globalShared = servers.Single(s => s.GetProperty("name").GetString() == "shared" && s.GetProperty("scope").GetString() == "global");
        Assert.True(globalShared.GetProperty("shadowed").GetBoolean());
        Assert.Equal("shadowed", globalShared.GetProperty("status").GetString());
        Assert.Equal(new[] { "Authorization" }, globalShared.GetProperty("headerKeys").EnumerateArray().Select(x => x.GetString()).ToArray());

        var suno = servers.Single(s => s.GetProperty("name").GetString() == "suno");
        Assert.Equal("needs_auth", suno.GetProperty("status").GetString());
        Assert.True(suno.GetProperty("needsAuth").GetBoolean());
        Assert.Equal("audio-create", suno.GetProperty("tools")[0].GetProperty("name").GetString());
        Assert.Equal("Create audio", suno.GetProperty("tools")[0].GetProperty("summary").GetString());

        var localfs = servers.Single(s => s.GetProperty("name").GetString() == "localfs");
        Assert.Equal("configured", localfs.GetProperty("status").GetString());
        Assert.Equal(new[] { "API_KEY" }, localfs.GetProperty("envKeys").EnumerateArray().Select(x => x.GetString()).ToArray());

        var plug = servers.Single(s => s.GetProperty("name").GetString() == "plugsrv");
        Assert.Equal("plugin", plug.GetProperty("scope").GetString());
        Assert.Equal("demo-plugin", plug.GetProperty("plugin").GetString());
        Assert.False(plug.GetProperty("editable").GetBoolean());
        Assert.Equal("disabled", plug.GetProperty("status").GetString());

        Assert.Equal(new[] { "orphan_srv" }, root.GetProperty("orphanedCaches").EnumerateArray().Select(x => x.GetString()).ToArray());
    }

    [Fact]
    public async Task OAuth_token_presence_turns_401_probe_into_authenticated()
    {
        WriteFile(_paths.GlobalConfig, JsonSerializer.Serialize(new
        {
            mcpServers = new Dictionary<string, object>
            {
                ["suno"] = new { serverUrl = "https://api.suno.com/mcp" },
            },
        }));
        WriteFile(Path.Combine(_paths.AppDataDir, "mcp_oauth_tokens.json"), JsonSerializer.Serialize(new Dictionary<string, object>
        {
            ["https://api.suno.com/mcp/"] = new { accessToken = "DO_NOT_LEAK_OAUTH" },
        }));

        string json = await AgyMcp.ReadSnapshotAsync(_paths, null, probeRemote: true,
            probe: (_, _) => Task.FromResult(new McpProbeResult(401, true, "")));

        Assert.DoesNotContain("DO_NOT_LEAK_OAUTH", json);
        using var doc = JsonDocument.Parse(json);
        var suno = doc.RootElement.GetProperty("servers")[0];
        Assert.True(suno.GetProperty("hasOAuthToken").GetBoolean());
        Assert.False(suno.GetProperty("needsAuth").GetBoolean());
        Assert.Equal("authenticated", suno.GetProperty("status").GetString());
    }

    [Fact]
    public async Task Mutations_preserve_unrelated_fields_toggle_tools_and_leave_no_bak_in_workspace()
    {
        string repo = Path.Combine(_dir, "ws");
        Directory.CreateDirectory(Path.Combine(repo, ".git"));

        // Add a global HTTP server.
        var addGlobal = AgyMcp.Mutate(_paths, repo, JsonSerializer.Serialize(new
        {
            action = "add",
            name = "suno",
            scope = "global",
            transport = "http",
            url = "https://api.suno.com/mcp",
            timeoutSeconds = 300,
        }));
        Assert.True(addGlobal.Ok, addGlobal.Error);

        // Add an extra custom header manually to verify toggle preserves unknown properties.
        WriteFile(_paths.GlobalConfig, JsonSerializer.Serialize(new
        {
            mcpServers = new Dictionary<string, object>
            {
                ["suno"] = new
                {
                    serverUrl = "https://api.suno.com/mcp",
                    timeoutSeconds = 300,
                    headers = new { X_Custom = "keep-me" },
                },
            },
        }));

        Assert.True(AgyMcp.Mutate(_paths, repo, JsonSerializer.Serialize(new { action = "toggle", name = "suno", disabled = true })).Ok);
        string afterDisable = File.ReadAllText(_paths.GlobalConfig);
        Assert.Contains("keep-me", afterDisable);
        Assert.Contains("\"disabled\": true", afterDisable);

        Assert.True(AgyMcp.Mutate(_paths, repo, JsonSerializer.Serialize(new { action = "toggle", name = "suno", disabled = false })).Ok);
        Assert.DoesNotContain("\"disabled\"", File.ReadAllText(_paths.GlobalConfig));

        // Toggle per-tool disabled and eager settings.
        WriteFile(Path.Combine(_paths.AppDataDir, "mcp", "suno", "song.json"),
            JsonSerializer.Serialize(new { name = "song", description = "Make a song" }));
        Assert.True(AgyMcp.Mutate(_paths, repo, JsonSerializer.Serialize(new { action = "toggleEager", name = "suno", tool = "song", eager = true })).Ok);
        Assert.True(AgyMcp.Mutate(_paths, repo, JsonSerializer.Serialize(new { action = "toggleTool", name = "suno", tool = "song", enabled = false })).Ok);

        string snap = await AgyMcp.ReadSnapshotAsync(_paths, repo, probeRemote: false);
        using (var doc = JsonDocument.Parse(snap))
        {
            var tool = doc.RootElement.GetProperty("servers")[0].GetProperty("tools")[0];
            Assert.True(tool.GetProperty("eager").GetBoolean());
            Assert.True(tool.GetProperty("disabled").GetBoolean());
        }

        // Workspace stdio add leaves no .bak file in .agents/.
        var addWs = AgyMcp.Mutate(_paths, repo, JsonSerializer.Serialize(new
        {
            action = "add",
            name = "local",
            scope = "workspace",
            transport = "stdio",
            command = "node",
            args = new[] { "server.js" },
        }));
        Assert.True(addWs.Ok, addWs.Error);
        Assert.True(AgyMcp.Mutate(_paths, repo, JsonSerializer.Serialize(new { action = "toggle", name = "local", scope = "workspace", disabled = true })).Ok);
        Assert.Empty(Directory.GetFiles(Path.Combine(repo, ".agents"), "*.bak"));

        // Plugin scope is rejected; remove works cleanly.
        Assert.False(AgyMcp.Mutate(_paths, repo, JsonSerializer.Serialize(new { action = "remove", name = "suno", scope = "plugin" })).Ok);
        Assert.True(AgyMcp.Mutate(_paths, repo, JsonSerializer.Serialize(new { action = "remove", name = "suno", scope = "global" })).Ok);
        Assert.False(AgyMcp.Mutate(_paths, repo, JsonSerializer.Serialize(new { action = "remove", name = "suno", scope = "global" })).Ok);
    }

    [Fact]
    public async Task Desktop_mcp_route_handles_get_post_and_rejects_non_agy_hosts()
    {
        string repo = Path.Combine(_dir, "desk");
        Directory.CreateDirectory(repo);
        var hosts = new Dictionary<string, HostRecord>
        {
            ["agy1"] = new() { Id = "agy1", Provider = "Agy", Cwd = repo, Kind = ChatStream.Kind },
            ["cl1"] = new() { Id = "cl1", Provider = "Claude", Cwd = repo, Kind = ChatStream.Kind },
        };
        HostRecord? Lookup(string id) => hosts.GetValueOrDefault(id);

        var (stMissing, _) = await DeckBrowser.HandleMcpRouteAsync(_paths, Lookup, new Uri("https://sessiondeck.local/api/mcp?host=nope"), "GET", null);
        Assert.Equal(404, stMissing);

        var (stClaude, _) = await DeckBrowser.HandleMcpRouteAsync(_paths, Lookup, new Uri("https://sessiondeck.local/api/mcp?host=cl1"), "GET", null);
        Assert.Equal(404, stClaude);

        var (stBad, _) = await DeckBrowser.HandleMcpRouteAsync(_paths, Lookup, new Uri("https://sessiondeck.local/api/mcp?host=agy1&probe=0"), "POST", "{\"action\":\"add\",\"name\":\"bad name!\"}");
        Assert.Equal(400, stBad);

        var (stAdd, addBody) = await DeckBrowser.HandleMcpRouteAsync(_paths, Lookup, new Uri("https://sessiondeck.local/api/mcp?host=agy1&probe=0"), "POST",
            JsonSerializer.Serialize(new { action = "add", name = "demo", scope = "global", transport = "http", url = "https://example.com/mcp" }));
        Assert.Equal(200, stAdd);
        Assert.Contains("https://example.com/mcp", addBody);

        var (stGet, getBody) = await DeckBrowser.HandleMcpRouteAsync(_paths, Lookup, new Uri("https://sessiondeck.local/api/mcp?host=agy1&probe=0"), "GET", null);
        Assert.Equal(200, stGet);
        Assert.Contains("\"demo\"", getBody);
    }
}
