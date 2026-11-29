using System.Globalization;
using System.IO;
using System.Text.Json;
using System.Text.RegularExpressions;

namespace SessionDeck.Host;

/// <summary>A post on a swarm's board: <c>{seq, agent, text, time, kind, request_id}</c>, one per line of <c>board.jsonl</c>.</summary>
internal sealed record AgyPost(long Seq, string Agent, string Text, DateTime? At)
{
    /// <summary>More than this of a post is not kept: the rest is cut, and the cut is said.</summary>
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
            return new AgyPost(n, Said(root, "agent"), text, Time(Said(root, "time")));
        }
        catch (JsonException) { return null; }
    }

    // The board's times are the agent's local time with no zone ("2026-11-28 21:04:05"), and the agent runs on this machine.
    internal static DateTime? Time(string said) =>
        said.Length > 0 && DateTime.TryParse(said, CultureInfo.InvariantCulture, DateTimeStyles.AssumeLocal | DateTimeStyles.AdjustToUniversal, out var at) ? DateTime.SpecifyKind(at, DateTimeKind.Utc) : null;

    internal static string Said(JsonElement e, string name) =>
        e.ValueKind == JsonValueKind.Object && e.TryGetProperty(name, out var v) && v.ValueKind == JsonValueKind.String ? v.GetString() ?? "" : "";
}

/// <summary>A member as <c>members.json</c> names it.</summary>
internal sealed record AgyRosterEntry(string Name, string Conversation, string Role, bool Killed, string WakeMode);

/// <summary>The swarm's title and who is in it, in the order the file lists them.</summary>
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
            found.Add(new AgyRosterEntry(member.Name, AgyPost.Said(m, "conversation_id"), AgyPost.Said(m, "role"), killed, AgyPost.Said(m, "wake_mode")));
        }
        return new AgyRoster(AgyPost.Said(root, "title"), found);
    }
}

/// <summary>
/// A member of a swarm as the deck shows it. <see cref="HeardAt"/> is when this process last saw it write a
/// step, and null when it has written none since this process began to watch: what an earlier process left
/// says nothing of whether the member is running now.
/// </summary>
internal sealed record AgyMember(string Name, string Role, string State, string Activity, int Steps, bool Failed, DateTime? HeardAt);

/// <summary>What is new about a swarm: posts not told of before, and its members when anything shown of them changed (else null).</summary>
internal sealed record AgySwarmNews(string Title, IReadOnlyList<AgyMember>? Members, IReadOnlyList<AgyPost> Posts);

/// <summary>
/// Reads the swarm a conversation coordinates, a look at a time, the way Antigravity's own Swarm pane does
/// (<c>builtin/plugins/swarm/sidecars/swarm_board</c>, its README and <c>main.mjs</c>, 1.5.13): the board
/// is <c>swarm/board.jsonl</c> and the roster <c>swarm/members.json</c> under the coordinator's
/// conversation, and each member is a conversation with a transcript of its own, read from where the last
/// look ended. Files are the agent's, read and never written; whatever does not read is left for the next look.
/// </summary>
internal sealed class AgySwarmReader
{
    public const string Working = "working", Waiting = "waiting", Killed = "killed";
    /// <summary>A step that failed is a failure once it has stayed the member's last this long: the agent tries again after most (as the pane does).</summary>
    internal static readonly TimeSpan FailSettles = TimeSpan.FromSeconds(60);

    readonly AgyDisk _disk;
    readonly string _conversation;
    long _boardAt, _told = long.MinValue;
    bool _looked;
    string _shown = "";
    readonly Dictionary<string, Track> _tracks = new(StringComparer.Ordinal);

    /// <summary>What has been read of one member's transcript, enough to say where its turn stands.</summary>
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

    /// <summary>What is new since the last look; null when nothing is, or the conversation has no swarm.</summary>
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

    /// <summary>
    /// Where the member's turn stands after one more step. Its activity is the newest planner step of the turn
    /// that says what it is doing; a turn starts after what it was asked, or after a batch that waited on the board.
    /// </summary>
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

    /// <summary>
    /// The member's run has stopped: its newest step is a reply with no calls, or the results of a batch that
    /// included <c>swarm_wait</c> once that call's own result is <c>DONE</c> (a call sent to the background is
    /// logged <c>RUNNING</c> and does not hold the turn). Anything else after the reply is the turn going on.
    /// </summary>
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

    /// <summary>What a planner step says the member is doing: its newest call's summary or name, else the heading of its thought.</summary>
    static string Doing(AgyStep step)
    {
        for (int i = step.Calls.Count - 1; i >= 0; i--)
            if (Described(step.Calls[i]) is { Length: > 0 } said) return said;
        return Gist(step.Thinking);
    }

    static string Described(AgyCall call)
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

    /// <summary>The last heading of a thought, else its first sentence.</summary>
    static string Gist(string thinking)
    {
        if (thinking.Length == 0) return "";
        var headings = Heading.Matches(thinking);
        if (headings.Count > 0) return OneLine(headings[^1].Groups[1].Value);
        string first = thinking.Split('\n').Select(l => l.Trim()).FirstOrDefault(l => l.Length > 0) ?? "";
        int end = first.IndexOf(". ", StringComparison.Ordinal);
        return OneLine(end > 0 ? first[..(end + 1)] : first);
    }

    static readonly Regex Ticks = new("`([^`]+)`", RegexOptions.CultureInvariant), Bold = new(@"\*\*([^*]+)\*\*", RegexOptions.CultureInvariant), Space = new(@"\s+", RegexOptions.CultureInvariant);

    static string OneLine(string text, int most = 96)
    {
        string line = Space.Replace(Bold.Replace(Ticks.Replace(text, "$1"), "$1"), " ").Trim();
        return line.Length > most ? line[..(most - 1)].TrimEnd() + "…" : line;
    }
}
