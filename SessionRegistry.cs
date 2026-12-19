using System.IO;
using System.Linq;
using System.Text.Json;

namespace SessionDeck;

/// <summary>
/// Persists the set of currently-live interactive sessions to active-sessions.json so they can be
/// offered for restore after a crash/reboot. Snapshot-on-change: the file always mirrors the last
/// live set this app saw — so a crash (app dies too) leaves exactly what was running, while a
/// graceful close is removed on the next scan. Writes stop once <see cref="Frozen"/> is set at OS
/// session end — an OS shutdown otherwise looks like every session closing gracefully at once.
/// </summary>
internal static class SessionRegistry
{
    // SD_DATA_DIR: test hook — points the registry at a scratch dir so tests never touch the
    // real %APPDATA% file (the installed instance may be rewriting it at that very moment).
    static readonly string Dir = Settings.DataDir;
    static readonly string FilePath = Path.Combine(Dir, "active-sessions.json");

    static string _lastSig = "";
    static DateTime _lastWriteUtc = DateTime.MinValue;
    static Dictionary<string, long>? _settled;

    /// <summary>
    /// How often an UNCHANGED live set still gets rewritten so LastSeen keeps advancing. Without
    /// this, a set that stayed identical for longer than the 7-day restore cutoff aged itself out
    /// of the restore offer while every session in it was alive the whole time.
    /// </summary>
    public static readonly TimeSpan LastSeenCheckpoint = TimeSpan.FromHours(12);

    /// <summary>Test seam: forget the last-written signature/time so a test starts from a clean slate.</summary>
    internal static void ResetForTests() { _lastSig = ""; _lastWriteUtc = DateTime.MinValue; _settled = null; _known = null; _forgotten.Clear(); }

    /// <summary>Drop what was read from the file, so the next call reads it again: another writer may have changed it since.</summary>
    internal static void Reload() { _lastSig = ""; _settled = null; _known = null; }

    /// <summary>
    /// When the session last settled (its last status change while not working), as last recorded.
    /// Remembered past the session leaving the live set, because a restart takes it out and brings
    /// it back under a new host. MinValue when unknown.
    /// </summary>
    public static DateTime SettledAt(string sessionId)
    {
        var settled = Settled();
        return sessionId.Length > 0 && settled.TryGetValue(sessionId, out var ms) && ms > 0
            ? DateTimeOffset.FromUnixTimeMilliseconds(ms).LocalDateTime
            : DateTime.MinValue;
    }

    internal static Dictionary<string, long> ReadSettled(string path)
    {
        var map = new Dictionary<string, long>(StringComparer.OrdinalIgnoreCase);
        var saved = AtomicFile.Read(path, text => JsonSerializer.Deserialize<List<SavedSession>>(text));
        if (saved == null) return map;
        foreach (var s in saved)
            if (s.LastChanged > 0 && s.Id.Length > 0) map[s.Id] = s.LastChanged;
        return map;
    }

    static Dictionary<string, long> Settled()
    {
        if (_settled != null) return _settled;
        _settled = ReadSettled(FilePath);
        return _settled;
    }

    /// <summary>
    /// Set when the OS announces the end of the interactive session (shutdown/restart/logoff).
    /// The claude processes die before this app does, so later scans see an emptying live set;
    /// persisting that would wipe exactly the state the post-reboot restore offer needs.
    /// </summary>
    public static bool Frozen;

    public static List<SavedSession> Load() =>
        AtomicFile.Read(FilePath, text => JsonSerializer.Deserialize<List<SavedSession>>(text)) ?? new();

    /// <summary>
    /// How long a session stays in the file after it drops out of the live set. Windows kills the
    /// CLI processes before it tells this app the session is ending, and a session that vanishes
    /// in that window is one the reboot must bring back; a session the user ended is removed at
    /// once through <see cref="Forget"/>.
    /// </summary>
    public static readonly TimeSpan KeepAfterLoss = TimeSpan.FromMinutes(10);

    static Dictionary<string, SavedSession>? _known;
    static readonly HashSet<string> _forgotten = new(StringComparer.OrdinalIgnoreCase);

    static Dictionary<string, SavedSession> Known()
    {
        if (_known != null) return _known;
        _known = new(StringComparer.OrdinalIgnoreCase);
        foreach (var s in Load()) if (s.Id.Length > 0) _known[s.Id] = s;
        return _known;
    }

    /// <summary>
    /// Conversations a host has moved away from between two looks (host id to session id): the host is
    /// in both, names another conversation now, and no host names the old one any more. A host that
    /// only just learned its id, or went away, left nothing behind.
    /// </summary>
    internal static List<string> LeftBehind(IReadOnlyDictionary<string, string> before, IReadOnlyDictionary<string, string> now)
    {
        var held = new HashSet<string>(now.Values, StringComparer.OrdinalIgnoreCase);
        var left = new List<string>();
        foreach (var (host, was) in before)
            if (was.Length > 0 && now.TryGetValue(host, out var isNow) && isNow.Length > 0
                && !string.Equals(was, isNow, StringComparison.OrdinalIgnoreCase) && !held.Contains(was) && !left.Contains(was, StringComparer.OrdinalIgnoreCase))
                left.Add(was);
        return left;
    }

    /// <summary>The user ended or removed this session: it leaves the file now and is not kept back.</summary>
    public static void Forget(string sessionId)
    {
        if (sessionId.Length == 0) return;
        _forgotten.Add(sessionId);
        if (Known().Remove(sessionId)) { _lastSig = ""; Write(); }
    }

    /// <summary>Rewrite the file when anything about the live interactive set changes (not just the
    /// id-set — a rename or cwd change must persist too), plus a periodic checkpoint for LastSeen.</summary>
    public static void Snapshot(IReadOnlyList<SessionInfo> liveInteractive, Func<SessionInfo, DateTime?>? settledAt = null, Func<SessionInfo, string>? profileOf = null, Func<SessionInfo, string>? kindOf = null) =>
        Snapshot(liveInteractive, DateTime.UtcNow, settledAt, profileOf, kindOf);

    internal static void Snapshot(IReadOnlyList<SessionInfo> liveInteractive, DateTime nowUtc, Func<SessionInfo, DateTime?>? settledAt = null, Func<SessionInfo, string>? profileOf = null, Func<SessionInfo, string>? kindOf = null)
    {
        if (Frozen) return;

        var settled = Settled();
        foreach (var s in liveInteractive)
            if (settledAt?.Invoke(s) is DateTime at && at > DateTime.MinValue)
                settled[s.SessionId] = new DateTimeOffset(at).ToUnixTimeMilliseconds();
        string Profile(SessionInfo s) => profileOf?.Invoke(s) ?? "";

        long now = new DateTimeOffset(nowUtc).ToUnixTimeMilliseconds();
        var known = Known();
        var liveIds = new HashSet<string>(liveInteractive.Select(s => s.SessionId), StringComparer.OrdinalIgnoreCase);
        foreach (var s in liveInteractive)
        {
            _forgotten.Remove(s.SessionId);
            known[s.SessionId] = new SavedSession
            {
                Id = s.SessionId, Cwd = s.Cwd, Name = s.DisplayName, Model = s.Model, LastSeen = now,
                Provider = s.Provider, LastChanged = settled.GetValueOrDefault(s.SessionId), Profile = Profile(s), Kind = kindOf?.Invoke(s) ?? "",
            };
        }
        foreach (var id in known.Keys.Where(id => !liveIds.Contains(id)).ToList())
            if (_forgotten.Contains(id) || now - known[id].LastSeen >= (long)KeepAfterLoss.TotalMilliseconds) known.Remove(id);

        var parts = known.Values.Select(s => $"{s.Id}|{s.Name}|{s.Cwd}|{s.Model}|{(int)s.Provider}|{s.LastChanged}|{s.Profile}|{s.Kind}|{liveIds.Contains(s.Id)}").ToList();
        parts.Sort(StringComparer.Ordinal);
        string sig = string.Join("\n", parts);

        bool checkpoint = liveInteractive.Count > 0 && nowUtc - _lastWriteUtc >= LastSeenCheckpoint;
        if (sig == _lastSig && !checkpoint) return;
        _lastSig = sig;
        _lastWriteUtc = nowUtc;
        Write();
    }

    static void Write()
    {
        var saved = Known().Values.OrderByDescending(s => s.LastSeen).ToList();
        try { AtomicFile.Write(FilePath, JsonSerializer.Serialize(saved, new JsonSerializerOptions { WriteIndented = true })); }
        catch (Exception ex) { App.LogError(ex); }
    }
}
