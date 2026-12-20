using System.Text.Json;
using System.Text.Json.Nodes;

namespace SessionDeck.Daemon;

/// <summary>
/// One deck session as the loopback desktop client sees it: every <see cref="CatalogEntry"/> field plus
/// what a desktop needs to attach and draw the row. Carries the host's port and token, so it is served
/// only on the loopback admin listener, never to a phone.
/// </summary>
internal sealed record DesktopSessionEntry
{
    public string HostId { get; init; } = "";
    public string SessionId { get; init; } = "";
    public string Provider { get; init; } = "";
    public string Name { get; init; } = "";
    public string ModelChip { get; init; } = "";
    public string Effort { get; init; } = "";
    public string State { get; init; } = "";
    public long StateSinceMs { get; init; }
    public int Subagents { get; init; }
    public string Group { get; init; } = "";
    public int GroupOrder { get; init; }
    public int SortPriority { get; init; }
    public string Cwd { get; init; } = "";
    public bool HostExited { get; init; }
    public bool MobileReady { get; init; }
    public long ReadAtMs { get; init; }
    public string Kind { get; init; } = "";
    public bool ChatReady { get; init; }

    public int Port { get; init; }
    public string Token { get; init; } = "";
    public int Protocol { get; init; }
    public int ChatRevision { get; init; }
    public int Pid { get; init; }
    public string Version { get; init; } = "";
    public string RawStatus { get; init; } = "";
    public int ContextPct { get; init; }
    public long ContextTokens { get; init; }
    public long ContextWindow { get; init; }
    public string LastTool { get; init; } = "";
    public bool ApiError { get; init; }
    public string ErrorText { get; init; } = "";
    public int SubagentsTotal { get; init; }
    public int BackgroundTasks { get; init; }
    public int BackgroundWork { get; init; }
    public int BackgroundShells { get; init; }
    public bool IsBackgroundAgent { get; init; }
    public bool IsUnread { get; init; }
    public bool UpdatePending { get; init; }
    public string InstalledVersion { get; init; } = "";
    public bool HostBehind { get; init; }
    public bool EnvBehind { get; init; }
    public bool CanRestart { get; init; }
    public string Profile { get; init; } = "";
    public string TranscriptPath { get; init; } = "";
    public string Title { get; init; } = "";
    public string RowTooltip { get; init; } = "";
    public string StateTooltip { get; init; } = "";
    public string ModelTooltip { get; init; } = "";
    public string SubagentTooltip { get; init; } = "";
    public int HostPid { get; init; }
    public int ChildPid { get; init; }
    public long StateUpdatedAtMs { get; init; }
}

/// <summary>A live CLI session no deck host runs (another terminal, a background agent): offered for Adopt, never a row.</summary>
internal sealed record ExternalSessionEntry(
    string SessionId,
    string Provider,
    int Pid,
    string Name,
    string Cwd,
    string State,
    string ModelChip,
    string Kind,
    string TranscriptPath);

/// <summary><see cref="ExternalCount"/> leaves out background agents, as the window's "N elsewhere" does: they have no terminal to adopt.</summary>
internal sealed record DesktopSessionsPayload(
    List<DesktopSessionEntry> Sessions,
    List<ExternalSessionEntry> External,
    int ExternalCount)
{
    public static DesktopSessionsPayload Empty { get; } = new(new(), new(), 0);
}

internal static class DesktopJson
{
    public static readonly JsonSerializerOptions Options = new(JsonSerializerDefaults.Web);

    public static string ToJson<T>(T value) => JsonSerializer.Serialize(value, Options);
}

/// <summary>
/// A partial settings update from the desktop (<c>PATCH /desktop/settings</c>). Keys match case-insensitively
/// at every level, objects merge into what is there (so <c>{"gateway":{"port":1}}</c> keeps the relay), and
/// anything else replaces the value whole. Keys outside <see cref="Supported"/> are ignored: read marks,
/// groups and the deck layout each have their own route.
/// </summary>
internal static class DesktopSettingsPatch
{
    internal static readonly string[] Supported =
    {
        nameof(Settings.Theme), nameof(Settings.AlwaysOnTop), nameof(Settings.WindowWidth), nameof(Settings.WindowHeight),
        nameof(Settings.WindowLeft), nameof(Settings.WindowTop), nameof(Settings.WindowMaximized), nameof(Settings.Zoom),
        nameof(Settings.ShowInTaskbar), nameof(Settings.TerminalFont), nameof(Settings.TerminalFontSize), nameof(Settings.TerminalScheme),
        nameof(Settings.AutoRestartOnUpdate), nameof(Settings.RowOrder), nameof(Settings.ResumeFlags), nameof(Settings.CodexFlags),
        nameof(Settings.RunOnLogin), nameof(Settings.ColumnVisible), nameof(Settings.ColumnOrder), nameof(Settings.ColumnWidth),
        nameof(Settings.PrRepoRoots), nameof(Settings.RecentFolders), nameof(Settings.PrPaneIntroduced), nameof(Settings.PrExpandedSeries),
        nameof(Settings.PrCollapsedSections), nameof(Settings.Gateway), nameof(Settings.SidebarWidth), nameof(Settings.ChatZoom),
        nameof(Settings.ChatColumnWidth),
    };

    static readonly HashSet<string> NullableFields = new(StringComparer.Ordinal) { nameof(Settings.WindowLeft), nameof(Settings.WindowTop), nameof(Settings.ChatColumnWidth) };

    /// <summary>Merged objects: everything else (including the column dictionaries) is replaced whole, so a key can be dropped.</summary>
    static readonly HashSet<string> Merged = new(StringComparer.Ordinal) { nameof(Settings.Gateway) };

    /// <exception cref="ArgumentException">The patch is not an object, sets a non-nullable field to null, or has a value of the wrong type.</exception>
    public static (Settings Updated, bool GatewayChanged) Apply(Settings current, JsonElement patch)
    {
        if (patch.ValueKind != JsonValueKind.Object) throw new ArgumentException("A settings patch must be a JSON object.");
        var root = JsonSerializer.SerializeToNode(current)!.AsObject();
        foreach (var prop in patch.EnumerateObject())
        {
            string? name = Supported.FirstOrDefault(n => string.Equals(n, prop.Name, StringComparison.OrdinalIgnoreCase));
            if (name == null) continue;
            var value = JsonNode.Parse(prop.Value.GetRawText());
            if (value == null)
            {
                if (!NullableFields.Contains(name)) throw new ArgumentException($"{prop.Name} cannot be null.");
                root[name] = null;
                continue;
            }
            if (Merged.Contains(name) && value is JsonObject incoming && root[name] is JsonObject existing) MergeInto(existing, incoming, prop.Name);
            else root[name] = value;
        }

        Settings updated;
        try { updated = root.Deserialize<Settings>() ?? throw new ArgumentException("The settings patch produced no settings."); }
        catch (JsonException ex) { throw new ArgumentException("The settings patch has a value of the wrong type: " + ex.Message, ex); }
        catch (InvalidOperationException ex) { throw new ArgumentException("The settings patch could not be applied: " + ex.Message, ex); }

        bool gatewayChanged = JsonSerializer.Serialize(current.Gateway) != JsonSerializer.Serialize(updated.Gateway);
        return (updated, gatewayChanged);
    }

    static void MergeInto(JsonObject target, JsonObject patch, string path)
    {
        foreach (var (key, value) in patch)
        {
            string name = target.Select(kv => kv.Key).FirstOrDefault(k => string.Equals(k, key, StringComparison.OrdinalIgnoreCase)) ?? key;
            if (value == null) throw new ArgumentException($"{path}.{key} cannot be null.");
            if (value is JsonObject inner && target[name] is JsonObject there) MergeInto(there, inner, path + "." + key);
            else target[name] = value.DeepClone();
        }
    }
}
