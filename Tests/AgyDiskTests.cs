using System.IO;
using System.Text;
using System.Text.Json;
using SessionDeck.Host;
using Xunit;

namespace SessionDeck.Tests;

/// <summary>What Antigravity keeps on disk about a conversation, in the shapes it was measured to write (1.5.13), with made-up content.</summary>
public class AgyDiskTests : IDisposable
{
    const string Talk = "11111111-2222-4333-8444-555555555555", Helper = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee", Other = "99999999-8888-4777-8666-555555555555";
    readonly string _root = Path.Combine(Path.GetTempPath(), "sd-agydisk-" + Guid.NewGuid().ToString("N"));

    public void Dispose()
    {
        try { Directory.Delete(_root, true); } catch (IOException) { }
    }

    string Kept(string conversation, params string[] under) => Path.Combine(new[] { _root, conversation, ".system_generated" }.Concat(under).ToArray());

    void Transcript(string conversation, string text)
    {
        Directory.CreateDirectory(Kept(conversation, "logs"));
        File.WriteAllText(Kept(conversation, "logs", "transcript.jsonl"), text, new UTF8Encoding(false));
    }

    internal static string Asked(int index, string at, string words) =>
        JsonSerializer.Serialize(new { step_index = index, source = "USER_EXPLICIT", type = "USER_INPUT", status = "DONE", created_at = at, content = "<USER_REQUEST>\n" + words + "\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nThe current local time is: somewhen.\n</ADDITIONAL_METADATA>" });

    internal static string Planned(int index, string at, string content = "", string thinking = "", params (string Name, string Arg, string Value)[] calls)
    {
        var step = new Dictionary<string, object?> { ["step_index"] = index, ["source"] = "MODEL", ["type"] = "PLANNER_RESPONSE", ["status"] = "DONE", ["created_at"] = at, ["model"] = "some-model" };
        if (thinking.Length > 0) step["thinking"] = thinking;
        if (content.Length > 0) step["content"] = content;
        if (calls.Length > 0) step["tool_calls"] = calls.Select(c => new { name = c.Name, args = new Dictionary<string, string> { [c.Arg] = c.Value } }).ToArray();
        return JsonSerializer.Serialize(step);
    }

    internal static string Calling(int index, string at, string name, params (string Arg, string Value)[] args) =>
        JsonSerializer.Serialize(new Dictionary<string, object?> { ["step_index"] = index, ["source"] = "MODEL", ["type"] = "PLANNER_RESPONSE", ["status"] = "DONE", ["created_at"] = at, ["model"] = "some-model", ["tool_calls"] = new[] { new { name, args = args.ToDictionary(a => a.Arg, a => a.Value) } } });

    internal static string Outcome(int index, string at, string content, string status = "DONE") =>
        JsonSerializer.Serialize(new { step_index = index, source = "MODEL", type = "GENERIC", status, created_at = at, content });

    internal static string Notice(int index, string at, string content) =>
        JsonSerializer.Serialize(new { step_index = index, source = "SYSTEM", type = "SYSTEM_MESSAGE", status = "DONE", created_at = at, content });

    // ---- a step ----

    [Fact]
    public void A_step_is_read_with_its_time_its_words_and_its_calls()
    {
        var asked = AgyStep.Parse(Encoding.UTF8.GetBytes(Asked(0, "2026-03-04T10:00:05Z", "count the files")))!;
        Assert.Equal((0, AgyStep.UserInput, new DateTime(2026, 3, 4, 10, 0, 5, DateTimeKind.Utc)), (asked.Index, asked.Type, asked.At!.Value));
        Assert.Equal(DateTimeKind.Utc, asked.At.Value.Kind);
        Assert.Contains("count the files", asked.Content);

        // An argument is written as JSON inside a string; one that is not is taken as it stands.
        var planned = AgyStep.Parse(Encoding.UTF8.GetBytes(Planned(1, "2026-03-04T10:00:06Z", thinking: "I will list them.", calls: new[] { ("run_command", "CommandLine", "\"dir /b\""), ("view_file", "AbsolutePath", "C:\\x.txt") })))!;
        Assert.Equal(("I will list them.", ""), (planned.Thinking, planned.Content));
        Assert.Equal(new[] { ("run_command", "dir /b"), ("view_file", "C:\\x.txt") }, planned.Calls.Select(c => (c.Name, c.Args.Values.Single())));
    }

    [Theory]
    [InlineData("")]
    [InlineData("not json")]
    [InlineData("[1,2]")]
    [InlineData("{\"step_index\":3}")]
    [InlineData("{\"type\":7}")]
    public void What_is_not_a_step_is_none(string line) => Assert.Null(AgyStep.Parse(Encoding.UTF8.GetBytes(line)));

    [Fact]
    public void A_step_with_no_time_that_reads_has_none()
    {
        Assert.Null(AgyStep.Parse(Encoding.UTF8.GetBytes("{\"type\":\"GENERIC\",\"created_at\":\"lately\"}"))!.At);
        Assert.Equal(-1, AgyStep.Parse(Encoding.UTF8.GetBytes("{\"type\":\"GENERIC\"}"))!.Index);
    }

    // ---- the transcript ----

    [Fact]
    public void A_transcript_is_read_a_whole_line_at_a_time_from_where_the_last_look_ended()
    {
        var disk = new AgyDisk(_root);
        string first = Asked(0, "2026-03-04T10:00:05Z", "hello") + "\n", second = Planned(1, "2026-03-04T10:00:06Z", "hi") + "\n", third = Planned(2, "2026-03-04T10:00:09Z", "still here");
        Transcript(Talk, first + second + third[..20]);
        long at = 0;
        Assert.Equal(new[] { 0, 1 }, disk.Since(Talk, ref at).Select(s => s.Index));
        Assert.Equal(Encoding.UTF8.GetByteCount(first + second), at);
        // Nothing more is whole yet.
        Assert.Empty(disk.Since(Talk, ref at));
        Assert.Equal(Encoding.UTF8.GetByteCount(first + second), at);

        Transcript(Talk, first + second + third + "\n");
        Assert.Equal(new[] { 2 }, disk.Since(Talk, ref at).Select(s => s.Index));
        Assert.Empty(disk.Since(Talk, ref at));
        Assert.Equal(new[] { 0, 1, 2 }, disk.Steps(Talk).Select(s => s.Index));
    }

    [Fact]
    public void A_line_that_is_not_a_step_is_passed_over_and_the_rest_is_read()
    {
        Transcript(Talk, Asked(0, "2026-03-04T10:00:05Z", "hello") + "\nnot a step\n" + Planned(2, "2026-03-04T10:00:06Z", "hi") + "\n");
        Assert.Equal(new[] { 0, 2 }, new AgyDisk(_root).Steps(Talk).Select(s => s.Index));
    }

    [Theory]
    [InlineData("..")]
    [InlineData(@"..\" + Talk)]
    [InlineData("C:")]
    [InlineData("")]
    [InlineData("ses_e2ae77411ffe3oE5bZaI08qWmI")]
    public void Only_a_conversation_id_is_ever_made_into_a_path(string id)
    {
        // A transcript sits where each of these would lead, were it followed.
        Transcript(Talk, Asked(0, "2026-03-04T10:00:05Z", "hello") + "\n");
        Directory.CreateDirectory(Path.Combine(_root, ".system_generated", "logs"));
        File.Copy(Kept(Talk, "logs", "transcript.jsonl"), Path.Combine(_root, ".system_generated", "logs", "transcript.jsonl"));
        foreach (string folder in new[] { Path.Combine(_root, ".system_generated", "subagents"), Kept(Talk, "subagents") })
        {
            Directory.CreateDirectory(folder);
            File.WriteAllText(Path.Combine(folder, Helper + ".json"), "{\"conversationId\":\"" + Helper + "\", \"state\":\"SUBAGENT_STATE_ALIVE\", \"spawnStepIndex\":1}");
        }
        var disk = new AgyDisk(Path.Combine(_root, Talk));
        Assert.Empty(disk.Steps(id));
        Assert.Empty(disk.Subagents(id));
        Assert.False(AgyDisk.IsConversation(id));
    }

    [Fact]
    public void A_conversation_with_nothing_on_disk_has_no_steps_and_no_subagents()
    {
        var disk = new AgyDisk(_root);
        Assert.Empty(disk.Steps(Talk));
        Assert.Empty(disk.Subagents(Talk));
        Assert.Empty(new AgyDisk(Path.Combine(_root, "nowhere")).Steps(Talk));
    }

    // ---- subagents ----

    [Fact]
    public void Subagents_are_the_ones_the_conversation_started_in_the_order_it_started_them()
    {
        Directory.CreateDirectory(Kept(Talk, "subagents"));
        string Entry(string id, string role, int spawn, string state = "SUBAGENT_STATE_ALIVE") =>
            "{\"conversationId\":\"" + id + "\", \"subagentDescriptor\":{\"typeName\":\"self\", \"role\":\"" + role + "\"}, \"state\":\"" + state + "\", \"spawnStepIndex\":" + spawn + ", \"workspaceUris\":[\"file:///C:/somewhere\"]}";
        File.WriteAllText(Kept(Talk, "subagents", Other + ".json"), Entry(Other, "Second", 9, "SUBAGENT_STATE_KILLED"));
        File.WriteAllText(Kept(Talk, "subagents", Helper + ".json"), Entry(Helper, "First", 2));
        File.WriteAllText(Kept(Talk, "subagents", "half.json"), "{\"conversationId\":\"" + Helper);
        File.WriteAllText(Kept(Talk, "subagents", "elsewhere.json"), Entry("..\\\\..\\\\x", "Nobody", 1));
        File.WriteAllText(Kept(Talk, "subagents", "notes.txt"), "not one");

        var found = new AgyDisk(_root).Subagents(Talk);
        Assert.Equal(new[] { (Helper, "First", "self", "SUBAGENT_STATE_ALIVE", 2), (Other, "Second", "self", "SUBAGENT_STATE_KILLED", 9) }, found.Select(s => (s.Id, s.Role, s.TypeName, s.State, s.SpawnStep)));
    }

    // ---- what the subagents write, a look at a time ----

    void Subagent(string conversation, string id, string role, int spawn, string state = "SUBAGENT_STATE_ALIVE")
    {
        Directory.CreateDirectory(Kept(conversation, "subagents"));
        File.WriteAllText(Kept(conversation, "subagents", id + ".json"),
            "{\"conversationId\":\"" + id + "\", \"subagentDescriptor\":{\"typeName\":\"self\", \"role\":\"" + role + "\"}, \"state\":\"" + state + "\", \"spawnStepIndex\":" + spawn + "}");
    }

    [Fact]
    public void A_subagent_that_appears_while_watching_is_told_of_once_and_then_only_what_it_writes()
    {
        var watch = new AgyWatch(new AgyDisk(_root));
        Transcript(Talk, Asked(0, "2026-03-04T10:00:05Z", "delegate") + "\n");
        // The first look at a conversation finds what is there and says nothing.
        Assert.Null(watch.Look(Talk));
        Assert.Null(watch.Look(Talk));

        Subagent(Talk, Helper, "File Lister", 2);
        Transcript(Helper, Notice(0, "2026-03-04T10:00:06Z", "your task") + "\n");
        var appeared = watch.Look(Talk)!;
        Assert.Equal(Talk, appeared.Conversation);
        var one = appeared.Subagents.Single();
        Assert.Equal((Helper, "File Lister", "SUBAGENT_STATE_ALIVE", 2, 1), (one.Subagent.Id, one.Subagent.Role, one.Subagent.State, one.Subagent.SpawnStep, one.Steps.Count));
        Assert.Null(watch.Look(Talk));

        // A step, when it is whole; never one already told of.
        string step = Planned(1, "2026-03-04T10:00:08Z", "Working.");
        File.AppendAllText(Kept(Helper, "logs", "transcript.jsonl"), step[..15]);
        Assert.Null(watch.Look(Talk));
        File.AppendAllText(Kept(Helper, "logs", "transcript.jsonl"), step[15..] + "\n");
        Assert.Equal(new[] { 1 }, watch.Look(Talk)!.Subagents.Single().Steps.Select(s => s.Index));
        Assert.Null(watch.Look(Talk));

        // Its file says something else of it: told, with nothing new written.
        Subagent(Talk, Helper, "File Lister", 2, "SUBAGENT_STATE_KILLED");
        var killed = watch.Look(Talk)!.Subagents.Single();
        Assert.Equal(("SUBAGENT_STATE_KILLED", 0), (killed.Subagent.State, killed.Steps.Count));
        Assert.Null(watch.Look(Talk));
    }

    [Fact]
    public void Subagents_already_there_at_the_first_look_belong_to_an_earlier_process_and_are_left_alone()
    {
        // Measured: a subagent's file still says it is alive after the process that ran it has gone.
        Subagent(Talk, Helper, "File Lister", 2);
        Transcript(Helper, Notice(0, "2026-03-04T10:00:06Z", "your task") + "\n");
        var watch = new AgyWatch(new AgyDisk(_root));
        Assert.Null(watch.Look(Talk));
        File.AppendAllText(Kept(Helper, "logs", "transcript.jsonl"), Planned(1, "2026-03-04T10:00:08Z", "Working.") + "\n");
        Assert.Null(watch.Look(Talk));
        // One started now is followed, beside it.
        Subagent(Talk, Other, "Second", 9);
        Assert.Equal(Other, watch.Look(Talk)!.Subagents.Single().Subagent.Id);

        // Another conversation is looked at afresh; coming back to the first, so is it.
        const string Elsewhere = "12121212-3434-4565-8787-909090909090";
        Subagent(Elsewhere, Other, "Second", 1);
        Assert.Null(watch.Look(Elsewhere));
        Assert.Null(watch.Look(Talk));
        Assert.Null(watch.Look(Talk));
        Assert.Null(watch.Look("not a conversation"));
        Assert.Null(watch.Look(""));
    }

    // ---- a swarm, in the shapes Antigravity 1.5.13 was seen to write them (made-up content) ----

    const string Parser = "c1c1c1c1-0000-4000-8000-000000000001", Docs = "c2c2c2c2-0000-4000-8000-000000000002", Verifier = "c3c3c3c3-0000-4000-8000-000000000003";
    static readonly DateTime S0 = new(2026, 3, 4, 10, 0, 0, DateTimeKind.Utc);

    internal static Dictionary<string, object> Member(string conversation, string role = "worker", string wake = "working", bool killed = false, string desired = "RUNNING") => new()
    {
        ["conversation_id"] = conversation, ["role"] = role, ["desired_state"] = desired, ["desired_model"] = "some-model", ["applied_model"] = "some-model",
        ["workspace_mode"] = "inherit", ["phase"] = "RUNNING", ["wake_mode"] = wake, ["wait_since"] = 0, ["last_read_seq"] = 0, ["last_nudged_seq"] = 0,
        ["last_park_blocked_seq"] = 0, ["killed"] = killed, ["model"] = "some-model",
    };

    void Roster(string coordinator, string title, params (string Name, Dictionary<string, object> Member)[] members)
    {
        Directory.CreateDirectory(Kept(coordinator, "swarm"));
        File.WriteAllText(Kept(coordinator, "swarm", "members.json"), JsonSerializer.Serialize(new { title, members = members.ToDictionary(m => m.Name, m => m.Member) }), new UTF8Encoding(false));
    }

    void Board(string coordinator, string text)
    {
        Directory.CreateDirectory(Kept(coordinator, "swarm"));
        File.WriteAllText(Kept(coordinator, "swarm", "board.jsonl"), text, new UTF8Encoding(false));
    }

    internal static string Post(long seq, string agent, string text, string time) =>
        JsonSerializer.Serialize(new { seq, agent, text, time, kind = "post", request_id = "00000000-0000-4000-8000-0000000000" + seq.ToString("00") });

    static DateTime LocalBoardTime(int hour, int minute, int second) => new DateTime(2026, 3, 4, hour, minute, second, DateTimeKind.Local).ToUniversalTime();

    void Coordinated(params (string Name, Dictionary<string, object> Member)[] workers)
    {
        Transcript(Talk, Asked(0, "2026-03-04T10:00:05Z", "start a swarm") + "\n");
        Roster(Talk, "Made-up swarm", new[] { ("coordinator", Member(Talk, role: "coordinator", wake: "mentions")) }.Concat(workers).ToArray());
    }

    [Fact]
    public void A_swarms_posts_are_told_of_once_each_in_order_from_the_first_look_and_one_half_written_waits()
    {
        Coordinated(("parser", Member(Parser)));
        Board(Talk, Post(1, "coordinator", "**Brief**\nparse it", "2026-03-04 11:00:05") + "\n" + Post(2, "parser", "on it", "2026-03-04 11:01:00") + "\n");
        var watch = new AgyWatch(new AgyDisk(_root));
        // The first look at a conversation already says what is on its board: nothing there is anyone else's to tell.
        var first = watch.Look(Talk, S0)!.Swarm!;
        Assert.Equal(new[] { (1L, "coordinator", "**Brief**\nparse it"), (2L, "parser", "on it") }, first.Posts.Select(p => (p.Seq, p.Agent, p.Text)));
        Assert.Equal(LocalBoardTime(11, 0, 5), first.Posts[0].At);
        Assert.Equal(DateTimeKind.Utc, first.Posts[0].At!.Value.Kind);
        Assert.Null(watch.Look(Talk, S0.AddSeconds(1)));

        string third = Post(3, "coordinator", "@parser next", "2026-03-04 11:02:00");
        File.AppendAllText(Kept(Talk, "swarm", "board.jsonl"), third[..20]);
        Assert.Null(watch.Look(Talk, S0.AddSeconds(2)));
        File.AppendAllText(Kept(Talk, "swarm", "board.jsonl"), third[20..] + "\n");
        var next = watch.Look(Talk, S0.AddSeconds(3))!.Swarm!;
        Assert.Equal(new[] { 3L }, next.Posts.Select(p => p.Seq));
        Assert.Null(next.Members);

        // A board written again, shorter than what was read of it, is read again from the start and tells nothing twice.
        Board(Talk, Post(1, "coordinator", "x", "2026-03-04 11:00:05") + "\n" + Post(3, "coordinator", "y", "2026-03-04 11:02:00") + "\n");
        Assert.Null(watch.Look(Talk, S0.AddSeconds(4)));
        File.AppendAllText(Kept(Talk, "swarm", "board.jsonl"), Post(4, "parser", "z", "2026-03-04 11:03:00") + "\n");
        Assert.Equal(new[] { 4L }, watch.Look(Talk, S0.AddSeconds(5))!.Swarm!.Posts.Select(p => p.Seq));
        // Read whole, for a conversation reopened, it is every post.
        Assert.Equal(new[] { 1L, 3L, 4L }, new AgyDisk(_root).Swarm(Talk)!.Posts.Select(p => p.Seq));
    }

    [Fact]
    public void A_swarms_roster_leaves_the_coordinator_out_and_is_told_of_only_when_what_it_shows_changes()
    {
        Coordinated(("parser", Member(Parser)), ("docs", Member(Docs, wake: "mentions")), ("lead", Member(Verifier, role: "coordinator")));
        Transcript(Parser, Notice(0, "2026-03-04T10:00:06Z", "your brief") + "\n");
        var watch = new AgyWatch(new AgyDisk(_root));
        var roster = watch.Look(Talk, S0)!.Swarm!;
        Assert.Equal("Made-up swarm", roster.Title);
        Assert.Empty(roster.Posts);
        Assert.Equal(new[] { ("docs", "worker", "waiting", 0), ("parser", "worker", "working", 1) }, roster.Members!.Select(m => (m.Name, m.Role, m.State, m.Steps)));
        Assert.Null(watch.Look(Talk, S0.AddSeconds(1)));

        File.AppendAllText(Kept(Parser, "logs", "transcript.jsonl"), Planned(1, "2026-03-04T10:00:09Z", thinking: "**Reading the grammar**", calls: new[] { ("run_command", "toolSummary", "\"Print the grammar\"") }) + "\n");
        var moved = watch.Look(Talk, S0.AddSeconds(2))!.Swarm!.Members!.Single(m => m.Name == "parser");
        Assert.Equal(("working", "Print the grammar", 2), (moved.State, moved.Activity, moved.Steps));
        // A thought with no call, and the turn going on after it: what the thought is about.
        File.AppendAllText(Kept(Parser, "logs", "transcript.jsonl"), Outcome(2, "2026-03-04T10:00:10Z", "grammar") + "\n"
            + Planned(3, "2026-03-04T10:00:11Z", thinking: "Weighing it.\n\n**Choosing a parser**\n\nRecursive descent fits.") + "\n" + Notice(4, "2026-03-04T10:00:12Z", "a task ended") + "\n");
        var thinking = watch.Look(Talk, S0.AddSeconds(3))!.Swarm!.Members!.Single(m => m.Name == "parser");
        Assert.Equal(("working", "Choosing a parser", 5), (thinking.State, thinking.Activity, thinking.Steps));
        Assert.Null(watch.Look(Talk, S0.AddSeconds(4)));
    }

    [Fact]
    public void A_member_is_working_until_its_run_stops_on_a_reply_or_on_a_wait_that_is_done()
    {
        string Steps(params string[] lines) => string.Join("\n", lines) + "\n";
        const string Replier = "d1d1d1d1-0000-4000-8000-000000000001", Parked = "d2d2d2d2-0000-4000-8000-000000000002", Background = "d3d3d3d3-0000-4000-8000-000000000003",
            StillWaiting = "d4d4d4d4-0000-4000-8000-000000000004", Busy = "d5d5d5d5-0000-4000-8000-000000000005", Woken = "d6d6d6d6-0000-4000-8000-000000000006",
            Failing = "d7d7d7d7-0000-4000-8000-000000000007", Erred = "d8d8d8d8-0000-4000-8000-000000000008";
        Transcript(Replier, Steps(Notice(0, "2026-03-04T10:00:00Z", "brief"), Planned(1, "2026-03-04T10:00:01Z", calls: new[] { ("run_command", "CommandLine", "\"build\"") }),
            Outcome(2, "2026-03-04T10:00:02Z", "ok"), Planned(3, "2026-03-04T10:00:03Z", "Built.")));
        Transcript(Parked, Steps(Notice(0, "2026-03-04T10:00:00Z", "brief"), Planned(1, "2026-03-04T10:00:01Z", calls: new[] { ("swarm_wait", "since", "\"2\"") }),
            Outcome(2, "2026-03-04T10:00:02Z", "woken")));
        // A command sent to the background in the batch is logged RUNNING and does not hold the turn; the wait's own result does.
        Transcript(Background, Steps(Planned(0, "2026-03-04T10:00:01Z", calls: new[] { ("run_command", "toolSummary", "\"Serve the docs\""), ("swarm_wait", "since", "\"2\"") }),
            Outcome(1, "2026-03-04T10:00:02Z", "started", "RUNNING"), Outcome(2, "2026-03-04T10:00:03Z", "woken")));
        Transcript(StillWaiting, Steps(Planned(0, "2026-03-04T10:00:01Z", calls: new[] { ("run_command", "toolSummary", "\"Serve the docs\""), ("swarm_wait", "since", "\"2\"") }),
            Outcome(1, "2026-03-04T10:00:02Z", "started", "RUNNING")));
        Transcript(Busy, Steps(Notice(0, "2026-03-04T10:00:00Z", "brief"), Planned(1, "2026-03-04T10:00:01Z", thinking: "**Reading the lexer**", calls: new[] { ("view_file", "AbsolutePath", "\"C:\\\\src\\\\lexer.rs\"") })));
        // Parked and then woken by something that is not a post: at work, with nothing to say yet of what it does.
        Transcript(Woken, Steps(Planned(0, "2026-03-04T10:00:01Z", calls: new[] { ("swarm_wait", "since", "\"2\"") }), Outcome(1, "2026-03-04T10:00:02Z", "woken"),
            Notice(2, "2026-03-04T10:00:03Z", "a background task finished")));
        Transcript(Failing, Steps(Planned(0, "2026-03-04T10:00:01Z", calls: new[] { ("run_command", "CommandLine", "\"test\"") }), Outcome(1, "2026-03-04T10:00:02Z", "exit 1", "ERROR")));
        Transcript(Erred, Steps(Planned(0, "2026-03-04T10:00:01Z", calls: new[] { ("run_command", "CommandLine", "\"test\"") }),
            JsonSerializer.Serialize(new { step_index = 1, source = "SYSTEM", type = "ERROR_MESSAGE", status = "DONE", created_at = "2026-03-04T10:00:02Z", error = "quota" })));
        // A wait that came back failed lets the turn go on.
        const string BadWait = "dadadada-0000-4000-8000-00000000000a";
        Transcript(BadWait, Steps(Planned(0, "2026-03-04T10:00:01Z", calls: new[] { ("swarm_wait", "since", "\"2\"") }), Outcome(1, "2026-03-04T10:00:02Z", "invalid since", "ERROR")));
        const string Summarised = "d9d9d9d9-0000-4000-8000-000000000009";
        Transcript(Summarised, Steps(Planned(0, "2026-03-04T10:00:01Z", thinking: "**Planning**", calls: new[] { ("run_command", "toolSummary", "\"Build the `parser`  crate\"") })));
        Coordinated(("replier", Member(Replier)), ("parked", Member(Parked)), ("background", Member(Background)), ("stillwaiting", Member(StillWaiting)),
            ("busy", Member(Busy)), ("summarised", Member(Summarised)), ("badwait", Member(BadWait)), ("woken", Member(Woken, wake: "mentions")), ("failing", Member(Failing)), ("erred", Member(Erred)),
            ("killed", Member(Verifier, killed: true)), ("ended", Member(Docs, desired: "KILLED")),
            ("unwritten", Member("e1e1e1e1-0000-4000-8000-000000000001", wake: "mentions")), ("starting", Member("e2e2e2e2-0000-4000-8000-000000000002")));

        var members = new AgyDisk(_root).Swarm(Talk)!.Members!.ToDictionary(m => m.Name);
        Assert.Equal(("waiting", ""), (members["replier"].State, members["replier"].Activity));
        Assert.Equal("waiting", members["parked"].State);
        Assert.Equal("waiting", members["background"].State);
        Assert.Equal("working", members["badwait"].State);
        // Until the wait comes back the turn goes on; a batch that waits on the board says nothing of what the member does.
        Assert.Equal(("working", ""), (members["stillwaiting"].State, members["stillwaiting"].Activity));
        Assert.Equal(("working", "Read lexer.rs", 2), (members["busy"].State, members["busy"].Activity, members["busy"].Steps));
        Assert.Equal(("working", "Build the parser crate"), (members["summarised"].State, members["summarised"].Activity));
        Assert.Equal(("working", ""), (members["woken"].State, members["woken"].Activity));
        Assert.Equal(("killed", "killed"), (members["killed"].State, members["ended"].State));
        // With no transcript to go on, what the roster says it waits for.
        Assert.Equal(("waiting", "working"), (members["unwritten"].State, members["starting"].State));
        // A model error is a failure at once; a failed call only once it has stayed the last step a while.
        Assert.True(members["erred"].Failed);
        Assert.True(members["failing"].Failed);
        Assert.False(members["busy"].Failed);
        var watch = new AgyWatch(new AgyDisk(_root));
        Assert.False(watch.Look(Talk, new DateTime(2026, 3, 4, 10, 0, 30, DateTimeKind.Utc))!.Swarm!.Members!.Single(m => m.Name == "failing").Failed);
        Assert.True(watch.Look(Talk, new DateTime(2026, 3, 4, 10, 1, 5, DateTimeKind.Utc))!.Swarm!.Members!.Single(m => m.Name == "failing").Failed);
    }

    [Fact]
    public void Only_a_member_seen_writing_by_this_process_is_heard_from()
    {
        Coordinated(("parser", Member(Parser)));
        Transcript(Parser, Notice(0, "2026-03-04T10:00:06Z", "your brief") + "\n");
        var watch = new AgyWatch(new AgyDisk(_root));
        // What was there at the first look was written by whatever ran before.
        Assert.Null(watch.Look(Talk, S0)!.Swarm!.Members!.Single().HeardAt);
        File.AppendAllText(Kept(Parser, "logs", "transcript.jsonl"), Planned(1, "2026-03-04T10:00:09Z", thinking: "Looking.") + "\n");
        Assert.Equal(S0.AddSeconds(5), watch.Look(Talk, S0.AddSeconds(5))!.Swarm!.Members!.Single().HeardAt);
        // One added since is heard from when it is first seen.
        Coordinated(("parser", Member(Parser)), ("docs", Member(Docs)));
        var both = watch.Look(Talk, S0.AddSeconds(9))!.Swarm!.Members!.ToDictionary(m => m.Name);
        Assert.Equal((S0.AddSeconds(5), S0.AddSeconds(9)), (both["parser"].HeardAt, both["docs"].HeardAt));
        // Read whole, for a conversation reopened, nobody has been heard from.
        Assert.All(new AgyDisk(_root).Swarm(Talk)!.Members!, m => Assert.Null(m.HeardAt));
    }

    [Fact]
    public void What_is_half_written_or_missing_is_passed_over_and_the_rest_is_read()
    {
        var watch = new AgyWatch(new AgyDisk(_root));
        Transcript(Talk, Asked(0, "2026-03-04T10:00:05Z", "start a swarm") + "\n");
        // No swarm yet.
        Assert.Null(watch.Look(Talk, S0));
        Assert.Null(new AgyDisk(_root).Swarm(Talk));
        // A board with lines that are not posts, and no roster yet: the posts, and nothing of the members.
        Board(Talk, "not json\n{\"agent\":\"coordinator\",\"text\":\"no seq\"}\n" + Post(1, "coordinator", "brief", "sometime") + "\n[1]\n");
        var posts = watch.Look(Talk, S0.AddSeconds(1))!.Swarm!;
        Assert.Equal((1L, (DateTime?)null), (posts.Posts.Single().Seq, posts.Posts.Single().At));
        Assert.Null(posts.Members);
        // A roster still being written is not read, and one whole is.
        File.WriteAllText(Kept(Talk, "swarm", "members.json"), "{\"title\":\"Made-up swarm\",\"members\":{\"parser\":{\"conversation_id\":\"" + Parser);
        Assert.Null(watch.Look(Talk, S0.AddSeconds(2)));
        // A member whose conversation is not one, and one whose transcript is not there yet or ends half written.
        Coordinated(("parser", Member(Parser)), ("odd", Member(@"..\..\x", wake: "mentions")), ("docs", Member(Docs)));
        Transcript(Parser, Notice(0, "2026-03-04T10:00:06Z", "your brief") + "\n" + Planned(1, "2026-03-04T10:00:09Z", thinking: "Looking.")[..30]);
        var members = watch.Look(Talk, S0.AddSeconds(3))!.Swarm!.Members!.ToDictionary(m => m.Name);
        Assert.Equal((1, "working"), (members["parser"].Steps, members["parser"].State));
        Assert.Equal((0, "waiting"), (members["odd"].Steps, members["odd"].State));
        Assert.Equal((0, "working"), (members["docs"].Steps, members["docs"].State));
        // A roster that is not one is passed over.
        File.WriteAllText(Kept(Talk, "swarm", "members.json"), "[1,2]");
        Assert.Null(watch.Look(Talk, S0.AddSeconds(4)));
        Assert.Null(new AgyDisk(_root).Swarm(Talk)!.Members);
    }
}
