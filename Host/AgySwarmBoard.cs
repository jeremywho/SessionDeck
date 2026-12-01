using System.Globalization;
using System.IO;
using System.Text;
using System.Text.Json;
using System.Text.RegularExpressions;

namespace SessionDeck.Host;

/// <summary>
/// Read-only live view of an Antigravity swarm for the deck's desktop browser and paired phones
/// (<c>/swarm board</c> and <c>Alt+S</c>). Reads only the coordinator's <c>swarm/</c> folder and its
/// members' transcripts on disk, so it works on already-running AGY chats without restarting their
/// host or disturbing a live swarm.
/// </summary>
internal static class AgySwarmBoard
{
    const int MaxPosts = 400;
    const int MaxMemberSteps = 150;
    const int MaxStepText = 12 * 1024;
    const int MaxCallResult = 4 * 1024;
    const int MaxMemberPayloadChars = 240 * 1024;

    static readonly JsonSerializerOptions Json = new(JsonSerializerDefaults.Web);
    static readonly Regex DoneMark = new(@"(?:^|\s)\[done\](?:\s|$|[.,:;!?])", RegexOptions.IgnoreCase | RegexOptions.CultureInvariant);
    static readonly Regex UserRequest = new(@"<USER_REQUEST>\s*([\s\S]*?)\s*</USER_REQUEST>", RegexOptions.CultureInvariant);
    static readonly Regex NameCopy = new(@"^(.+)-\d+$", RegexOptions.CultureInvariant);

    public static AgyDisk DefaultDisk() =>
        Environment.GetEnvironmentVariable("SD_AGY_BRAIN") is { Length: > 0 } dir ? new AgyDisk(dir) : new AgyDisk();

    /// <summary>
    /// JSON snapshot for the swarm coordinated by <paramref name="conversation"/>.
    /// Returns <c>{"exists":false,"etag":"none"}</c> when no swarm folder exists yet, and
    /// <c>{"exists":true,"unchanged":true,"etag":"..."}</c> when <paramref name="ifNoneMatch"/>
    /// matches every file's stat without reparsing transcripts or posts.
    /// </summary>
    public static string ReadBoard(AgyDisk disk, string conversation, string? ifNoneMatch = null, DateTime? at = null)
    {
        var now = at ?? DateTime.UtcNow;
        if (!AgyDisk.IsConversation(conversation) || !disk.HasSwarm(conversation))
            return JsonSerializer.Serialize(new { exists = false, etag = "none" }, Json);

        var membersStamp = disk.SwarmStamp(conversation, "members.json");
        var boardStamp = disk.SwarmStamp(conversation, "board.jsonl");
        var planStamp = disk.SwarmStamp(conversation, "plan.json");

        var roster = disk.Roster(conversation) ?? new AgyRoster("", new List<AgyRosterEntry>());
        var orderedEntries = roster.Members
            .OrderBy(m => m.Role == "coordinator" ? 0 : 1)
            .ThenBy(m => m.Name, StringComparer.OrdinalIgnoreCase)
            .ToList();

        var stamps = new StringBuilder();
        stamps.Append(membersStamp.MtimeTicks).Append(':').Append(membersStamp.Length).Append('|')
            .Append(boardStamp.MtimeTicks).Append(':').Append(boardStamp.Length).Append('|')
            .Append(planStamp.MtimeTicks).Append(':').Append(planStamp.Length);

        var trStamps = new Dictionary<string, (long MtimeTicks, long Length)>(StringComparer.Ordinal);
        foreach (var entry in orderedEntries)
        {
            var st = disk.TranscriptStamp(entry.Conversation);
            trStamps[entry.Name + "\n" + entry.Conversation] = st;
            stamps.Append('|').Append(entry.Name).Append('=').Append(st.MtimeTicks).Append(':').Append(st.Length);
        }
        string statKey = stamps.ToString();
        // A pending tool error settles after 60 s without any file changing, so its etag carries `:p` and bypasses the pure-stat shortcut.
        if (!string.IsNullOrEmpty(ifNoneMatch) && ifNoneMatch == statKey)
            return JsonSerializer.Serialize(new { exists = true, unchanged = true, etag = statKey }, Json);

        long offset = 0;
        var allPosts = disk.Posts(conversation, ref offset)
            .Where(p => !p.IsControl)
            .DistinctBy(p => p.Seq)
            .OrderBy(p => p.Seq)
            .ToList();

        long head = allPosts.Count > 0 ? allPosts[^1].Seq : 0;
        var names = orderedEntries.Select(e => e.Name).ToList();

        var postCounts = new Dictionary<string, int>(StringComparer.OrdinalIgnoreCase);
        var lastPostSeq = new Dictionary<string, long>(StringComparer.OrdinalIgnoreCase);
        var lastPostAt = new Dictionary<string, DateTime?>(StringComparer.OrdinalIgnoreCase);
        var doneAgents = new HashSet<string>(StringComparer.OrdinalIgnoreCase);
        var channels = new List<string> { "main" };
        var channelSet = new HashSet<string>(StringComparer.OrdinalIgnoreCase) { "main" };

        foreach (var post in allPosts)
        {
            string ch = string.IsNullOrEmpty(post.Channel) ? "main" : post.Channel;
            if (channelSet.Add(ch)) channels.Add(ch);
            if (post.Agent.Length == 0) continue;
            postCounts[post.Agent] = postCounts.GetValueOrDefault(post.Agent) + 1;
            lastPostSeq[post.Agent] = post.Seq;
            if (post.At.HasValue) lastPostAt[post.Agent] = post.At;
            if (DoneMark.IsMatch(post.Text)) doneAgents.Add(post.Agent);
            else if (post.Kind == "brief") doneAgents.Remove(post.Agent);
        }

        bool anyPending = false;
        var memberDtos = new List<object>(orderedEntries.Count);
        foreach (var entry in orderedEntries)
        {
            var st = trStamps[entry.Name + "\n" + entry.Conversation];
            DateTime? mtime = st.MtimeTicks > 0 ? new DateTime(st.MtimeTicks, DateTimeKind.Utc) : null;
            var steps = disk.Steps(entry.Conversation);
            var snap = AgySwarmReader.Inspect(entry, steps, now, mtime);
            anyPending |= snap.PendingFailure;
            long unread = entry.Killed ? 0 : Math.Max(0, head - entry.LastReadSeq);
            bool done = entry.Role != "coordinator" && doneAgents.Contains(entry.Name) && snap.State != AgySwarmReader.Working && !snap.Failed;
            memberDtos.Add(new
            {
                name = entry.Name,
                conversation = entry.Conversation,
                role = entry.Role,
                model = entry.Model,
                workspaceMode = entry.WorkspaceMode,
                wakeMode = entry.WakeMode,
                state = snap.State,
                activity = snap.Activity,
                steps = snap.Steps,
                posts = postCounts.GetValueOrDefault(entry.Name),
                unread,
                lastPostSeq = lastPostSeq.GetValueOrDefault(entry.Name),
                lastPostAt = lastPostAt.TryGetValue(entry.Name, out var lpa) && lpa.HasValue ? lpa.Value.ToString("O") : null,
                failed = snap.Failed,
                failKind = snap.FailKind,
                failText = snap.FailText,
                done,
                killed = entry.Killed,
            });
        }

        string etag = anyPending ? statKey + ":p" : statKey;
        if (!string.IsNullOrEmpty(ifNoneMatch) && ifNoneMatch == etag)
            return JsonSerializer.Serialize(new { exists = true, unchanged = true, etag }, Json);

        int skipped = Math.Max(0, allPosts.Count - MaxPosts);
        var shownPosts = allPosts.Skip(skipped).Select(p =>
        {
            var (mentions, all) = MentionsOf(p.Text, names);
            return new
            {
                seq = p.Seq,
                agent = p.Agent,
                channel = string.IsNullOrEmpty(p.Channel) ? "main" : p.Channel,
                kind = p.Kind,
                text = p.Text,
                timestamp = p.At?.ToString("O"),
                mentions,
                all,
            };
        }).ToList();

        var plan = ParsePlan(disk.SwarmPlanText(conversation));

        return JsonSerializer.Serialize(new
        {
            exists = true,
            unchanged = false,
            etag,
            conversation,
            title = roster.Title,
            head,
            totalPosts = allPosts.Count,
            omittedPosts = skipped,
            channels,
            plan,
            members = memberDtos,
            posts = shownPosts,
        }, Json);
    }

    /// <summary>
    /// Read-only transcript snapshot for one member of <paramref name="coordinatorConv"/>'s swarm.
    /// Returns null when <paramref name="memberConv"/> is not listed in that swarm's roster.
    /// </summary>
    public static string? ReadMember(AgyDisk disk, string coordinatorConv, string memberConv, string? ifNoneMatch = null, DateTime? at = null)
    {
        var now = at ?? DateTime.UtcNow;
        if (!AgyDisk.IsConversation(coordinatorConv) || !AgyDisk.IsConversation(memberConv)) return null;
        var roster = disk.Roster(coordinatorConv);
        if (roster == null) return null;
        var entry = roster.Members.FirstOrDefault(m => string.Equals(m.Conversation, memberConv, StringComparison.OrdinalIgnoreCase));
        if (entry == null) return null;

        var mStamp = disk.SwarmStamp(coordinatorConv, "members.json");
        var tStamp = disk.TranscriptStamp(entry.Conversation);
        string statKey = $"{mStamp.MtimeTicks}:{mStamp.Length}|{tStamp.MtimeTicks}:{tStamp.Length}";
        if (!string.IsNullOrEmpty(ifNoneMatch) && ifNoneMatch == statKey)
            return JsonSerializer.Serialize(new { unchanged = true, etag = statKey }, Json);

        var allSteps = disk.Steps(entry.Conversation);
        DateTime? mtime = tStamp.MtimeTicks > 0 ? new DateTime(tStamp.MtimeTicks, DateTimeKind.Utc) : null;
        var snap = AgySwarmReader.Inspect(entry, allSteps, now, mtime);
        string etag = snap.PendingFailure ? statKey + ":p" : statKey;
        if (!string.IsNullOrEmpty(ifNoneMatch) && ifNoneMatch == etag)
            return JsonSerializer.Serialize(new { unchanged = true, etag }, Json);

        var items = BuildMemberItems(allSteps, out int shownCount);
        return JsonSerializer.Serialize(new
        {
            unchanged = false,
            etag,
            member = new
            {
                name = entry.Name,
                conversation = entry.Conversation,
                role = entry.Role,
                model = entry.Model,
                workspaceMode = entry.WorkspaceMode,
                state = snap.State,
                activity = snap.Activity,
                steps = snap.Steps,
                failed = snap.Failed,
                failKind = snap.FailKind,
                failText = snap.FailText,
                killed = entry.Killed,
            },
            totalSteps = allSteps.Count,
            shownSteps = shownCount,
            items,
        }, Json);
    }

    static List<object> BuildMemberItems(IReadOnlyList<AgyStep> allSteps, out int shownSteps)
    {
        // Pair each tool-result GENERIC step with its preceding PLANNER_RESPONSE call, then keep the newest tail within budget.
        var built = new List<(object Item, Func<int> Size)>();
        var pendingCalls = new List<MemberCall>();
        int callCursor = 0;

        foreach (var step in allSteps)
        {
            if (step.Type == AgyStep.Outcome)
            {
                if (callCursor < pendingCalls.Count)
                {
                    var target = pendingCalls[callCursor++];
                    target.Status = step.Status;
                    string detail = step.Error.Length > 0 ? step.Error : step.Content;
                    target.Output = Clip(detail, MaxCallResult);
                }
                continue;
            }
            pendingCalls.Clear();
            callCursor = 0;

            string? ts = step.At?.ToString("O");
            switch (step.Type)
            {
                case AgyStep.UserInput:
                {
                    string text = ExtractUserRequest(step.Content);
                    if (text.Length == 0) break;
                    string clipped = Clip(text, MaxStepText);
                    int sz = clipped.Length + 64;
                    built.Add((new { kind = "user", index = step.Index, timestamp = ts, text = clipped }, () => sz));
                    break;
                }
                case AgyStep.System:
                {
                    string text = step.Content.Trim();
                    if (text.Length == 0) break;
                    string clipped = Clip(text, MaxStepText);
                    int sz = clipped.Length + 64;
                    built.Add((new { kind = "system", index = step.Index, timestamp = ts, text = clipped }, () => sz));
                    break;
                }
                case AgyStep.ErrorMessage:
                {
                    string text = step.Error.Length > 0 ? step.Error : step.Content;
                    string clipped = Clip(text.Length > 0 ? text : "Model error", MaxStepText);
                    int sz = clipped.Length + 64;
                    built.Add((new { kind = "error", index = step.Index, timestamp = ts, text = clipped }, () => sz));
                    break;
                }
                case AgyStep.Planner:
                {
                    string thinking = Clip(step.Thinking.Trim(), MaxStepText);
                    string content = Clip(step.Content.Trim(), MaxStepText);
                    var calls = new List<MemberCall>(step.Calls.Count);
                    foreach (var c in step.Calls)
                    {
                        var mc = new MemberCall(c.Name, AgySwarmReader.Described(c), PreviewArgs(c));
                        calls.Add(mc);
                        pendingCalls.Add(mc);
                    }
                    if (thinking.Length == 0 && content.Length == 0 && calls.Count == 0) break;
                    built.Add((new
                    {
                        kind = "planner",
                        index = step.Index,
                        timestamp = ts,
                        thinking,
                        gist = thinking.Length > 0 ? AgySwarmReader.Gist(thinking) : "",
                        content,
                        calls,
                    }, () => thinking.Length + content.Length + calls.Sum(c => c.Brief.Length + c.Args.Length + c.Output.Length + 64) + 64));
                    break;
                }
            }
        }

        var tail = new List<object>();
        int chars = 0;
        for (int i = built.Count - 1; i >= 0 && tail.Count < MaxMemberSteps; i--)
        {
            int nextSize = built[i].Size();
            if (tail.Count > 0 && chars + nextSize > MaxMemberPayloadChars) break;
            chars += nextSize;
            tail.Add(built[i].Item);
        }
        tail.Reverse();
        shownSteps = tail.Count;
        return tail;
    }

    sealed class MemberCall
    {
        public string Name { get; }
        public string Brief { get; }
        public string Args { get; }
        public string Status { get; set; } = "";
        public string Output { get; set; } = "";

        public MemberCall(string name, string brief, string args) => (Name, Brief, Args) = (name, brief, args);
    }

    static string PreviewArgs(AgyCall call)
    {
        if (call.Args.Count == 0) return "";
        var parts = new List<string>();
        foreach (var (k, v) in call.Args)
        {
            if (k is "toolSummary" or "toolAction" || v.Length == 0) continue;
            parts.Add($"{k}: {Clip(v, 300)}");
            if (parts.Count >= 4) break;
        }
        return string.Join("\n", parts);
    }

    static string ExtractUserRequest(string content)
    {
        if (string.IsNullOrWhiteSpace(content)) return "";
        var m = UserRequest.Match(content);
        return (m.Success ? m.Groups[1].Value : content).Trim();
    }

    static string Clip(string text, int max) =>
        text.Length <= max ? text : text[..max].TrimEnd() + "\n\n…";

    static object? ParsePlan(string? text)
    {
        if (string.IsNullOrWhiteSpace(text)) return null;
        try
        {
            using var doc = JsonDocument.Parse(text);
            var root = doc.RootElement;
            if (root.ValueKind != JsonValueKind.Object) return null;

            object? goal = null;
            if (root.TryGetProperty("goal", out var g) && g.ValueKind == JsonValueKind.Object)
            {
                string title = AgyPost.Said(g, "title");
                string line = AgyPost.Said(g, "line");
                if (title.Length > 0 || line.Length > 0) goal = new { title, line };
            }

            var tasks = new Dictionary<string, string>(StringComparer.Ordinal);
            if (root.TryGetProperty("tasks", out var t) && t.ValueKind == JsonValueKind.Object)
                foreach (var prop in t.EnumerateObject())
                    if (prop.Value.ValueKind == JsonValueKind.String && prop.Value.GetString() is { Length: > 0 } desc)
                        tasks[prop.Name] = desc;

            var threads = new List<object>();
            if (root.TryGetProperty("threads", out var th) && th.ValueKind == JsonValueKind.Array)
            {
                foreach (var item in th.EnumerateArray())
                {
                    if (item.ValueKind != JsonValueKind.Object) continue;
                    string id = AgyPost.Said(item, "id");
                    string title = AgyPost.Said(item, "title");
                    string tgoal = AgyPost.Said(item, "goal");
                    var members = new List<string>();
                    if (item.TryGetProperty("tasks", out var tm) && tm.ValueKind == JsonValueKind.Array)
                        foreach (var el in tm.EnumerateArray())
                            if (el.ValueKind == JsonValueKind.String && el.GetString() is { Length: > 0 } mName)
                                members.Add(mName);
                    if (title.Length > 0 || members.Count > 0)
                        threads.Add(new { id, title, goal = tgoal, tasks = members });
                }
            }

            if (goal == null && tasks.Count == 0 && threads.Count == 0) return null;
            return new { goal, tasks, threads };
        }
        catch (JsonException) { return null; }
    }

    /// <summary>Matches Antigravity's board mention rules (<c>@name</c>, copy prefix <c>@worker</c> for <c>worker-1</c>, and <c>@all</c>).</summary>
    internal static (List<string> Mentions, bool All) MentionsOf(string text, IReadOnlyList<string> names)
    {
        if (string.IsNullOrEmpty(text) || !text.Contains('@')) return (new List<string>(), false);
        string lower = text.ToLowerInvariant();
        var hit = new List<string>();
        foreach (string name in names)
            if (Named(lower, name.ToLowerInvariant())) hit.Add(name);
        return (hit, NamedToken(lower, "all"));
    }

    static bool Named(string lowerText, string lowerName)
    {
        if (NamedToken(lowerText, lowerName)) return true;
        var m = NameCopy.Match(lowerName);
        return m.Success && NamedToken(lowerText, m.Groups[1].Value);
    }

    static bool NamedToken(string lowerText, string lowerName)
    {
        if (lowerName.Length == 0) return false;
        for (int i = lowerText.IndexOf('@'); i >= 0; i = lowerText.IndexOf('@', i + 1))
        {
            if (i > 0 && IsNameChar(lowerText[i - 1])) continue;
            int start = i + 1;
            if (start + lowerName.Length > lowerText.Length) continue;
            if (!lowerText.AsSpan(start, lowerName.Length).SequenceEqual(lowerName)) continue;
            int end = start + lowerName.Length;
            if (end >= lowerText.Length || !IsNameChar(lowerText[end])) return true;
        }
        return false;
    }

    static bool IsNameChar(char c) => char.IsLetterOrDigit(c) || c == '_' || c == '-';
}
