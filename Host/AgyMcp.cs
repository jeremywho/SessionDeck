using System.IO;
using System.Net.Http;
using System.Text;
using System.Text.Json;
using System.Text.Json.Nodes;
using System.Text.RegularExpressions;

namespace SessionDeck.Host;

internal sealed record AgyMcpPaths(string GlobalConfig, string GlobalPluginsDir, string AppDataDir);

internal sealed record McpProbeResult(int? StatusCode, bool HasWwwAuth, string Error);

internal static class AgyMcp
{
    static readonly JsonSerializerOptions WireJson = new(JsonSerializerDefaults.Web);
    static readonly JsonSerializerOptions ConfigWriteJson = new() { WriteIndented = true };
    static readonly Regex SafeName = new(@"^[A-Za-z0-9._-]{1,64}$", RegexOptions.Compiled | RegexOptions.CultureInvariant);
    static readonly string[] WorkspaceAgentDirs = { ".agents", ".agent", "_agents", "_agent" };
    const long MaxToolSchemaBytes = 512 * 1024;
    const string ProbePayload = "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2025-03-26\",\"capabilities\":{},\"clientInfo\":{\"name\":\"session-deck\",\"version\":\"1\"}}}";

    static readonly HttpClient SharedProbeClient = new(new HttpClientHandler { AllowAutoRedirect = false })
    {
        Timeout = TimeSpan.FromSeconds(4),
    };

    public static AgyMcpPaths DefaultPaths()
    {
        string home = Environment.GetFolderPath(Environment.SpecialFolder.UserProfile);
        string gemini = Environment.GetEnvironmentVariable("SD_AGY_GEMINI_DIR") is { Length: > 0 } g
            ? g
            : Path.Combine(home, ".gemini");
        return new AgyMcpPaths(
            GlobalConfig: Path.Combine(gemini, "config", "mcp_config.json"),
            GlobalPluginsDir: Path.Combine(gemini, "config", "plugins"),
            AppDataDir: Path.Combine(gemini, "antigravity-cli"));
    }

    internal static (string? ExistingPath, string TargetPath, string WorkspaceRoot) FindWorkspaceConfig(string? cwd)
    {
        if (string.IsNullOrWhiteSpace(cwd)) return (null, "", "");
        string current;
        try { current = Path.GetFullPath(cwd.Trim()); }
        catch (Exception e) when (e is ArgumentException or NotSupportedException or PathTooLongException) { return (null, "", ""); }
        if (!Directory.Exists(current)) return (null, "", "");

        var chain = new List<string>();
        string? dir = current;
        string root = current;
        while (!string.IsNullOrEmpty(dir))
        {
            chain.Add(dir);
            if (Directory.Exists(Path.Combine(dir, ".git")) || File.Exists(Path.Combine(dir, ".git")))
            {
                root = dir;
                break;
            }
            string? parent = Path.GetDirectoryName(dir);
            if (string.IsNullOrEmpty(parent) || string.Equals(parent, dir, StringComparison.OrdinalIgnoreCase)) break;
            dir = parent;
        }
        // Only walk up when inside a git repository; otherwise scope to cwd alone.
        if (chain.Count > 1 && !Directory.Exists(Path.Combine(root, ".git")) && !File.Exists(Path.Combine(root, ".git")))
        {
            chain.Clear();
            chain.Add(current);
            root = current;
        }

        string? existing = null;
        foreach (string candidateDir in chain)
        {
            foreach (string agentDir in WorkspaceAgentDirs)
            {
                string file = Path.Combine(candidateDir, agentDir, "mcp_config.json");
                if (File.Exists(file))
                {
                    existing = file;
                    break;
                }
            }
            if (existing != null) break;
        }

        string target = existing ?? Path.Combine(root, ".agents", "mcp_config.json");
        return (existing, target, root);
    }

    sealed class ConfiguredServer
    {
        public required string Name;
        public required string Scope;
        public string PluginName = "";
        public required string ConfigPath;
        public required bool Editable;
        public required string Transport;
        public string Url = "";
        public string Command = "";
        public List<string> Args = new();
        public bool Disabled;
        public int? TimeoutSeconds;
        public string AuthProviderType = "";
        public List<string> HeaderKeys = new();
        public List<string> EnvKeys = new();
        public bool HasManualOAuth;
        public List<string> EnabledTools = new();
        public List<string> DisabledTools = new();
        public Dictionary<string, (bool Eager, string Background)> ToolSettings = new(StringComparer.Ordinal);
        public bool Shadowed;
    }

    public static async Task<string> ReadSnapshotAsync(
        AgyMcpPaths paths,
        string? cwd,
        bool probeRemote = true,
        Func<string, CancellationToken, Task<McpProbeResult>>? probe = null,
        Func<string, string?, bool>? commandExists = null,
        CancellationToken ct = default)
    {
        var (wsExisting, wsTarget, wsRoot) = FindWorkspaceConfig(cwd);
        var entries = new List<ConfiguredServer>();

        if (wsExisting != null)
            entries.AddRange(ReadConfigFile(wsExisting, "workspace", "", editable: true));
        if (File.Exists(paths.GlobalConfig))
            entries.AddRange(ReadConfigFile(paths.GlobalConfig, "global", "", editable: true));

        // Plugins: workspace plugins first, then global plugins.
        if (wsRoot.Length > 0)
        {
            foreach (string agentDir in WorkspaceAgentDirs)
                entries.AddRange(ReadPluginConfigs(Path.Combine(wsRoot, agentDir, "plugins")));
        }
        entries.AddRange(ReadPluginConfigs(paths.GlobalPluginsDir));

        var seenNames = new HashSet<string>(StringComparer.OrdinalIgnoreCase);
        foreach (var s in entries)
        {
            if (!seenNames.Add(s.Name)) s.Shadowed = true;
        }

        var tokenKeys = ReadOAuthTokenKeys(paths.AppDataDir);
        var probeImpl = probe ?? ProbeHttpAsync;
        var cmdCheck = commandExists ?? CommandExists;

        var probeTasks = new Dictionary<ConfiguredServer, Task<McpProbeResult>>();
        if (probeRemote)
        {
            foreach (var s in entries)
            {
                if (!s.Disabled && !s.Shadowed && s.Transport == "http" && IsHttpUrl(s.Url))
                    probeTasks[s] = SafeProbeAsync(probeImpl, s.Url, ct);
            }
            if (probeTasks.Count > 0)
                await Task.WhenAll(probeTasks.Values).ConfigureAwait(false);
        }

        var serverDtos = new List<object>(entries.Count);
        foreach (var s in entries)
        {
            var (tools, cachedAt) = ReadCachedTools(paths.AppDataDir, s);
            bool hasToken = s.Transport == "http" && HasMatchingToken(tokenKeys, s.Name, s.Url);
            McpProbeResult? probeResult = probeTasks.TryGetValue(s, out var t) ? await t.ConfigureAwait(false) : null;
            var (status, detail, needsAuth) = DeriveStatus(s, hasToken, tools.Count, probeResult, cmdCheck, cwd);
            string target = s.Transport == "http"
                ? s.Url
                : s.Args.Count > 0 ? $"{s.Command} {string.Join(" ", s.Args)}" : s.Command;

            serverDtos.Add(new
            {
                name = s.Name,
                scope = s.Scope,
                plugin = s.PluginName,
                configPath = s.ConfigPath,
                editable = s.Editable,
                shadowed = s.Shadowed,
                transport = s.Transport,
                target,
                url = s.Url,
                command = s.Command,
                args = s.Args,
                disabled = s.Disabled,
                timeoutSeconds = s.TimeoutSeconds,
                authProviderType = s.AuthProviderType,
                hasHeaders = s.HeaderKeys.Count > 0,
                headerKeys = s.HeaderKeys,
                envKeys = s.EnvKeys,
                hasManualOAuth = s.HasManualOAuth,
                hasOAuthToken = hasToken,
                needsAuth,
                status,
                statusDetail = detail,
                tools,
                toolsCachedAt = cachedAt?.ToString("O"),
                enabledTools = s.EnabledTools,
                disabledTools = s.DisabledTools,
            });
        }

        var configuredNames = new HashSet<string>(entries.Select(e => e.Name), StringComparer.OrdinalIgnoreCase);
        var orphaned = ReadOrphanedCaches(paths.AppDataDir, configuredNames);

        return JsonSerializer.Serialize(new
        {
            cwd = cwd ?? "",
            workspaceRoot = wsRoot,
            globalConfigPath = paths.GlobalConfig,
            hasGlobalConfig = File.Exists(paths.GlobalConfig),
            workspaceConfigPath = wsTarget,
            hasWorkspaceConfig = wsExisting != null,
            probed = probeRemote,
            servers = serverDtos,
            orphanedCaches = orphaned,
        }, WireJson);
    }

    public static (bool Ok, string Error, string ChangedPath) Mutate(AgyMcpPaths paths, string? cwd, string bodyJson)
    {
        JsonDocument doc;
        try { doc = JsonDocument.Parse(bodyJson); }
        catch (JsonException) { return (false, "Invalid JSON request body.", ""); }
        using (doc)
        {
            var root = doc.RootElement;
            if (root.ValueKind != JsonValueKind.Object) return (false, "Request body must be a JSON object.", "");
            string action = Str(root, "action").ToLowerInvariant();
            string name = Str(root, "name").Trim();
            string scope = Str(root, "scope").ToLowerInvariant();
            if (scope.Length == 0) scope = "global";

            if (!SafeName.IsMatch(name))
                return (false, "Server name must be 1–64 characters using letters, digits, '.', '_' or '-'.", "");

            if (scope == "plugin")
                return (false, "Plugin MCP servers are read-only here; manage the plugin directly.", "");

            string targetPath;
            if (scope == "workspace")
            {
                var (_, wsTarget, _) = FindWorkspaceConfig(cwd);
                if (wsTarget.Length == 0) return (false, "This session has no accessible workspace folder.", "");
                targetPath = wsTarget;
            }
            else if (scope == "global")
            {
                targetPath = paths.GlobalConfig;
            }
            else
            {
                return (false, $"Unknown scope '{scope}'. Use 'global' or 'workspace'.", "");
            }

            if (action is "toggle" or "remove" or "toggletool" or "toggleeager" && !File.Exists(targetPath))
            {
                // When a bare slash command didn't specify scope, check workspace if missing from global.
                if (!root.TryGetProperty("scope", out _) && scope == "global")
                {
                    var (wsExisting, _, _) = FindWorkspaceConfig(cwd);
                    if (wsExisting != null && HasServerInFile(wsExisting, name)) targetPath = wsExisting;
                }
            }
            else if (action is "toggle" or "remove" or "toggletool" or "toggleeager" && !root.TryGetProperty("scope", out _) && scope == "global")
            {
                if (!HasServerInFile(targetPath, name))
                {
                    var (wsExisting, _, _) = FindWorkspaceConfig(cwd);
                    if (wsExisting != null && HasServerInFile(wsExisting, name)) targetPath = wsExisting;
                }
            }

            var (config, servers, parseErr) = LoadMutableConfig(targetPath);
            if (parseErr != null) return (false, parseErr, "");

            switch (action)
            {
                case "toggle":
                {
                    if (servers[name] is not JsonObject entry)
                        return (false, $"MCP server '{name}' was not found.", "");
                    bool disabled = root.TryGetProperty("disabled", out var d) && d.ValueKind == JsonValueKind.True;
                    if (disabled) entry["disabled"] = true;
                    else entry.Remove("disabled");
                    break;
                }
                case "remove":
                {
                    if (!servers.Remove(name))
                        return (false, $"MCP server '{name}' was not found.", "");
                    break;
                }
                case "add":
                {
                    string transport = Str(root, "transport").ToLowerInvariant();
                    string url = Str(root, "url").Trim();
                    string command = Str(root, "command").Trim();
                    if (transport.Length == 0)
                        transport = url.Length > 0 ? "http" : "stdio";

                    var entry = new JsonObject();
                    if (transport == "http")
                    {
                        if (!IsHttpUrl(url))
                            return (false, "HTTP MCP servers require a valid http:// or https:// URL.", "");
                        entry["serverUrl"] = url;
                    }
                    else if (transport == "stdio")
                    {
                        if (command.Length == 0)
                            return (false, "Stdio MCP servers require a command.", "");
                        entry["command"] = command;
                        var args = new JsonArray();
                        if (root.TryGetProperty("args", out var argsEl) && argsEl.ValueKind == JsonValueKind.Array)
                        {
                            foreach (var a in argsEl.EnumerateArray())
                                if (a.ValueKind == JsonValueKind.String) args.Add(a.GetString() ?? "");
                        }
                        if (args.Count > 0) entry["args"] = args;
                    }
                    else
                    {
                        return (false, "Transport must be 'http' or 'stdio'.", "");
                    }

                    if (root.TryGetProperty("timeoutSeconds", out var ts) && ts.ValueKind == JsonValueKind.Number && ts.TryGetInt32(out int secs) && secs != 0)
                        entry["timeoutSeconds"] = secs;

                    if (root.TryGetProperty("headers", out var hdr) && hdr.ValueKind == JsonValueKind.Object)
                    {
                        var ho = new JsonObject();
                        foreach (var prop in hdr.EnumerateObject())
                            if (prop.Value.ValueKind == JsonValueKind.String && prop.Name.Trim().Length > 0)
                                ho[prop.Name.Trim()] = prop.Value.GetString() ?? "";
                        if (ho.Count > 0) entry["headers"] = ho;
                    }
                    if (root.TryGetProperty("env", out var envEl) && envEl.ValueKind == JsonValueKind.Object)
                    {
                        var eo = new JsonObject();
                        foreach (var prop in envEl.EnumerateObject())
                            if (prop.Value.ValueKind == JsonValueKind.String && prop.Name.Trim().Length > 0)
                                eo[prop.Name.Trim()] = prop.Value.GetString() ?? "";
                        if (eo.Count > 0) entry["env"] = eo;
                    }

                    servers[name] = entry;
                    break;
                }
                case "toggletool":
                {
                    if (servers[name] is not JsonObject entry)
                        return (false, $"MCP server '{name}' was not found.", "");
                    string tool = Str(root, "tool").Trim();
                    if (tool.Length == 0) return (false, "Tool name is required.", "");
                    bool enabled = root.TryGetProperty("enabled", out var en) && en.ValueKind == JsonValueKind.True;

                    var disabledList = ReadStringArray(entry["disabledTools"]);
                    var enabledList = ReadStringArray(entry["enabledTools"]);
                    if (enabled)
                    {
                        disabledList.RemoveAll(x => string.Equals(x, tool, StringComparison.Ordinal));
                        if (enabledList.Count > 0 && !enabledList.Contains(tool, StringComparer.Ordinal))
                            enabledList.Add(tool);
                    }
                    else
                    {
                        if (!disabledList.Contains(tool, StringComparer.Ordinal))
                            disabledList.Add(tool);
                    }

                    if (disabledList.Count > 0) entry["disabledTools"] = ToJsonArray(disabledList);
                    else entry.Remove("disabledTools");
                    if (enabledList.Count > 0) entry["enabledTools"] = ToJsonArray(enabledList);
                    break;
                }
                case "toggleeager":
                {
                    if (servers[name] is not JsonObject entry)
                        return (false, $"MCP server '{name}' was not found.", "");
                    string tool = Str(root, "tool").Trim();
                    if (tool.Length == 0) return (false, "Tool name is required.", "");
                    bool eager = root.TryGetProperty("eager", out var eg) && eg.ValueKind == JsonValueKind.True;

                    var toolsObj = entry["tools"] as JsonObject ?? new JsonObject();
                    var toolObj = toolsObj[tool] as JsonObject ?? new JsonObject();
                    if (eager) toolObj["eager"] = true;
                    else toolObj.Remove("eager");

                    if (toolObj.Count > 0) toolsObj[tool] = toolObj;
                    else toolsObj.Remove(tool);

                    if (toolsObj.Count > 0) entry["tools"] = toolsObj;
                    else entry.Remove("tools");
                    break;
                }
                default:
                    return (false, $"Unknown MCP action '{action}'.", "");
            }

            try
            {
                WriteConfigAtomic(targetPath, config.ToJsonString(ConfigWriteJson) + "\r\n");
                return (true, "", targetPath);
            }
            catch (Exception ex)
            {
                return (false, $"Could not save {Path.GetFileName(targetPath)}: {ex.Message}", "");
            }
        }
    }

    static bool HasServerInFile(string path, string name)
    {
        if (!File.Exists(path)) return false;
        return ReadConfigFile(path, "global", "", editable: true).Any(s => string.Equals(s.Name, name, StringComparison.Ordinal));
    }

    static (JsonObject Config, JsonObject Servers, string? Error) LoadMutableConfig(string path)
    {
        if (!File.Exists(path))
        {
            var fresh = new JsonObject();
            var servers = new JsonObject();
            fresh["mcpServers"] = servers;
            return (fresh, servers, null);
        }
        try
        {
            string raw = File.ReadAllText(path, Encoding.UTF8);
            if (string.IsNullOrWhiteSpace(raw))
            {
                var fresh = new JsonObject();
                var servers = new JsonObject();
                fresh["mcpServers"] = servers;
                return (fresh, servers, null);
            }
            var node = JsonNode.Parse(raw);
            if (node is not JsonObject obj)
                return (new JsonObject(), new JsonObject(), $"{Path.GetFileName(path)} does not contain a JSON object.");
            if (obj["mcpServers"] is not JsonObject serversObj)
            {
                serversObj = new JsonObject();
                obj["mcpServers"] = serversObj;
            }
            return (obj, serversObj, null);
        }
        catch (Exception ex)
        {
            return (new JsonObject(), new JsonObject(), $"Could not read {Path.GetFileName(path)}: {ex.Message}");
        }
    }

    // Avoid AtomicFile.Write's .bak sidecar so workspace .agents/mcp_config.json edits don't dirty git status.
    static void WriteConfigAtomic(string path, string content)
    {
        string full = Path.GetFullPath(path);
        Directory.CreateDirectory(Path.GetDirectoryName(full)!);
        string tmp = $"{full}.tmp.{Guid.NewGuid():N}";
        try
        {
            using (var fs = new FileStream(tmp, FileMode.CreateNew, FileAccess.Write, FileShare.None))
            {
                var bytes = Encoding.UTF8.GetBytes(content);
                fs.Write(bytes, 0, bytes.Length);
                fs.Flush(flushToDisk: true);
            }
            File.Move(tmp, full, overwrite: true);
        }
        catch
        {
            try { if (File.Exists(tmp)) File.Delete(tmp); } catch { }
            throw;
        }
    }

    static List<ConfiguredServer> ReadPluginConfigs(string pluginsDir)
    {
        var list = new List<ConfiguredServer>();
        if (!Directory.Exists(pluginsDir)) return list;
        try
        {
            foreach (string dir in Directory.GetDirectories(pluginsDir))
            {
                string file = Path.Combine(dir, "mcp_config.json");
                if (File.Exists(file))
                    list.AddRange(ReadConfigFile(file, "plugin", Path.GetFileName(dir), editable: false));
            }
        }
        catch (Exception e) when (e is IOException or UnauthorizedAccessException) { }
        return list;
    }

    static List<ConfiguredServer> ReadConfigFile(string path, string scope, string pluginName, bool editable)
    {
        var list = new List<ConfiguredServer>();
        try
        {
            string text = File.ReadAllText(path, Encoding.UTF8);
            if (string.IsNullOrWhiteSpace(text)) return list;
            using var doc = JsonDocument.Parse(text);
            if (doc.RootElement.ValueKind != JsonValueKind.Object) return list;
            if (!doc.RootElement.TryGetProperty("mcpServers", out var servers) || servers.ValueKind != JsonValueKind.Object) return list;

            foreach (var prop in servers.EnumerateObject())
            {
                if (prop.Value.ValueKind != JsonValueKind.Object) continue;
                var val = prop.Value;
                string url = Str(val, "serverUrl");
                if (url.Length == 0) url = Str(val, "url");
                string command = Str(val, "command");
                string transport = url.Length > 0 ? "http" : command.Length > 0 ? "stdio" : "unknown";

                var args = new List<string>();
                if (val.TryGetProperty("args", out var argsEl) && argsEl.ValueKind == JsonValueKind.Array)
                    foreach (var a in argsEl.EnumerateArray())
                        if (a.ValueKind == JsonValueKind.String) args.Add(a.GetString() ?? "");

                var headerKeys = ReadObjectKeys(val, "headers");
                var envKeys = ReadObjectKeys(val, "env");
                bool hasManualOAuth = val.TryGetProperty("oauth", out var oauth) && oauth.ValueKind == JsonValueKind.Object && Str(oauth, "clientId").Length > 0;
                int? timeoutSeconds = val.TryGetProperty("timeoutSeconds", out var ts) && ts.ValueKind == JsonValueKind.Number && ts.TryGetInt32(out int t) ? t : null;

                var toolSettings = new Dictionary<string, (bool Eager, string Background)>(StringComparer.Ordinal);
                if (val.TryGetProperty("tools", out var toolsEl) && toolsEl.ValueKind == JsonValueKind.Object)
                {
                    foreach (var tp in toolsEl.EnumerateObject())
                    {
                        if (tp.Value.ValueKind != JsonValueKind.Object) continue;
                        bool eager = tp.Value.TryGetProperty("eager", out var eg) && eg.ValueKind == JsonValueKind.True;
                        string bg = Str(tp.Value, "background");
                        toolSettings[tp.Name] = (eager, bg);
                    }
                }

                list.Add(new ConfiguredServer
                {
                    Name = prop.Name,
                    Scope = scope,
                    PluginName = pluginName,
                    ConfigPath = path,
                    Editable = editable,
                    Transport = transport,
                    Url = url,
                    Command = command,
                    Args = args,
                    Disabled = val.TryGetProperty("disabled", out var dis) && dis.ValueKind == JsonValueKind.True,
                    TimeoutSeconds = timeoutSeconds,
                    AuthProviderType = Str(val, "authProviderType"),
                    HeaderKeys = headerKeys,
                    EnvKeys = envKeys,
                    HasManualOAuth = hasManualOAuth,
                    EnabledTools = ReadStringList(val, "enabledTools"),
                    DisabledTools = ReadStringList(val, "disabledTools"),
                    ToolSettings = toolSettings,
                });
            }
        }
        catch (Exception e) when (e is IOException or UnauthorizedAccessException or JsonException) { }
        return list;
    }

    static (List<object> Tools, DateTime? CachedAt) ReadCachedTools(string appDataDir, ConfiguredServer server)
    {
        var list = new List<object>();
        if (!SafeName.IsMatch(server.Name)) return (list, null);
        string dir = Path.Combine(appDataDir, "mcp", server.Name);
        if (!Directory.Exists(dir)) return (list, null);

        DateTime? newest = null;
        var enabledSet = new HashSet<string>(server.EnabledTools, StringComparer.Ordinal);
        var disabledSet = new HashSet<string>(server.DisabledTools, StringComparer.Ordinal);

        try
        {
            var files = Directory.GetFiles(dir, "*.json");
            Array.Sort(files, StringComparer.OrdinalIgnoreCase);
            foreach (string file in files)
            {
                var info = new FileInfo(file);
                if (!info.Exists || info.Length > MaxToolSchemaBytes) continue;
                DateTime mtime = info.LastWriteTimeUtc;
                if (newest == null || mtime > newest) newest = mtime;

                try
                {
                    using var doc = JsonDocument.Parse(File.ReadAllText(file, Encoding.UTF8));
                    var root = doc.RootElement;
                    if (root.ValueKind != JsonValueKind.Object) continue;
                    string toolName = Str(root, "name");
                    if (toolName.Length == 0) toolName = Path.GetFileNameWithoutExtension(file);
                    string desc = Str(root, "description").Trim();
                    string summary = FirstLine(desc, 160);
                    if (desc.Length > 500) desc = desc[..500] + "…";

                    bool toolDisabled = disabledSet.Contains(toolName) || (enabledSet.Count > 0 && !enabledSet.Contains(toolName));
                    var (eager, bg) = server.ToolSettings.TryGetValue(toolName, out var ts) ? ts : (false, "");

                    list.Add(new
                    {
                        name = toolName,
                        summary,
                        description = desc,
                        disabled = toolDisabled,
                        eager,
                        background = bg,
                    });
                }
                catch (JsonException) { }
            }
        }
        catch (Exception e) when (e is IOException or UnauthorizedAccessException) { }

        return (list, newest);
    }

    static List<string> ReadOrphanedCaches(string appDataDir, HashSet<string> configuredNames)
    {
        var result = new List<string>();
        string mcpDir = Path.Combine(appDataDir, "mcp");
        if (!Directory.Exists(mcpDir)) return result;
        try
        {
            foreach (string dir in Directory.GetDirectories(mcpDir))
            {
                string name = Path.GetFileName(dir);
                if (!configuredNames.Contains(name)) result.Add(name);
            }
            result.Sort(StringComparer.OrdinalIgnoreCase);
        }
        catch (Exception e) when (e is IOException or UnauthorizedAccessException) { }
        return result;
    }

    static HashSet<string> ReadOAuthTokenKeys(string appDataDir)
    {
        var keys = new HashSet<string>(StringComparer.OrdinalIgnoreCase);
        string path = Path.Combine(appDataDir, "mcp_oauth_tokens.json");
        if (!File.Exists(path)) return keys;
        try
        {
            using var doc = JsonDocument.Parse(File.ReadAllText(path, Encoding.UTF8));
            if (doc.RootElement.ValueKind != JsonValueKind.Object) return keys;
            foreach (var prop in doc.RootElement.EnumerateObject())
            {
                if (prop.Value.ValueKind is JsonValueKind.Null or JsonValueKind.Undefined) continue;
                if (prop.Value.ValueKind == JsonValueKind.Object && !prop.Value.EnumerateObject().Any()) continue;
                AddNormalizedKey(keys, prop.Name);
                if (prop.Value.ValueKind == JsonValueKind.Object)
                {
                    foreach (string field in new[] { "serverUrl", "url", "serverName", "resource", "name" })
                    {
                        string v = Str(prop.Value, field);
                        if (v.Length > 0) AddNormalizedKey(keys, v);
                    }
                }
            }
        }
        catch (Exception e) when (e is IOException or UnauthorizedAccessException or JsonException) { }
        return keys;
    }

    static void AddNormalizedKey(HashSet<string> keys, string value)
    {
        string trimmed = value.Trim();
        if (trimmed.Length == 0) return;
        keys.Add(trimmed);
        keys.Add(trimmed.TrimEnd('/'));
    }

    static bool HasMatchingToken(HashSet<string> tokenKeys, string name, string url)
    {
        if (tokenKeys.Count == 0) return false;
        if (tokenKeys.Contains(name)) return true;
        if (url.Length > 0 && (tokenKeys.Contains(url) || tokenKeys.Contains(url.TrimEnd('/')))) return true;
        return false;
    }

    static async Task<McpProbeResult> SafeProbeAsync(Func<string, CancellationToken, Task<McpProbeResult>> probe, string url, CancellationToken ct)
    {
        try { return await probe(url, ct).ConfigureAwait(false); }
        catch (OperationCanceledException) { return new McpProbeResult(null, false, "Timed out"); }
        catch (Exception ex) { return new McpProbeResult(null, false, ex.Message); }
    }

    static async Task<McpProbeResult> ProbeHttpAsync(string url, CancellationToken ct)
    {
        using var req = new HttpRequestMessage(HttpMethod.Post, url)
        {
            Content = new StringContent(ProbePayload, Encoding.UTF8, "application/json"),
        };
        req.Headers.TryAddWithoutValidation("Accept", "application/json, text/event-stream");
        using var resp = await SharedProbeClient.SendAsync(req, HttpCompletionOption.ResponseHeadersRead, ct).ConfigureAwait(false);
        bool hasWwwAuth = resp.Headers.Contains("WWW-Authenticate");
        return new McpProbeResult((int)resp.StatusCode, hasWwwAuth, "");
    }

    static (string Status, string Detail, bool NeedsAuth) DeriveStatus(
        ConfiguredServer s,
        bool hasToken,
        int cachedToolCount,
        McpProbeResult? probe,
        Func<string, string?, bool> commandExists,
        string? cwd)
    {
        if (s.Disabled) return ("disabled", "Disabled in mcp_config.json", false);
        if (s.Shadowed) return ("shadowed", "Overridden by a higher-priority config", false);

        if (s.Transport == "stdio")
        {
            if (!commandExists(s.Command, cwd))
                return ("error", $"Command not found on PATH: {s.Command}", false);
            return ("configured", cachedToolCount > 0 ? $"{cachedToolCount} cached tools" : "Configured (connects on next turn)", false);
        }

        if (s.Transport != "http")
            return ("error", "Missing serverUrl or command", false);

        if (!IsHttpUrl(s.Url))
            return ("error", "Invalid HTTP URL", false);

        if (probe != null)
        {
            if (probe.StatusCode is 401 || (probe.StatusCode == 403 && probe.HasWwwAuth))
            {
                if (s.HeaderKeys.Count > 0)
                    return ("configured", cachedToolCount > 0 ? $"Custom headers · {cachedToolCount} cached tools" : "Configured with custom headers", false);
                if (string.Equals(s.AuthProviderType, "google_credentials", StringComparison.OrdinalIgnoreCase))
                    return ("configured", "Uses Google ADC credentials", false);
                if (hasToken)
                    return ("authenticated", cachedToolCount > 0 ? $"OAuth signed in · {cachedToolCount} cached tools" : "OAuth token stored", false);
                return ("needs_auth", $"OAuth sign-in required (HTTP {probe.StatusCode})", true);
            }
            if (probe.StatusCode is >= 200 and < 300)
                return ("reachable", cachedToolCount > 0 ? $"Reachable · {cachedToolCount} cached tools" : "Endpoint reachable", false);
            if (probe.StatusCode is 400 or 405 or 406 or 415)
                return ("reachable", cachedToolCount > 0 ? $"Online · {cachedToolCount} cached tools" : $"Endpoint online (HTTP {probe.StatusCode})", false);
            if (probe.StatusCode is >= 500)
                return ("unreachable", $"Server error (HTTP {probe.StatusCode})", false);
            if (probe.Error.Length > 0)
                return ("unreachable", probe.Error, false);
        }

        if (hasToken)
            return ("authenticated", cachedToolCount > 0 ? $"OAuth signed in · {cachedToolCount} cached tools" : "OAuth token stored", false);
        if (s.HeaderKeys.Count > 0)
            return ("configured", cachedToolCount > 0 ? $"Custom headers · {cachedToolCount} cached tools" : "Configured with custom headers", false);
        return ("configured", cachedToolCount > 0 ? $"{cachedToolCount} cached tools" : "Configured", false);
    }

    internal static bool CommandExists(string command, string? cwd)
    {
        if (string.IsNullOrWhiteSpace(command)) return false;
        string cmd = command.Trim().Trim('"');
        if (cmd.Length == 0) return false;
        if (Path.IsPathRooted(cmd) || cmd.Contains(Path.DirectorySeparatorChar) || cmd.Contains(Path.AltDirectorySeparatorChar))
        {
            string full = Path.IsPathRooted(cmd) || string.IsNullOrWhiteSpace(cwd) ? cmd : Path.Combine(cwd, cmd);
            return File.Exists(full);
        }
        string[] exts = (Environment.GetEnvironmentVariable("PATHEXT") ?? ".COM;.EXE;.BAT;.CMD")
            .Split(';', StringSplitOptions.RemoveEmptyEntries | StringSplitOptions.TrimEntries);
        bool hasExt = Path.HasExtension(cmd);
        string pathEnv = Environment.GetEnvironmentVariable("PATH") ?? "";
        foreach (string dir in pathEnv.Split(';', StringSplitOptions.RemoveEmptyEntries | StringSplitOptions.TrimEntries))
        {
            string clean = dir.Trim('"');
            if (clean.Length == 0) continue;
            try
            {
                if (hasExt && File.Exists(Path.Combine(clean, cmd))) return true;
                if (!hasExt)
                {
                    if (File.Exists(Path.Combine(clean, cmd))) return true;
                    foreach (string ext in exts)
                        if (File.Exists(Path.Combine(clean, cmd + ext))) return true;
                }
            }
            catch (ArgumentException) { }
        }
        return false;
    }

    static bool IsHttpUrl(string url) =>
        Uri.TryCreate(url, UriKind.Absolute, out var uri) && (uri.Scheme == Uri.UriSchemeHttp || uri.Scheme == Uri.UriSchemeHttps);

    static string Str(JsonElement e, string name) =>
        e.ValueKind == JsonValueKind.Object && e.TryGetProperty(name, out var v) && v.ValueKind == JsonValueKind.String ? v.GetString() ?? "" : "";

    static List<string> ReadObjectKeys(JsonElement e, string name)
    {
        var keys = new List<string>();
        if (e.ValueKind != JsonValueKind.Object || !e.TryGetProperty(name, out var obj) || obj.ValueKind != JsonValueKind.Object) return keys;
        foreach (var p in obj.EnumerateObject()) keys.Add(p.Name);
        keys.Sort(StringComparer.OrdinalIgnoreCase);
        return keys;
    }

    static List<string> ReadStringList(JsonElement e, string name)
    {
        var list = new List<string>();
        if (e.ValueKind != JsonValueKind.Object || !e.TryGetProperty(name, out var arr) || arr.ValueKind != JsonValueKind.Array) return list;
        foreach (var item in arr.EnumerateArray())
            if (item.ValueKind == JsonValueKind.String && item.GetString() is { Length: > 0 } s) list.Add(s);
        return list;
    }

    static List<string> ReadStringArray(JsonNode? node)
    {
        var list = new List<string>();
        if (node is not JsonArray arr) return list;
        foreach (var item in arr)
            if (item?.GetValue<string>() is { Length: > 0 } s) list.Add(s);
        return list;
    }

    static JsonArray ToJsonArray(IEnumerable<string> items)
    {
        var arr = new JsonArray();
        foreach (string item in items) arr.Add(item);
        return arr;
    }

    static string FirstLine(string text, int maxLen)
    {
        if (text.Length == 0) return "";
        int nl = text.IndexOfAny(new[] { '\r', '\n' });
        string line = nl >= 0 ? text[..nl].Trim() : text;
        return line.Length > maxLen ? line[..maxLen] + "…" : line;
    }
}
