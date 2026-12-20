using System.IO;
using System.Text.Json;

namespace SessionDeck;

/// <summary>User preferences persisted to %APPDATA%\SessionDeck\settings.json.</summary>
internal sealed class Settings
{
    public string Theme { get; set; } = "Dark";                       // "Dark" | "Light"
    public bool AlwaysOnTop { get; set; }
    public double WindowWidth { get; set; }
    public double WindowHeight { get; set; }
    public Dictionary<string, bool> ColumnVisible { get; set; } = new();    // column key -> visible
    public Dictionary<string, int> ColumnOrder { get; set; } = new();       // column key -> display index
    public Dictionary<string, double> ColumnWidth { get; set; } = new();    // column key -> pixel width
    public int LayoutVersion { get; set; }                                  // bumped when the window layout changes (resets stale window size)
    public string ResumeFlags { get; set; } = DefaultClaudeFlags;           // "Claude flags": appended to every launched/resumed claude (JSON key kept for compat)
    public string CodexFlags { get; set; } = DefaultCodexFlags;             // appended to every launched/resumed codex — separate because the two CLIs share no flag spelling

    /// <summary>
    /// What a Codex session needs to be usable without babysitting it — Codex's equivalent of the
    /// <c>--dangerously-skip-permissions</c> people put in the Claude box. Applied once (see
    /// <see cref="FlagsVersion"/>); clearing the box afterwards sticks.
    /// </summary>
    public const string DefaultCodexFlags = "--dangerously-bypass-approvals-and-sandbox";
    public const string DefaultClaudeFlags = "--dangerously-skip-permissions";

    /// <summary>Bumped when a flags default is introduced, so it's filled in exactly once on files
    /// written before it existed — and never re-added if you then clear the box on purpose.</summary>
    public int FlagsVersion { get; set; }
    public string DockPosition { get; set; } = "Free";                      // Free | LeftEdge | RightEdge | TopLeft | TopRight | BottomLeft | BottomRight
    public double? WindowLeft { get; set; }
    public double? WindowTop { get; set; }
    public bool WindowMaximized { get; set; }
    public double Zoom { get; set; } = 1.0;                                 // content zoom (Ctrl+wheel), 0.6–2.5
    public double SidebarWidth { get; set; }
    public double ChatZoom { get; set; } = 1.0;
    public double? ChatColumnWidth { get; set; }
    public bool ShowInTaskbar { get; set; } = true;                         // false = tray-only (no taskbar button)
    public string TerminalFont { get; set; } = "CaskaydiaCove NF";          // xterm font family; falls back down the stack in terminal.html
    public double TerminalFontSize { get; set; } = 12;                     // points, like Windows Terminal's font.size
    public int TerminalOpacity { get; set; } = 100;
    public string WindowBackdrop { get; set; } = "None";
    public string TerminalScheme { get; set; } = "Campbell";                // Campbell | One Half Dark | Deck
    public List<string> RecentFolders { get; set; } = new();                // most recent first, capped
    public string LastClaudeModel { get; set; } = "";
    public string LastClaudeEffort { get; set; } = "";
    public string LastCodexModel { get; set; } = "";
    public string LastCodexEffort { get; set; } = "";
    public bool AutoRestartOnUpdate { get; set; } = true;
    public string RowOrder { get; set; } = RowOrderState;                    // State: attention bands, alphabetical inside each | Name: alphabetical, exited last
    public const string RowOrderState = "State";
    public const string RowOrderName = "Name";
    public Dictionary<string, long>? ReadAt { get; set; }                    // session id -> unix ms it was last in view; null until the first launch with the feature seeds it
    public List<SessionGroup> SessionGroups { get; set; } = new();          // named, collapsible sets of sessions in the list; members are session ids
    public DeckLayout Deck { get; set; } = new();                            // the tab columns as last laid out, rebuilt on reattach
    public bool PrPaneIntroduced { get; set; }                               // the pull requests column was added once on first launch; removing it afterwards sticks
    public List<string> PrRepoRoots { get; set; } = new() { @"C:\Repos", @"C:\Data\Repos" };   // folders whose direct children are git clones the pull requests pane looks in
    public List<string> PrExpandedSeries { get; set; } = new();              // "owner/repo|title" of the pull request series shown expanded
    public List<string> PrCollapsedSections { get; set; } = new();           // "Live" / "Draft" sections of the pull requests column the user has collapsed

    /// <summary>
    /// Settings this build does not know, kept as written. An older build saving the file (it does so
    /// on every launch) would otherwise drop everything a newer build had added.
    /// </summary>
    [System.Text.Json.Serialization.JsonExtensionData]
    public Dictionary<string, System.Text.Json.JsonElement>? Unknown { get; set; }                    // restart idle deck sessions when their CLI has updated underneath them

    public void RememberFolder(string cwd)
    {
        RecentFolders.RemoveAll(f => string.Equals(f, cwd, StringComparison.OrdinalIgnoreCase));
        RecentFolders.Insert(0, cwd);
        if (RecentFolders.Count > 12) RecentFolders.RemoveRange(12, RecentFolders.Count - 12);
    }
    public bool RunOnLogin { get; set; } = true;
    public GatewaySettings Gateway { get; set; } = new();                   // the LAN gateway phones talk to; see Gateway/GatewayServer.cs                            // HKCU Run registration (installed instance only)

    /// <summary>Where this instance keeps its state. <c>SD_DATA_DIR</c> moves all of it, so a test instance never shares a file with the installed one.</summary>
    internal static string DataDir =>
        Environment.GetEnvironmentVariable("SD_DATA_DIR") is { Length: > 0 } d ? d
        : Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.ApplicationData), "SessionDeck");

    /// <summary>The single-instance lock is per data dir, so an isolated instance can run beside the installed one.</summary>
    internal static string InstanceMutexName => MutexNameFor("SessionDeck_SingleInstance");

    /// <summary>Held by the WPF window alone, so the daemon can tell it from the native deck holding <see cref="InstanceMutexName"/> after cutover.</summary>
    internal static string WpfDeckMutexName => MutexNameFor("SessionDeck_WpfDeck");

    /// <summary>The native deck's own lock while it runs beside the WPF one (<c>platform::instance_mutex_name</c>).</summary>
    internal static string NativeDeckMutexName => MutexNameFor("SessionDeckDesktop_SingleInstance");

    /// <summary>Held around each check-and-start of a session resumed after a reboot, by whichever deck resumes it.</summary>
    internal static string ResumeMutexName => MutexNameFor("SessionDeck_Resume");

    static string MutexNameFor(string baseName) =>
        Environment.GetEnvironmentVariable("SD_DATA_DIR") is { Length: > 0 }
            ? baseName + "_" + Convert.ToHexString(System.Security.Cryptography.SHA256.HashData(System.Text.Encoding.UTF8.GetBytes(Path.GetFullPath(DataDir).ToUpperInvariant())))[..16]
            : baseName;

    static string Dir => DataDir;
    static string FilePath => Path.Combine(Dir, "settings.json");

    public static Settings Load() => Load(FilePath);

    /// <summary>The settings as they are on disk, for a reader that does not own the file (the gateway):
    /// no defaults filled in, no save, no setting aside of a file that does not parse.</summary>
    public static Settings Peek() => Peek(FilePath);

    internal static Settings Peek(string path)
    {
        foreach (var candidate in new[] { path, path + ".bak" })
        {
            try
            {
                if (!File.Exists(candidate)) continue;
                // Shared with the deck's atomic replace: a plain ReadAllText would hold the file against File.Replace and lose the deck's save.
                using var fs = new FileStream(candidate, FileMode.Open, FileAccess.Read, FileShare.ReadWrite | FileShare.Delete);
                if (JsonSerializer.Deserialize<Settings>(fs) is { } s) return s;
            }
            catch (Exception ex) when (ex is JsonException or IOException) { }
        }
        return new Settings();
    }

    /// <summary>A file that does not parse is kept aside and its last good copy loaded; see <see cref="AtomicFile.Read"/>.</summary>
    internal static Settings Load(string path)
    {
        var s = AtomicFile.Read(path, text => JsonSerializer.Deserialize<Settings>(text)) ?? new Settings();
        if (s.ApplyNewDefaults()) s.Save(path);
        return s;
    }

    /// <summary>
    /// Fill in settings introduced after this file was written. Returns whether anything changed.
    /// <para>Guarded by <see cref="FlagsVersion"/> rather than by "is it empty": a file written before
    /// the Codex box existed has it empty, and so does a file where you deliberately cleared it. Only
    /// the version tells those apart, and re-adding a flag someone removed would be obnoxious.</para>
    /// </summary>
    internal bool ApplyNewDefaults()
    {
        if (FlagsVersion >= 2) return false;
        if (FlagsVersion < 1 && string.IsNullOrWhiteSpace(CodexFlags)) CodexFlags = DefaultCodexFlags;
        if (FlagsVersion < 2 && string.IsNullOrWhiteSpace(ResumeFlags)) ResumeFlags = DefaultClaudeFlags;
        FlagsVersion = 2;
        return true;
    }

    public void Save() => Save(FilePath);

    internal void Save(string path)
    {
        try { AtomicFile.Write(path, JsonSerializer.Serialize(this, new JsonSerializerOptions { WriteIndented = true })); }
        catch (Exception ex) { App.LogError(ex); }
    }
}

/// <summary>The LAN gateway that lets a paired phone see and type into sessions while the deck window is closed.</summary>
internal sealed class GatewaySettings
{
    public bool Enabled { get; set; } = true;
    public int Port { get; set; } = 7420;
    public RelaySettings Relay { get; set; } = new();

    /// <summary>Kept as written for the same reason as <see cref="Settings.Unknown"/>: an older build saving this file must not drop what a newer one added here.</summary>
    [System.Text.Json.Serialization.JsonExtensionData]
    public Dictionary<string, JsonElement>? Unknown { get; set; }
}

/// <summary>
/// The way out of the house: the gateway keeps an SSH reverse tunnel to a server of Jeremy's, Caddy
/// there fronts it with TLS at <see cref="PublicUrl"/>, and the phone presents <see cref="Key"/> as
/// its credential. The SSH identity lives next to the settings as <c>relay_ed25519</c>.
/// </summary>
internal sealed class RelaySettings
{
    public bool Enabled { get; set; } = false;
    public string SshHost { get; set; } = "0a.gg";
    public int SshPort { get; set; } = 2222;
    public string SshUser { get; set; } = "sdtunnel";
    public int RemotePort { get; set; } = 8103;
    public string PublicUrl { get; set; } = "https://sessiondeck.0a.gg";
    public string Key { get; set; } = "";
}
