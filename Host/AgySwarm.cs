using System.Globalization;
using System.IO;
using System.Text.Json;
using System.Text.RegularExpressions;

namespace SessionDeck.Host;

internal sealed record AgyPost(long Seq, string Agent, string Text, DateTime? At, string Channel = "", string Kind = "", bool IsControl = false)
{
    internal const int Most = 64 * 1024;

    public static AgyPost? Parse(ReadOnlySpan<byte> line)
    {
        try
        {
            var reader = new Utf8JsonReader(line);
            using var doc = JsonDocument.ParseValue(ref reader);
            var root = doc.RootElement;
            if (root.ValueKind != JsonValueKind.Object || !root.TryGetProperty("seq", out var seq) || seq.ValueKind != JsonValueKind.Number || !seq.TryGetInt64(out long n)) return null;
            string text = Said(root, "text");
            if (text.Length > Most) text = text[..Most] + "\n\n…";
            bool control = root.TryGetProperty("control", out var ctrl) && ctrl.ValueKind == JsonValueKind.Object;
            return new AgyPost(n, Said(root, "agent"), text, Time(Said(root, "time")), Said(root, "channel"), Said(root, "kind"), control);
        }
        catch (JsonException) { return null; }
    }

    // The board's times are the agent's local time with no zone ("2026-11-28 21:04:05"), and the agent runs on this machine.
    internal static DateTime? Time(string said) =>
        said.Length > 0 && DateTime.TryParse(said, CultureInfo.InvariantCulture, DateTimeStyles.AssumeLocal | DateTimeStyles.AdjustToUniversal, out var at) ? DateTime.SpecifyKind(at, DateTimeKind.Utc) : null;

    internal static string Said(JsonElement e, string name) =>
        e.ValueKind == JsonValueKind.Object && e.TryGetProperty(name, out var v) && v.ValueKind == JsonValueKind.String ? v.GetString() ?? "" : "";
}

internal sealed record AgyRosterEntry(string Name, string Conversation, string Role, bool Killed, string WakeMode, string Model = "", long LastReadSeq = 0, string WorkspaceMode = "");

internal sealed record AgyRoster(string Title, List<AgyRosterEntry> Members)
{
    internal static AgyRoster? Parse(JsonElement root)
    {
        if (root.ValueKind != JsonValueKind.Object || !root.TryGetProperty("members", out var members) || members.ValueKind != JsonValueKind.Object) return null;
        var found = new List<AgyRosterEntry>();
        foreach (var member in members.EnumerateObject())
        {
            var m = member.Value;
            if (member.Name.Length == 0 || m.ValueKind != JsonValueKind.Object) continue;
            bool killed = m.TryGetProperty("killed", out var k) && k.ValueKind == JsonValueKind.True
                || AgyPost.Said(m, "desired_state") == "KILLED" || AgyPost.Said(m, "phase") == "KILLED";
            string model = AgyPost.Said(m, "model");
            if (model.Length == 0) model = AgyPost.Said(m, "applied_model");
            if (model.Length == 0) model = AgyPost.Said(m, "desired_model");
            long lastRead = m.TryGetProperty("last_read_seq", out var lr) && lr.ValueKind == JsonValueKind.Number && lr.TryGetInt64(out long r) ? r : 0;
            found.Add(new AgyRosterEntry(member.Name, AgyPost.Said(m, "conversation_id"), AgyPost.Said(m, "role"), killed, AgyPost.Said(m, "wake_mode"), model, lastRead, AgyPost.Said(m, "workspace_mode")));
        }
        return new AgyRoster(AgyPost.Said(root, "title"), found);
    }
}

/// <summary><see cref="HeardAt"/> is null until this process sees the member write a step: an earlier process's steps say nothing of whether it runs now.</summary>
internal sealed record AgyMember(string Name, string Role, string State, string Activity, int Steps, bool Failed, DateTime? HeardAt);

/// <summary><see cref="Members"/> is null when nothing shown of them changed since the last news.</summary>
internal sealed record AgySwarmNews(string Title, IReadOnlyList<AgyMember>? Members, IReadOnlyList<AgyPost> Posts);

/// <summary>Follows Antigravity's own Swarm pane (<c>builtin/plugins/swarm/sidecars/swarm_board</c>, README and <c>main.mjs</c>, 1.5.13).</summary>
internal sealed class AgySwarmReader
{
    public const string Working = "working", Waiting = "waiting", Killed = "killed";
    /// <summary>The agent retries after most failed calls, so one counts only once it has stayed the last step this long (as the pane does).</summary>
    internal static readonly TimeSpan FailSettles = TimeSpan.FromSeconds(60);

    readonly AgyDisk _disk;
    readonly string _conversation;
    long _boardAt, _told = long.MinValue;
    bool _looked;
    string _shown = "";
    readonly Dictionary<string, Track> _tracks = new(StringComparer.Ordinal);

    sealed class Track
    {
        public long At;
        public int Count, Top = -1;
        public AgyStep? Last;
        public DateTime LastRead;
        public bool Planned, Broken;
        public List<string> Calls = new();
        public readonly List<string> Results = new();
        public string Activity = "";
        public DateTime? HeardAt;
    }

    public AgySwarmReader(AgyDisk disk, string conversation) => (_disk, _conversation) = (disk, conversation);

    public AgySwarmNews? Read(DateTime now)
    {
        bool first = !_looked;
        _looked = true;
        if (!_disk.HasSwarm(_conversation)) return null;
        var posts = _disk.Posts(_conversation, ref _boardAt).Where(p => p.Seq > _told).DistinctBy(p => p.Seq).OrderBy(p => p.Seq).ToList();
        if (posts.Count > 0) _told = posts[^1].Seq;

        string title = "";
        List<AgyMember>? members = null;
        if (_disk.Roster(_conversation) is { } roster)
        {
            title = roster.Title;
            members = roster.Members
                .Where(m => m.Conversation != _conversation && m.Role != "coordinator")
                .Select(m => Member(m, first, now))
                .OrderBy(m => m.Name, StringComparer.OrdinalIgnoreCase).ToList();
        }
        bool changed = false;
        if (members != null)
        {
            string shown = JsonSerializer.Serialize(new { title, members = members.Select(m => new { m.Name, m.Role, m.State, m.Activity, m.Steps, m.Failed }) });
            changed = shown != _shown;
            _shown = shown;
        }
        if (posts.Count == 0 && !changed) return null;
        return new AgySwarmNews(title, changed ? members : null, posts);
    }

    AgyMember Member(AgyRosterEntry entry, bool first, DateTime now)
    {
        string key = entry.Name + "\n" + entry.Conversation;
        bool made = !_tracks.TryGetValue(key, out var track);
        if (track == null) _tracks[key] = track = new Track();
        var steps = _disk.Since(entry.Conversation, ref track.At);
        foreach (var step in steps) Walk(track, step, now);
        if (!first && (made || steps.Count > 0)) track.HeardAt = now;

        string state = entry.Killed ? Killed
            : track.Count == 0 ? (entry.WakeMode is "mentions" or "anything" ? Waiting : Working)
            : Ended(track) ? Waiting : Working;
        bool failed = !entry.Killed && track.Last is { } last
            && (last.Type == "ERROR_MESSAGE" || last.Status == "ERROR" && now - (last.At ?? track.LastRead) >= FailSettles);
        return new AgyMember(entry.Name, entry.Role, state, state == Working ? track.Activity : "", Math.Max(track.Count, track.Top + 1), failed, track.HeardAt);
    }

    internal sealed record AgyMemberSnapshot(string State, string Activity, int Steps, bool Failed, string FailKind, string FailText, bool PendingFailure);

    static readonly Regex QuotaError = new(@"RESOURCE_EXHAUSTED|quota|\b429\b|exhausted your capacity|rate.?limit", RegexOptions.IgnoreCase | RegexOptions.CultureInvariant);

    internal static AgyMemberSnapshot Inspect(AgyRosterEntry entry, IReadOnlyList<AgyStep> steps, DateTime now, DateTime? fallbackMtime = null)
    {
        var track = new Track();
        foreach (var step in steps) Walk(track, step, fallbackMtime ?? now);
        string state = entry.Killed ? Killed
            : track.Count == 0 ? (entry.WakeMode is "mentions" or "anything" ? Waiting : Working)
            : Ended(track) ? Waiting : Working;
        bool modelError = !entry.Killed && track.Last is { Type: AgyStep.ErrorMessage };
        bool toolError = !entry.Killed && !modelError && track.Last is { Status: "ERROR" };
        DateTime errAt = track.Last?.At ?? fallbackMtime ?? now;
        bool settledToolError = toolError && now - errAt >= FailSettles;
        bool failed = modelError || settledToolError;
        bool pending = toolError && !settledToolError;
        string failText = "";
        string failKind = "";
        if (failed && track.Last is { } last)
        {
            failText = last.Error.Length > 0 ? OneLine(last.Error, 240) : (modelError ? "model error" : "step failed");
            failKind = QuotaError.IsMatch(failText) ? "quota" : "error";
        }
        return new AgyMemberSnapshot(state, state == Working ? track.Activity : "", Math.Max(track.Count, track.Top + 1), failed, failKind, failText, pending);
    }

    /// <summary>Antigravity's pane takes activity from the current turn only, which starts after a request or after a batch that waited on the board.</summary>
    static void Walk(Track track, AgyStep step, DateTime now)
    {
        track.Count++;
        if (step.Index >= 0) track.Top = Math.Max(track.Top, step.Index);
        track.Last = step;
        track.LastRead = now;
        switch (step.Type)
        {
            case AgyStep.Planner:
                track.Planned = true;
                track.Broken = false;
                track.Calls = step.Calls.Select(c => c.Name).ToList();
                track.Results.Clear();
                if (track.Calls.Contains("swarm_wait")) track.Activity = "";
                else if (Doing(step) is { Length: > 0 } doing) track.Activity = doing;
                break;
            case AgyStep.Outcome:
                track.Results.Add(step.Status);
                break;
            case AgyStep.UserInput:
                track.Activity = "";
                track.Broken = true;
                break;
            default:
                track.Broken = true;
                break;
        }
    }

    /// <summary>Antigravity ends a turn on a <c>swarm_wait</c> batch only once the wait's own result is <c>DONE</c>; a call sent to the background is logged <c>RUNNING</c> and does not hold it.</summary>
    static bool Ended(Track track)
    {
        if (!track.Planned || track.Broken) return false;
        if (track.Calls.Count == 0) return track.Results.Count == 0;
        int wait = track.Calls.IndexOf("swarm_wait");
        return wait >= 0 && track.Results.Count >= track.Calls.Count && track.Results[wait] == "DONE";
    }

    static readonly Dictionary<string, string> OnTheBoard = new(StringComparer.Ordinal)
    {
        ["swarm_wait"] = "Waiting for posts",
        ["read_board"] = "Reading the board",
        ["post_message"] = "Posting to the board",
    };

    static string Doing(AgyStep step)
    {
        for (int i = step.Calls.Count - 1; i >= 0; i--)
            if (Described(step.Calls[i]) is { Length: > 0 } said) return said;
        return Gist(step.Thinking);
    }

    internal static string Described(AgyCall call)
    {
        if (OnTheBoard.TryGetValue(call.Name, out var board)) return board;
        string Arg(string name) => call.Args.TryGetValue(name, out var v) ? v.Trim() : "";
        if ((Arg("toolSummary") is { Length: > 0 } summary ? summary : Arg("toolAction")) is { Length: > 0 } about) return OneLine(about);
        string path = Arg("Path") is { Length: > 0 } p ? p : Arg("AbsolutePath") is { Length: > 0 } a ? a : Arg("TargetFile");
        string verb = call.Name switch { "read_file" or "view_file" => "Read", "write_file" => "Write", "edit_file" => "Edit", _ => "" };
        if (path.Length > 0 && verb.Length > 0) return $"{verb} {Path.GetFileName(path.Replace('/', '\\'))}";
        if (call.Name == "code_search" && Arg("Query") is { Length: > 0 } query) return OneLine("Search " + query);
        if (call.Name == "swarm" && Arg("action") is { Length: > 0 } action) return OneLine($"swarm {action} {Arg("name")}");
        return call.Name;
    }

    static readonly Regex Heading = new(@"(?:^|\n)\s*\*\*([^*\n]{3,96})\*\*\s*(?=\n|$)", RegexOptions.CultureInvariant);

    internal static string Gist(string thinking)
    {
        if (thinking.Length == 0) return "";
        var headings = Heading.Matches(thinking);
        if (headings.Count > 0) return OneLine(headings[^1].Groups[1].Value);
        string first = thinking.Split('\n').Select(l => l.Trim()).FirstOrDefault(l => l.Length > 0) ?? "";
        int end = first.IndexOf(". ", StringComparison.Ordinal);
        return OneLine(end > 0 ? first[..(end + 1)] : first);
    }

    static readonly Regex Ticks = new("`([^`]+)`", RegexOptions.CultureInvariant), Bold = new(@"\*\*([^*]+)\*\*", RegexOptions.CultureInvariant), Space = new(@"\s+", RegexOptions.CultureInvariant);

    internal static string OneLine(string text, int most = 96)
    {
        string line = Space.Replace(Bold.Replace(Ticks.Replace(text, "$1"), "$1"), " ").Trim();
        return line.Length > most ? line[..(most - 1)].TrimEnd() + "…" : line;
    }
}
