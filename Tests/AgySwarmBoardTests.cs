using System.IO;
using System.Text;
using System.Text.Json;
using SessionDeck.Host;
using Xunit;

namespace SessionDeck.Tests;

public class AgySwarmBoardTests : IDisposable
{
    readonly string _root = Path.Combine(Path.GetTempPath(), "sd-swarm-board-" + Guid.NewGuid().ToString("N"));

    const string Coord = "a1a1a1a1-0000-4000-8000-000000000001";
    const string Parser = "b1b1b1b1-0000-4000-8000-000000000001";
    const string Docs = "b2b2b2b2-0000-4000-8000-000000000002";
    const string Verifier = "b3b3b3b3-0000-4000-8000-000000000003";
    const string Outsider = "e9e9e9e9-0000-4000-8000-000000000099";

    static readonly DateTime T0 = new(2026, 3, 4, 10, 0, 0, DateTimeKind.Utc);
    static readonly UTF8Encoding Utf8 = new(false);

    public void Dispose()
    {
        try { if (Directory.Exists(_root)) Directory.Delete(_root, true); } catch { }
    }

    string Kept(string conv, params string[] parts) => Path.Combine(new[] { _root, conv, ".system_generated" }.Concat(parts).ToArray());

    void WriteSwarmFile(string conv, string name, string content)
    {
        Directory.CreateDirectory(Kept(conv, "swarm"));
        File.WriteAllText(Kept(conv, "swarm", name), content, Utf8);
    }

    void WriteTranscript(string conv, params string[] lines)
    {
        Directory.CreateDirectory(Kept(conv, "logs"));
        File.WriteAllText(Kept(conv, "logs", "transcript.jsonl"), string.Join("\n", lines) + "\n", Utf8);
    }

    static string Step(object obj) => JsonSerializer.Serialize(obj);

    static Dictionary<string, object> Member(string conv, string role = "worker", string wake = "working", bool killed = false, string model = "gemini-3-pro", long lastRead = 0, string workspace = "inherit") => new()
    {
        ["conversation_id"] = conv,
        ["role"] = role,
        ["wake_mode"] = wake,
        ["killed"] = killed,
        ["model"] = model,
        ["last_read_seq"] = lastRead,
        ["workspace_mode"] = workspace,
    };

    [Fact]
    public void A_conversation_without_a_swarm_or_with_a_bad_id_reports_no_swarm()
    {
        var disk = new AgyDisk(_root);
        foreach (string id in new[] { Coord, "", "..", "..\\" + Coord, "not-a-uuid" })
        {
            using var doc = JsonDocument.Parse(AgySwarmBoard.ReadBoard(disk, id, at: T0));
            Assert.False(doc.RootElement.GetProperty("exists").GetBoolean());
            Assert.Equal("none", doc.RootElement.GetProperty("etag").GetString());
            Assert.Null(AgySwarmBoard.ReadMember(disk, id, Parser, at: T0));
        }
    }

    [Fact]
    public void ReadBoard_reads_plan_channels_mentions_done_members_and_etag_shortcuts()
    {
        WriteSwarmFile(Coord, "members.json", JsonSerializer.Serialize(new
        {
            title = "Parser rewrite",
            members = new Dictionary<string, object>
            {
                ["coordinator"] = Member(Coord, role: "coordinator", wake: "mentions", lastRead: 3),
                ["parser-1"] = Member(Parser, wake: "working", model: "gemini-4-neon", lastRead: 1, workspace: "share"),
                ["docs"] = Member(Docs, wake: "mentions", model: "claude-opus-5", lastRead: 3),
                ["old"] = Member(Verifier, wake: "mentions", killed: true, model: "gemini-3-flash", lastRead: 0),
            },
        }));
        WriteSwarmFile(Coord, "plan.json", JsonSerializer.Serialize(new
        {
            goal = new { title = "Rewrite parser", line = "Replace lexer and add docs." },
            tasks = new Dictionary<string, string> { ["parser-1"] = "Implement lexer", ["docs"] = "Document grammar" },
            threads = new[]
            {
                new { id = "t-core", title = "Core", goal = "Lexer + docs", tasks = new[] { "parser-1", "docs" } },
            },
        }));
        WriteSwarmFile(Coord, "board.jsonl", string.Join("\n", new[]
        {
            JsonSerializer.Serialize(new { seq = 1, agent = "coordinator", kind = "brief", channel = "main", text = "@parser take src/lexer.cs", time = "2026-03-04 11:00:00" }),
            JsonSerializer.Serialize(new { seq = 2, agent = "coordinator", kind = "control", channel = "parser", text = "", control = new { op = "create", channel = "parser" }, time = "2026-03-04 11:00:30" }),
            JsonSerializer.Serialize(new { seq = 3, agent = "docs", kind = "post", channel = "parser", text = "@coordinator [done] Docs updated for @all", time = "2026-03-04 11:01:00" }),
        }) + "\n");

        WriteTranscript(Parser,
            Step(new { step_index = 0, type = "USER_INPUT", created_at = "2026-03-04T10:00:01Z", content = "<USER_REQUEST>Build lexer</USER_REQUEST>" }),
            Step(new { step_index = 1, type = "PLANNER_RESPONSE", created_at = "2026-03-04T10:00:05Z", thinking = "**Testing tokens**", content = "", tool_calls = new[] { new { name = "run_command", args = new { toolSummary = "\"Run lexer tests\"" } } } }));
        WriteTranscript(Docs,
            Step(new { step_index = 0, type = "PLANNER_RESPONSE", created_at = "2026-03-04T10:00:02Z", content = "Done.", tool_calls = Array.Empty<object>() }));

        var disk = new AgyDisk(_root);
        using var doc = JsonDocument.Parse(AgySwarmBoard.ReadBoard(disk, Coord, at: T0));
        var root = doc.RootElement;
        Assert.True(root.GetProperty("exists").GetBoolean());
        Assert.False(root.GetProperty("unchanged").GetBoolean());
        Assert.Equal("Parser rewrite", root.GetProperty("title").GetString());
        Assert.Equal(3, root.GetProperty("head").GetInt64());
        Assert.Equal(new[] { "main", "parser" }, root.GetProperty("channels").EnumerateArray().Select(e => e.GetString()).ToArray());
        Assert.Equal("Rewrite parser", root.GetProperty("plan").GetProperty("goal").GetProperty("title").GetString());

        // Control message is excluded; mentions support copy-prefix (@parser -> parser-1) and @all.
        var posts = root.GetProperty("posts").EnumerateArray().ToList();
        Assert.Equal(2, posts.Count);
        Assert.Equal(new[] { "parser-1" }, posts[0].GetProperty("mentions").EnumerateArray().Select(e => e.GetString()).ToArray());
        Assert.False(posts[0].GetProperty("all").GetBoolean());
        Assert.True(posts[1].GetProperty("all").GetBoolean());
        Assert.Equal("parser", posts[1].GetProperty("channel").GetString());

        var members = root.GetProperty("members").EnumerateArray().ToDictionary(m => m.GetProperty("name").GetString()!);
        Assert.Equal("working", members["parser-1"].GetProperty("state").GetString());
        Assert.Equal("Run lexer tests", members["parser-1"].GetProperty("activity").GetString());
        Assert.Equal("share", members["parser-1"].GetProperty("workspaceMode").GetString());
        Assert.Equal(2, members["parser-1"].GetProperty("unread").GetInt64());
        Assert.False(members["parser-1"].GetProperty("done").GetBoolean());

        Assert.Equal("waiting", members["docs"].GetProperty("state").GetString());
        Assert.True(members["docs"].GetProperty("done").GetBoolean());
        Assert.Equal(1, members["docs"].GetProperty("posts").GetInt32());

        Assert.Equal("killed", members["old"].GetProperty("state").GetString());
        Assert.Equal(0, members["old"].GetProperty("unread").GetInt64());

        // Matching etag returns unchanged without reparsing.
        string etag = root.GetProperty("etag").GetString()!;
        using var same = JsonDocument.Parse(AgySwarmBoard.ReadBoard(disk, Coord, etag, T0.AddSeconds(5)));
        Assert.True(same.RootElement.GetProperty("unchanged").GetBoolean());

        // Appending a post invalidates etag and returns the new post.
        File.AppendAllText(Kept(Coord, "swarm", "board.jsonl"),
            JsonSerializer.Serialize(new { seq = 4, agent = "parser-1", text = "tests green", time = "2026-03-04 11:02:00" }) + "\n", Utf8);
        using var updated = JsonDocument.Parse(AgySwarmBoard.ReadBoard(disk, Coord, etag, T0.AddSeconds(10)));
        Assert.False(updated.RootElement.GetProperty("unchanged").GetBoolean());
        Assert.Equal(4, updated.RootElement.GetProperty("head").GetInt64());
        Assert.Equal(3, updated.RootElement.GetProperty("posts").GetArrayLength());
    }

    [Fact]
    public void A_tool_error_waits_for_settle_before_marking_failed_and_never_sticks_on_etag()
    {
        WriteSwarmFile(Coord, "members.json", JsonSerializer.Serialize(new
        {
            title = "Error check",
            members = new Dictionary<string, object>
            {
                ["worker"] = Member(Parser),
                ["quota"] = Member(Docs),
            },
        }));
        WriteTranscript(Parser,
            Step(new { step_index = 0, type = "PLANNER_RESPONSE", created_at = "2026-03-04T10:00:00Z", tool_calls = new[] { new { name = "run_command", args = new { toolSummary = "\"Build\"" } } } }),
            Step(new { step_index = 1, type = "GENERIC", created_at = "2026-03-04T10:00:05Z", status = "ERROR", error = "exit code 1" }));
        WriteTranscript(Docs,
            Step(new { step_index = 0, type = "ERROR_MESSAGE", created_at = "2026-03-04T10:00:02Z", error = "429 RESOURCE_EXHAUSTED quota exceeded" }));

        var disk = new AgyDisk(_root);
        // At +30s: model error is failed immediately (quota), tool error is still pending settle.
        using var early = JsonDocument.Parse(AgySwarmBoard.ReadBoard(disk, Coord, at: T0.AddSeconds(30)));
        var earlyMembers = early.RootElement.GetProperty("members").EnumerateArray().ToDictionary(m => m.GetProperty("name").GetString()!);
        Assert.True(earlyMembers["quota"].GetProperty("failed").GetBoolean());
        Assert.Equal("quota", earlyMembers["quota"].GetProperty("failKind").GetString());
        Assert.False(earlyMembers["worker"].GetProperty("failed").GetBoolean());
        string pendingEtag = early.RootElement.GetProperty("etag").GetString()!;
        Assert.EndsWith(":p", pendingEtag);

        // At +70s with the pending etag: settles to failed without any file change.
        using var settled = JsonDocument.Parse(AgySwarmBoard.ReadBoard(disk, Coord, pendingEtag, T0.AddSeconds(70)));
        Assert.False(settled.RootElement.GetProperty("unchanged").GetBoolean());
        var settledMembers = settled.RootElement.GetProperty("members").EnumerateArray().ToDictionary(m => m.GetProperty("name").GetString()!);
        Assert.True(settledMembers["worker"].GetProperty("failed").GetBoolean());
        Assert.Equal("error", settledMembers["worker"].GetProperty("failKind").GetString());
        Assert.Equal("exit code 1", settledMembers["worker"].GetProperty("failText").GetString());
        Assert.DoesNotContain(":p", settled.RootElement.GetProperty("etag").GetString()!);
    }

    [Fact]
    public void ReadMember_returns_paired_transcript_steps_for_roster_members_and_refuses_outsiders()
    {
        WriteSwarmFile(Coord, "members.json", JsonSerializer.Serialize(new
        {
            title = "Member inspect",
            members = new Dictionary<string, object> { ["parser"] = Member(Parser, model: "gemini-4-neon") },
        }));
        WriteTranscript(Parser,
            Step(new { step_index = 0, type = "USER_INPUT", created_at = "2026-03-04T10:00:00Z", content = "Header\n<USER_REQUEST>\nFix lexer.cs\n</USER_REQUEST>\nFooter" }),
            Step(new { step_index = 1, type = "PLANNER_RESPONSE", created_at = "2026-03-04T10:00:05Z", thinking = "**Checking lexer**\nDetails.", content = "", tool_calls = new[] { new { name = "read_file", args = new { Path = "\"C:/repo/lexer.cs\"" } } } }),
            Step(new { step_index = 2, type = "GENERIC", created_at = "2026-03-04T10:00:06Z", status = "DONE", content = "line 1\nline 2" }),
            Step(new { step_index = 3, type = "PLANNER_RESPONSE", created_at = "2026-03-04T10:00:10Z", thinking = "", content = "Fixed it.", tool_calls = Array.Empty<object>() }));
        WriteTranscript(Outsider,
            Step(new { step_index = 0, type = "USER_INPUT", created_at = "2026-03-04T10:00:00Z", content = "secret conversation" }));

        var disk = new AgyDisk(_root);
        Assert.Null(AgySwarmBoard.ReadMember(disk, Coord, Outsider, at: T0));

        string? json = AgySwarmBoard.ReadMember(disk, Coord, Parser, at: T0);
        Assert.NotNull(json);
        using var doc = JsonDocument.Parse(json!);
        var root = doc.RootElement;
        Assert.False(root.GetProperty("unchanged").GetBoolean());
        Assert.Equal("parser", root.GetProperty("member").GetProperty("name").GetString());
        Assert.Equal("waiting", root.GetProperty("member").GetProperty("state").GetString());
        var items = root.GetProperty("items").EnumerateArray().ToList();
        Assert.Equal(3, items.Count);
        Assert.Equal("Fix lexer.cs", items[0].GetProperty("text").GetString());
        Assert.Equal("Checking lexer", items[1].GetProperty("gist").GetString());
        var call = items[1].GetProperty("calls")[0];
        Assert.Equal("Read lexer.cs", call.GetProperty("brief").GetString());
        Assert.Equal("DONE", call.GetProperty("status").GetString());
        Assert.Equal("line 1\nline 2", call.GetProperty("output").GetString());
        Assert.Equal("Fixed it.", items[2].GetProperty("content").GetString());

        string etag = root.GetProperty("etag").GetString()!;
        using var same = JsonDocument.Parse(AgySwarmBoard.ReadMember(disk, Coord, Parser, etag, T0.AddSeconds(5))!);
        Assert.True(same.RootElement.GetProperty("unchanged").GetBoolean());
    }

    [Fact]
    public void DeckBrowser_swarm_routes_serve_board_and_member_and_reject_unknown_members()
    {
        WriteSwarmFile(Coord, "members.json", JsonSerializer.Serialize(new
        {
            title = "Route check",
            members = new Dictionary<string, object> { ["parser"] = Member(Parser) },
        }));
        WriteTranscript(Parser,
            Step(new { step_index = 0, type = "PLANNER_RESPONSE", created_at = "2026-03-04T10:00:00Z", content = "Hi.", tool_calls = Array.Empty<object>() }));

        var disk = new AgyDisk(_root);
        Assert.Null(DeckBrowser.TrySwarmRoute(disk, new Uri("https://sessiondeck.local/deck.html"), T0));

        var board = DeckBrowser.TrySwarmRoute(disk, new Uri($"https://sessiondeck.local/api/swarm?conversation={Coord}"), T0);
        Assert.NotNull(board);
        Assert.Equal(200, board!.Value.Status);
        Assert.Contains("Route check", board.Value.Body);

        var okMember = DeckBrowser.TrySwarmRoute(disk, new Uri($"https://sessiondeck.local/api/swarm/member?conversation={Coord}&member={Parser}"), T0);
        Assert.Equal(200, okMember!.Value.Status);
        Assert.Contains("Hi.", okMember.Value.Body);

        var badMember = DeckBrowser.TrySwarmRoute(disk, new Uri($"https://sessiondeck.local/api/swarm/member?conversation={Coord}&member={Outsider}"), T0);
        Assert.Equal(404, badMember!.Value.Status);
    }

    [Fact]
    public void ReadMember_caps_payload_including_attached_tool_outputs()
    {
        WriteSwarmFile(Coord, "members.json", JsonSerializer.Serialize(new
        {
            title = "Large transcript",
            members = new Dictionary<string, object> { ["parser"] = Member(Parser) },
        }));
        var lines = new List<string>();
        string big = new('x', 5000);
        for (int i = 0; i < 120; i++)
        {
            lines.Add(Step(new { step_index = i * 2, type = "PLANNER_RESPONSE", created_at = "2026-03-04T10:00:00Z", tool_calls = new[] { new { name = "run_command", args = new { toolSummary = "\"Check\"" } } } }));
            lines.Add(Step(new { step_index = i * 2 + 1, type = "GENERIC", created_at = "2026-03-04T10:00:01Z", status = "DONE", content = big }));
        }
        WriteTranscript(Parser, lines.ToArray());

        string? json = AgySwarmBoard.ReadMember(new AgyDisk(_root), Coord, Parser, at: T0);
        Assert.NotNull(json);
        Assert.True(json!.Length < 320 * 1024, $"Expected bounded payload, got {json.Length} bytes");
        using var doc = JsonDocument.Parse(json);
        Assert.True(doc.RootElement.GetProperty("shownSteps").GetInt32() < 120);
    }
}
