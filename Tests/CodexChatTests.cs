using System.IO;
using System.Text;
using System.Text.Json;
using SessionDeck.Host;
using Xunit;

namespace SessionDeck.Tests;

/// <summary>
/// The Codex translator on its own: app-server messages in the shapes codex-cli 0.167.2 sent
/// (cut down to the fields read), and what a viewer and the app server are then told.
/// </summary>
[Collection("HostManager exe locators")]
public class CodexChatTests
{
    const string Thread = "01a1d346-0f38-74b1-9d27-2413232a9b1e", Other = "01a1d33c-2727-70f0-b24f-116fd1536c2a";
    static readonly DateTime T0 = new(2026, 11, 12, 12, 0, 0, DateTimeKind.Utc);

    static JsonElement J(string json) => JsonDocument.Parse(json).RootElement.Clone();

    [Fact]
    public void An_item_codex_recorded_a_time_for_carries_it_live_and_read_back()
    {
        const long started = 1794940000000, completed = 1794940004500;
        string when = DateTimeOffset.FromUnixTimeMilliseconds(completed).UtcDateTime.ToString("yyyy-MM-dd'T'HH:mm:ss.fff'Z'", System.Globalization.CultureInfo.InvariantCulture);
        foreach (bool history in new[] { true, false })
        {
            var user = CodexChat.Lines(J($$"""{"type":"userMessage","id":"u1","content":[{"type":"text","text":"hi"}],"startedAtMs":{{started}},"completedAtMs":{{completed}}}"""), history);
            Assert.Equal(when, J(Encoding.UTF8.GetString(Assert.Single(user))).GetProperty("timestamp").GetString());
            var agent = CodexChat.Lines(J($$"""{"type":"agentMessage","id":"a1","text":"hello","startedAtMs":{{started}},"completedAtMs":{{completed}}}"""), history);
            Assert.Equal(when, J(Encoding.UTF8.GetString(Assert.Single(agent))).GetProperty("timestamp").GetString());
        }
        // Still running: when it started. Neither recorded (an old thread): no time is made up.
        Assert.Equal(DateTimeOffset.FromUnixTimeMilliseconds(started), CodexChat.When(J($$"""{"type":"agentMessage","startedAtMs":{{started}},"completedAtMs":null}""")));
        Assert.Equal(DateTimeOffset.FromUnixTimeMilliseconds(completed), CodexChat.When(J($$"""{"type":"agentMessage","startedAtMs":{{started}},"completedAtMs":{{completed}}}""")));
        Assert.Null(CodexChat.When(J("""{"type":"agentMessage","id":"a1","text":"hello"}""")));
        Assert.Null(CodexChat.When(J("""{"type":"agentMessage","startedAtMs":0,"completedAtMs":"soon"}""")));
        var untimed = CodexChat.Lines(J("""{"type":"agentMessage","id":"a1","text":"hello"}"""), history: true);
        Assert.False(J(Encoding.UTF8.GetString(Assert.Single(untimed))).TryGetProperty("timestamp", out _));
    }
    static JsonElement Of(ChatEffect e) => J(Encoding.UTF8.GetString(e.Data));
    static string Type(JsonElement e) => e.TryGetProperty("type", out var t) ? t.GetString() ?? "" : "";
    static string Raw(ChatEffect e) => Encoding.UTF8.GetString(e.Data);

    static List<JsonElement> Sent(List<ChatEffect> effects) => effects.Where(e => e.Kind == ChatEffectKind.ToCli).Select(Of).ToList();
    static List<JsonElement> Kept(List<ChatEffect> effects) => effects.Where(e => e.Kind == ChatEffectKind.Durable).Select(Of).ToList();
    static List<JsonElement> Passed(List<ChatEffect> effects) => effects.Where(e => e.Kind == ChatEffectKind.Live).Select(Of).ToList();
    static string Method(JsonElement m) => m.GetProperty("method").GetString()!;
    static long Id(JsonElement m) => m.GetProperty("id").GetInt64();

    static string Response(long id, string result) => "{\"id\":" + id + ",\"result\":" + result + "}";
    static string Failure(long id, string message) => "{\"id\":" + id + ",\"error\":{\"code\":-32000,\"message\":\"" + message + "\"}}";
    static string Note(string method, string @params) => "{\"method\":\"" + method + "\",\"params\":" + @params + "}";
    static string UserSays(string text) => ChatStream.UserLine(text);

    const string ThreadResult = """{"thread":{"id":"THREAD","preview":"","name":null,"path":"C:\\Users\\x\\.codex\\sessions\\rollout-THREAD.jsonl"},"model":"gpt-6-astra","reasoningEffort":"medium"}""";

    /// <summary>A chat with its app server up and a thread open: what every other test starts from.</summary>
    static (CodexChat Chat, HostRecord Record) Open(string session = "", string model = "", string effort = "", string mode = CodexChat.Full)
    {
        var chat = new CodexChat(@"C:\work", session, model, effort, mode);
        var record = new HostRecord();
        var hello = Sent(chat.Start());
        Assert.Equal("initialize", Method(hello.Single()));
        var next = Sent(chat.FromCli(J(Response(Id(hello[0]), "{\"userAgent\":\"x\"}")), record, T0));
        Assert.Equal(new[] { "initialized", "model/list", session.Length > 0 ? "thread/resume" : "thread/start" }, next.Select(Method));
        Assert.False(next[0].TryGetProperty("id", out _));
        chat.FromCli(J(Response(Id(next[2]), ThreadResult.Replace("THREAD", session.Length > 0 ? session : Thread))), record, T0);
        return (chat, record);
    }

    [Fact]
    public void It_introduces_itself_asks_for_the_models_and_opens_a_thread_as_the_mode_says()
    {
        var chat = new CodexChat(@"C:\work", "", "", "", CodexChat.Ask);
        var record = new HostRecord();
        var hello = Sent(chat.Start());
        var next = chat.FromCli(J(Response(Id(hello[0]), "{}")), record, T0);
        var start = Sent(next).Single(m => Method(m) == "thread/start").GetProperty("params");
        // Asking first is an approval policy; the sandbox is off either way (it refuses to run commands on Windows).
        Assert.Equal((@"C:\work", "untrusted", "danger-full-access"), (start.GetProperty("cwd").GetString(), start.GetProperty("approvalPolicy").GetString(), start.GetProperty("sandbox").GetString()));
        Assert.False(start.TryGetProperty("model", out _));

        var models = Sent(next).Single(m => Method(m) == "model/list");
        var told = chat.FromCli(J(Response(Id(models), """{"data":[{"id":"gpt-6-astra","model":"gpt-6-astra","displayName":"GPT-6-Astra","description":"Deep","hidden":false,"supportedReasoningEfforts":[{"reasoningEffort":"low"},{"reasoningEffort":"ultra"}]},{"id":"secret","model":"secret","displayName":"Hidden","hidden":true,"supportedReasoningEfforts":[]}]}""")), record, T0);
        var catalog = Of(told.Single(e => e.Kind == ChatEffectKind.Frame));
        Assert.Equal(("catalog", "Codex"), (Type(catalog), catalog.GetProperty("agent").GetString()));
        var only = catalog.GetProperty("models").EnumerateArray().Single();
        Assert.Equal(("gpt-6-astra", "GPT-6-Astra", "low,ultra"), (only.GetProperty("value").GetString(), only.GetProperty("name").GetString(), string.Join(",", only.GetProperty("efforts").EnumerateArray().Select(e => e.GetString()))));
        Assert.Equal(new[] { "default", "bypassPermissions", "plan" }, catalog.GetProperty("modes").EnumerateArray().Select(m => m[0].GetString()));
        Assert.Equal(catalog.GetRawText(), chat.CatalogFrame());

        var opened = chat.FromCli(J(Response(Id(Sent(next).Single(m => Method(m) == "thread/start")), ThreadResult.Replace("THREAD", Thread))), record, T0);
        Assert.Equal((Thread, "gpt-6-astra", "medium", "default"), (record.SessionId, record.Model, record.Effort, record.PermissionMode));
        Assert.EndsWith(Thread + ".jsonl", record.TranscriptPath);
        var settings = Of(opened.Single(e => e.Kind == ChatEffectKind.Frame));
        Assert.Equal(("settings", "default", "gpt-6-astra", "medium"), (Type(settings), settings.GetProperty("mode").GetString(), settings.GetProperty("model").GetString(), settings.GetProperty("effort").GetString()));
    }

    [Fact]
    public void A_message_starts_a_turn_and_one_typed_while_a_turn_runs_joins_it()
    {
        var (chat, record) = Open(model: "gpt-6.1-sol", effort: "high");
        var first = Sent(chat.FromViewer(J(UserSays("do the thing")), record, T0)).Single();
        var p = first.GetProperty("params");
        Assert.Equal("turn/start", Method(first));
        Assert.Equal((Thread, "never", "dangerFullAccess", "gpt-6.1-sol", "high"), (p.GetProperty("threadId").GetString(), p.GetProperty("approvalPolicy").GetString(),
            p.GetProperty("sandboxPolicy").GetProperty("type").GetString(), p.GetProperty("model").GetString(), p.GetProperty("effort").GetString()));
        Assert.Equal(("text", "do the thing"), (p.GetProperty("input")[0].GetProperty("type").GetString(), p.GetProperty("input")[0].GetProperty("text").GetString()));
        Assert.Equal(("busy", "UserPromptSubmit"), (record.AgentStatus, record.LastEvent));

        // Typed before the app server has said which turn it started: held, since there is no turn to name yet.
        Assert.Empty(chat.FromViewer(J(UserSays("and this")), record, T0));
        var began = chat.FromCli(J(Response(Id(first), "{\"turn\":{\"id\":\"turn-1\",\"status\":\"inProgress\"}}")), record, T0);
        var steer = Sent(began).Single();
        Assert.Equal(("turn/steer", "turn-1", "and this"), (Method(steer), steer.GetProperty("params").GetProperty("expectedTurnId").GetString(), steer.GetProperty("params").GetProperty("input")[0].GetProperty("text").GetString()));
        // And one typed mid-turn goes straight in.
        Assert.Equal("turn/steer", Method(Sent(chat.FromViewer(J(UserSays("one more")), record, T0)).Single()));

        // The start of the turn is for whoever is watching, not for the scrollback.
        var started = chat.FromCli(J(Note("turn/started", "{\"threadId\":\"" + Thread + "\",\"turn\":{\"id\":\"turn-1\"}}")), record, T0);
        var init = Passed(started).Single();
        Assert.Equal(("system", "init", Thread, "gpt-6.1-sol"), (Type(init), init.GetProperty("subtype").GetString(), init.GetProperty("session_id").GetString(), init.GetProperty("model").GetString()));
        Assert.Empty(Kept(started));

        // A picture goes as a data URL, and a message of only pictures is still a message.
        var withImage = J("""{"type":"user","message":{"role":"user","content":[{"type":"image","source":{"type":"base64","media_type":"image/png","data":"QUJD"}}]}}""");
        var input = Sent(chat.FromViewer(withImage, record, T0)).Single().GetProperty("params").GetProperty("input");
        Assert.Equal(("image", "data:image/png;base64,QUJD"), (input[0].GetProperty("type").GetString(), input[0].GetProperty("url").GetString()));
        Assert.Empty(chat.FromViewer(J(UserSays("")), record, T0));
    }

    [Fact]
    public void A_pdf_is_saved_to_disk_for_codex_and_echoes_back_as_a_document_block()
    {
        string attachDir = Path.Combine(Path.GetTempPath(), "sd-codex-pdf-" + Guid.NewGuid().ToString("N"));
        try
        {
            var chat = new CodexChat(@"C:\work", "", "", "", CodexChat.Full, attachmentsDir: attachDir);
            var record = new HostRecord();
            var hello = Sent(chat.Start());
            var next = Sent(chat.FromCli(J(Response(Id(hello[0]), "{}")), record, T0));
            chat.FromCli(J(Response(Id(next.Single(m => Method(m) == "thread/start")), ThreadResult.Replace("THREAD", Thread))), record, T0);

            string b64 = Convert.ToBase64String(Encoding.UTF8.GetBytes("%PDF-1.4\ncodex"));
            var withPdf = J("""{"type":"user","message":{"role":"user","content":[{"type":"text","text":"read this"},{"type":"document","title":"spec.pdf","source":{"type":"base64","media_type":"application/pdf","data":"DATA"}}]}}""".Replace("DATA", b64));
            var input = Sent(chat.FromViewer(withPdf, record, T0)).Single().GetProperty("params").GetProperty("input");
            Assert.Equal(2, input.GetArrayLength());
            Assert.Equal("read this", input[0].GetProperty("text").GetString());
            string refText = input[1].GetProperty("text").GetString()!;
            Assert.StartsWith("[Attached PDF: spec.pdf -> ", refText);
            string savedPath = refText["[Attached PDF: spec.pdf -> ".Length..^1];
            Assert.True(File.Exists(savedPath));
            Assert.Equal("%PDF-1.4\ncodex", File.ReadAllText(savedPath));

            string escapedRef = JsonEncodedText.Encode(refText).ToString();
            var echo = chat.FromCli(J(Item("completed", "{\"type\":\"userMessage\",\"id\":\"u-pdf\",\"content\":[{\"type\":\"text\",\"text\":\"read this\"},{\"type\":\"text\",\"text\":\"" + escapedRef + "\"}]}")), record, T0);
            var content = Kept(echo).Single().GetProperty("message").GetProperty("content");
            Assert.Equal(("text", "read this"), (content[0].GetProperty("type").GetString(), content[0].GetProperty("text").GetString()));
            Assert.Equal(("document", "spec.pdf", "application/pdf"), (
                content[1].GetProperty("type").GetString(),
                content[1].GetProperty("title").GetString(),
                content[1].GetProperty("source").GetProperty("media_type").GetString()));
        }
        finally
        {
            try { if (Directory.Exists(attachDir)) Directory.Delete(attachDir, recursive: true); } catch { }
        }
    }

    [Fact]
    public void A_message_typed_before_the_thread_is_open_waits_for_it()
    {
        var chat = new CodexChat(@"C:\work", "", "", "", CodexChat.Full);
        var record = new HostRecord();
        var hello = Sent(chat.Start());
        Assert.Empty(chat.FromViewer(J(UserSays("early")), record, T0));
        var next = Sent(chat.FromCli(J(Response(Id(hello[0]), "{}")), record, T0));
        var opened = Sent(chat.FromCli(J(Response(Id(next.Single(m => Method(m) == "thread/start")), ThreadResult.Replace("THREAD", Thread))), record, T0));
        var startedTurn = opened.Single(m => Method(m) == "turn/start");
        Assert.Equal(("turn/start", "early"), (Method(startedTurn), startedTurn.GetProperty("params").GetProperty("input")[0].GetProperty("text").GetString()));
    }

    const string Exec = """{"type":"commandExecution","id":"exec-1","command":"\"C:\\\\pwsh.exe\" -Command 'echo hi'","commandActions":[{"type":"unknown","command":"echo hi"}],"status":"STATUS","aggregatedOutput":OUTPUT,"exitCode":CODE}""";

    static string Item(string kind, string item) => Note("item/" + kind, "{\"threadId\":\"" + Thread + "\",\"item\":" + item + "}");

    [Fact]
    public void A_turn_reads_as_the_message_what_was_said_each_call_with_its_result_and_an_end()
    {
        var (chat, record) = Open();
        chat.FromCli(J(Note("turn/started", "{\"threadId\":\"" + Thread + "\",\"turn\":{\"id\":\"turn-1\"}}")), record, T0);

        var user = chat.FromCli(J(Item("completed", """{"type":"userMessage","id":"u1","content":[{"type":"text","text":"Fix   the\nretry loop, please, and tell me what was wrong with it afterwards in detail"},{"type":"image","url":"data:image/png;base64,AAAA"}]}""")), record, T0);
        var said = Kept(user).Single();
        Assert.Equal(("user", "u1", true), (Type(said), said.GetProperty("uuid").GetString(), said.GetProperty("isReplay").GetBoolean()));
        // The picture is counted and not kept.
        var blocks = said.GetProperty("message").GetProperty("content");
        Assert.Equal(("text", "image", "", 26), (blocks[0].GetProperty("type").GetString(), blocks[1].GetProperty("type").GetString(), blocks[1].GetProperty("source").GetProperty("data").GetString(), blocks[1].GetProperty("source").GetProperty("omitted").GetInt32()));
        // The conversation is named once, by what was first said, short enough for a tab.
        var title = Of(user.Single(e => e.Kind == ChatEffectKind.Frame));
        Assert.Equal("title", Type(title));
        Assert.Equal(record.Title, title.GetProperty("title").GetString());
        Assert.StartsWith("Fix the retry loop, please", record.Title);
        Assert.True(record.Title.Length <= 60 && record.Title.EndsWith('…'));
        Assert.DoesNotContain(chat.FromCli(J(Item("completed", """{"type":"userMessage","id":"u2","content":[{"type":"text","text":"another"}]}""")), record, T0), e => e.Kind == ChatEffectKind.Frame);

        // Words stream to whoever is watching and land once, whole.
        var streamed = Passed(chat.FromCli(J(Item("started", """{"type":"agentMessage","id":"m1","text":""}""")), record, T0)).Single();
        Assert.Equal(("content_block_start", "text"), (streamed.GetProperty("event").GetProperty("type").GetString(), streamed.GetProperty("event").GetProperty("content_block").GetProperty("type").GetString()));
        var delta = Passed(chat.FromCli(J(Note("item/agentMessage/delta", "{\"threadId\":\"" + Thread + "\",\"itemId\":\"m1\",\"delta\":\"Loo\"}")), record, T0)).Single();
        Assert.Equal(("text_delta", "Loo"), (delta.GetProperty("event").GetProperty("delta").GetProperty("type").GetString(), delta.GetProperty("event").GetProperty("delta").GetProperty("text").GetString()));
        var whole = Kept(chat.FromCli(J(Item("completed", """{"type":"agentMessage","id":"m1","text":"Looking."}""")), record, T0)).Single();
        Assert.Equal(("assistant", "m1", "Looking."), (Type(whole), whole.GetProperty("uuid").GetString(), whole.GetProperty("message").GetProperty("content")[0].GetProperty("text").GetString()));
        var thought = Passed(chat.FromCli(J(Item("started", """{"type":"reasoning","id":"r1","summary":[],"content":[]}""")), record, T0)).Single();
        Assert.Equal("thinking", thought.GetProperty("event").GetProperty("content_block").GetProperty("type").GetString());
        Assert.Equal("thinking_delta", Passed(chat.FromCli(J(Note("item/reasoning/summaryTextDelta", "{\"threadId\":\"" + Thread + "\",\"delta\":\"hm\"}")), record, T0)).Single().GetProperty("event").GetProperty("delta").GetProperty("type").GetString());
        Assert.Equal("hm\n\nmore", Kept(chat.FromCli(J(Item("completed", """{"type":"reasoning","id":"r1","summary":["hm"],"content":["more"]}""")), record, T0)).Single().GetProperty("message").GetProperty("content")[0].GetProperty("thinking").GetString());

        // A command is a call when it starts and a result when it ends; the command shown is the one inside the shell wrapper.
        var call = Kept(chat.FromCli(J(Item("started", Exec.Replace("STATUS", "inProgress").Replace("OUTPUT", "null").Replace("CODE", "null"))), record, T0)).Single().GetProperty("message").GetProperty("content")[0];
        Assert.Equal(("tool_use", "exec-1", "Shell", "echo hi"), (call.GetProperty("type").GetString(), call.GetProperty("id").GetString(), call.GetProperty("name").GetString(), call.GetProperty("input").GetProperty("command").GetString()));
        Assert.Equal("Shell", record.LastTool);
        var result = Kept(chat.FromCli(J(Item("completed", Exec.Replace("STATUS", "completed").Replace("OUTPUT", "\"hi\\r\\n\"").Replace("CODE", "0"))), record, T0)).Single().GetProperty("message").GetProperty("content")[0];
        Assert.Equal(("tool_result", "exec-1", "hi\r\n", false), (result.GetProperty("type").GetString(), result.GetProperty("tool_use_id").GetString(), result.GetProperty("content").GetString(), result.GetProperty("is_error").GetBoolean()));
        // One that exits non-zero failed, whatever its status says.
        chat.FromCli(J(Item("started", Exec.Replace("exec-1", "exec-2").Replace("STATUS", "inProgress").Replace("OUTPUT", "null").Replace("CODE", "null"))), record, T0);
        Assert.True(Kept(chat.FromCli(J(Item("completed", Exec.Replace("exec-1", "exec-2").Replace("STATUS", "completed").Replace("OUTPUT", "\"no\"").Replace("CODE", "2"))), record, T0)).Single().GetProperty("message").GetProperty("content")[0].GetProperty("is_error").GetBoolean());

        // A file change carries its diff: a new file is all additions, an edit is the diff Codex made.
        var change = Kept(chat.FromCli(J(Item("started", """{"type":"fileChange","id":"fc1","status":"inProgress","changes":[{"path":"C:\\work\\a.txt","kind":{"type":"add"},"diff":"alpha\nbeta\n"},{"path":"C:\\work\\b.txt","kind":{"type":"update","move_path":null},"diff":"@@ -1 +1 @@\n-old\n+new\n"}]}""")), record, T0)).Single().GetProperty("message").GetProperty("content")[0];
        Assert.Equal(("Edit", @"C:\work\a.txt, C:\work\b.txt", "+alpha\n+beta\n@@ -1 +1 @@\n-old\n+new"), (change.GetProperty("name").GetString(), change.GetProperty("input").GetProperty("file_path").GetString(), change.GetProperty("input").GetProperty("diff").GetString()));
        var declined = Kept(chat.FromCli(J(Item("completed", """{"type":"fileChange","id":"fc1","status":"declined","changes":[]}""")), record, T0)).Single().GetProperty("message").GetProperty("content")[0];
        Assert.Equal((true, "Declined."), (declined.GetProperty("is_error").GetBoolean(), declined.GetProperty("content").GetString()));

        // A call whose start was never seen still shows whole when it ends.
        var both = Kept(chat.FromCli(J(Item("completed", """{"type":"mcpToolCall","id":"mcp1","server":"docs","tool":"search","status":"completed","arguments":{"q":"retry"},"result":{"content":[{"type":"text","text":"found"}]},"error":null}""")), record, T0));
        Assert.Equal(new[] { "assistant", "user" }, both.Select(Type));
        Assert.Equal(("docs:search", "retry"), (both[0].GetProperty("message").GetProperty("content")[0].GetProperty("name").GetString(), both[0].GetProperty("message").GetProperty("content")[0].GetProperty("input").GetProperty("q").GetString()));
        Assert.Equal("found", both[1].GetProperty("message").GetProperty("content")[0].GetProperty("content").GetString());

        var end = chat.FromCli(J(Note("turn/completed", "{\"threadId\":\"" + Thread + "\",\"turn\":{\"id\":\"turn-1\",\"status\":\"completed\",\"error\":null}}")), record, T0.AddSeconds(5));
        Assert.Equal(("result", "success", false), (Type(Kept(end).Single()), Kept(end).Single().GetProperty("subtype").GetString(), Kept(end).Single().GetProperty("is_error").GetBoolean()));
        Assert.Equal(("idle", "Stop", T0.AddSeconds(5)), (record.AgentStatus, record.LastEvent, record.StatusAt));
        // The next message starts a turn of its own.
        Assert.Equal("turn/start", Method(Sent(chat.FromViewer(J(UserSays("next")), record, T0)).Single()));
    }

    [Fact]
    public void A_stopped_turn_says_so_and_a_failed_one_says_why()
    {
        var (chat, record) = Open();
        chat.FromCli(J(Note("turn/started", "{\"threadId\":\"" + Thread + "\",\"turn\":{\"id\":\"turn-1\"}}")), record, T0);
        var stop = Sent(chat.FromViewer(J("""{"type":"control_request","request_id":"interrupt-1","request":{"subtype":"interrupt"}}"""), record, T0)).Single();
        Assert.Equal(("turn/interrupt", Thread, "turn-1"), (Method(stop), stop.GetProperty("params").GetProperty("threadId").GetString(), stop.GetProperty("params").GetProperty("turnId").GetString()));
        var stopped = Kept(chat.FromCli(J(Note("turn/completed", "{\"threadId\":\"" + Thread + "\",\"turn\":{\"id\":\"turn-1\",\"status\":\"interrupted\",\"error\":null}}")), record, T0));
        Assert.Equal(new[] { "user", "result" }, stopped.Select(Type));
        Assert.StartsWith("[Request interrupted by user", stopped[0].GetProperty("message").GetProperty("content").GetString());
        Assert.Equal(("error_during_execution", false), (stopped[1].GetProperty("subtype").GetString(), stopped[1].GetProperty("is_error").GetBoolean()));
        // With no turn running there is nothing to stop.
        Assert.Empty(Sent(chat.FromViewer(J("""{"type":"control_request","request_id":"interrupt-2","request":{"subtype":"interrupt"}}"""), record, T0)));

        chat.FromCli(J(Note("turn/started", "{\"threadId\":\"" + Thread + "\",\"turn\":{\"id\":\"turn-2\"}}")), record, T0);
        var error = Kept(chat.FromCli(J(Note("error", "{\"threadId\":\"" + Thread + "\",\"error\":{\"message\":\"stream dropped\"},\"willRetry\":true}")), record, T0)).Single();
        Assert.Equal(("system", "api_error", "stream dropped"), (Type(error), error.GetProperty("subtype").GetString(), error.GetProperty("error").GetProperty("message").GetString()));
        var failed = Kept(chat.FromCli(J(Note("turn/completed", "{\"threadId\":\"" + Thread + "\",\"turn\":{\"id\":\"turn-2\",\"status\":\"failed\",\"error\":{\"message\":\"usage limit reached\"}}}")), record, T0)).Single();
        Assert.Equal(("error", true, "usage limit reached"), (failed.GetProperty("subtype").GetString(), failed.GetProperty("is_error").GetBoolean(), failed.GetProperty("result").GetString()));

        // A turn the app server would not start ends at once, with its reason.
        var turn = Sent(chat.FromViewer(J(UserSays("again")), record, T0)).Single();
        var refused = Kept(chat.FromCli(J(Failure(Id(turn), "thread is archived")), record, T0)).Single();
        Assert.Equal((true, "thread is archived", "idle"), (refused.GetProperty("is_error").GetBoolean(), refused.GetProperty("result").GetString(), record.AgentStatus));
    }

    [Fact]
    public void An_approval_goes_to_the_viewers_and_their_answer_goes_back_as_codex_names_it()
    {
        var (chat, record) = Open(mode: CodexChat.Ask);
        chat.FromCli(J(Note("turn/started", "{\"threadId\":\"" + Thread + "\",\"turn\":{\"id\":\"turn-1\"}}")), record, T0);
        string Ask(int id, string method, string extra) => "{\"id\":" + id + ",\"method\":\"" + method + "\",\"params\":{\"threadId\":\"" + Thread + "\",\"turnId\":\"turn-1\",\"itemId\":\"it-" + id + "\"" + extra + "}}";
        string Answer(string key, string body) => "{\"type\":\"control_response\",\"response\":{\"subtype\":\"success\",\"request_id\":\"" + key + "\",\"response\":" + body + "}}";

        var asked = Kept(chat.FromCli(J(Ask(0, "item/commandExecution/requestApproval", ",\"reason\":\"needs the network\",\"command\":\"\\\"C:\\\\\\\\pwsh.exe\\\" -Command 'npm test'\",\"commandActions\":[{\"type\":\"unknown\",\"command\":\"npm test\"}]")), record, T0)).Single();
        var request = asked.GetProperty("request");
        Assert.Equal(("control_request", "cx-0", "can_use_tool", "Shell", "it-0", "needs the network", "npm test"), (Type(asked), asked.GetProperty("request_id").GetString(), request.GetProperty("subtype").GetString(),
            request.GetProperty("tool_name").GetString(), request.GetProperty("tool_use_id").GetString(), request.GetProperty("description").GetString(), request.GetProperty("input").GetProperty("command").GetString()));
        // "Always" is Codex's own: this command again, for the session.
        var remember = request.GetProperty("permission_suggestions")[0];
        Assert.Equal(("addRules", "session", "Shell", "npm test"), (remember.GetProperty("type").GetString(), remember.GetProperty("destination").GetString(), remember.GetProperty("rules")[0].GetProperty("toolName").GetString(), remember.GetProperty("rules")[0].GetProperty("ruleContent").GetString()));
        Assert.Equal(("waiting", "PermissionRequest", "Shell"), (record.AgentStatus, record.LastEvent, record.LastTool));

        var allowed = chat.FromViewer(J(Answer("cx-0", "{\"behavior\":\"allow\",\"updatedInput\":{}}")), record, T0);
        Assert.Equal("""{"id":0,"result":{"decision":"accept"}}""", Sent(allowed).Single().GetRawText());
        // The answer is part of the conversation: it is what closes the card for every viewer.
        Assert.Equal(("control_response", "cx-0"), (Type(Kept(allowed).Single()), Kept(allowed).Single().GetProperty("response").GetProperty("request_id").GetString()));
        Assert.Equal("busy", record.AgentStatus);
        // An answer to something not asked (twice, or never) goes nowhere.
        Assert.Empty(chat.FromViewer(J(Answer("cx-0", "{\"behavior\":\"allow\"}")), record, T0));
        Assert.Empty(chat.FromViewer(J(Answer("cx-99", "{\"behavior\":\"allow\"}")), record, T0));

        var file = Kept(chat.FromCli(J(Ask(1, "item/fileChange/requestApproval", ",\"reason\":null")), record, T0)).Single().GetProperty("request");
        Assert.Equal(("Edit", "setMode", "acceptEdits"), (file.GetProperty("tool_name").GetString(), file.GetProperty("permission_suggestions")[0].GetProperty("type").GetString(), file.GetProperty("permission_suggestions")[0].GetProperty("mode").GetString()));
        Assert.Equal("""{"id":1,"result":{"decision":"acceptForSession"}}""", Sent(chat.FromViewer(J(Answer("cx-1", "{\"behavior\":\"allow\",\"updatedPermissions\":[{\"type\":\"setMode\"}]}")), record, T0)).Single().GetRawText());
        chat.FromCli(J(Ask(2, "item/commandExecution/requestApproval", ",\"command\":\"rm x\"")), record, T0);
        Assert.Equal("""{"id":2,"result":{"decision":"decline"}}""", Sent(chat.FromViewer(J(Answer("cx-2", "{\"behavior\":\"deny\",\"message\":\"no\"}")), record, T0)).Single().GetRawText());

        // Settled some other way (the turn was stopped): the card closes, once.
        chat.FromCli(J(Ask(3, "item/commandExecution/requestApproval", ",\"command\":\"ls\"")), record, T0);
        var settled = Kept(chat.FromCli(J(Note("serverRequest/resolved", "{\"threadId\":\"" + Thread + "\",\"requestId\":3}")), record, T0)).Single();
        Assert.Equal(("control_cancel_request", "cx-3", "busy"), (Type(settled), settled.GetProperty("request_id").GetString(), record.AgentStatus));
        Assert.Empty(chat.FromCli(J(Note("serverRequest/resolved", "{\"threadId\":\"" + Thread + "\",\"requestId\":0}")), record, T0));
        // Still open when the turn ends: closed with it.
        chat.FromCli(J(Ask(4, "item/commandExecution/requestApproval", ",\"command\":\"ls\"")), record, T0);
        Assert.Equal(new[] { "control_cancel_request", "result" }, Kept(chat.FromCli(J(Note("turn/completed", "{\"threadId\":\"" + Thread + "\",\"turn\":{\"id\":\"turn-1\",\"status\":\"completed\"}}")), record, T0)).Select(Type));

        // Anything else the app server asks of its client is declined at once: unanswered, it holds the turn for good.
        var other = chat.FromCli(J("{\"id\":\"abc\",\"method\":\"item/tool/requestUserInput\",\"params\":{\"threadId\":\"" + Thread + "\"}}"), record, T0);
        var no = Sent(other).Single();
        Assert.Equal(("abc", -32601), (no.GetProperty("id").GetString(), no.GetProperty("error").GetProperty("code").GetInt32()));
        Assert.Contains("item/tool/requestUserInput", no.GetProperty("error").GetProperty("message").GetString());
        Assert.Empty(Kept(other));
    }

    [Fact]
    public void The_model_effort_and_mode_a_viewer_picks_go_with_the_next_turn()
    {
        var (chat, record) = Open();
        string Set(string id, string body) => "{\"type\":\"control_request\",\"request_id\":\"" + id + "\",\"request\":" + body + "}";
        var model = chat.FromViewer(J(Set("sd-set-1", "{\"subtype\":\"set_model\",\"model\":\"gpt-6.1-sol\"}")), record, T0);
        Assert.Equal("success", Passed(model).Single().GetProperty("response").GetProperty("subtype").GetString());
        Assert.Equal("gpt-6.1-sol", Of(model.Single(e => e.Kind == ChatEffectKind.Frame)).GetProperty("model").GetString());
        chat.FromViewer(J(Set("sd-set-2", "{\"subtype\":\"apply_flag_settings\",\"settings\":{\"effortLevel\":\"ultra\"}}")), record, T0);
        chat.FromViewer(J(Set("sd-set-3", "{\"subtype\":\"set_permission_mode\",\"mode\":\"default\"}")), record, T0);
        Assert.Equal(("gpt-6.1-sol", "ultra", "default"), (record.Model, record.Effort, record.PermissionMode));
        var p = Sent(chat.FromViewer(J(UserSays("go")), record, T0)).Single().GetProperty("params");
        Assert.Equal(("gpt-6.1-sol", "ultra", "untrusted"), (p.GetProperty("model").GetString(), p.GetProperty("effort").GetString(), p.GetProperty("approvalPolicy").GetString()));

        // A mode Codex does not have, or a setting it does not have, is refused and changes nothing.
        foreach (string body in new[] { "{\"subtype\":\"set_permission_mode\",\"mode\":\"acceptEdits\"}", "{\"subtype\":\"set_max_thinking_tokens\"}" })
        {
            var refused = chat.FromViewer(J(Set("sd-set-9", body)), record, T0);
            Assert.Equal(("error", "sd-set-9"), (Passed(refused).Single().GetProperty("response").GetProperty("subtype").GetString(), Passed(refused).Single().GetProperty("response").GetProperty("request_id").GetString()));
            Assert.DoesNotContain(refused, e => e.Kind == ChatEffectKind.Frame);
        }
        Assert.Equal("default", record.PermissionMode);
    }

    static string Turn(string id, string status, params string[] items) => "{\"id\":\"" + id + "\",\"status\":\"" + status + "\",\"items\":[" + string.Join(",", items) + "]}";
    static string UserItem(string id, string text) => "{\"type\":\"userMessage\",\"id\":\"" + id + "\",\"content\":[{\"type\":\"text\",\"text\":\"" + text + "\"}]}";
    static string AgentItem(string id, string text) => "{\"type\":\"agentMessage\",\"id\":\"" + id + "\",\"text\":\"" + text + "\"}";
    static string Page(string? next, params string[] turnsNewestFirst) => "{\"data\":[" + string.Join(",", turnsNewestFirst) + "],\"nextCursor\":" + (next == null ? "null" : "\"" + next + "\"") + "}";
    static List<string> Uuids(JsonElement frame) => frame.GetProperty("lines").EnumerateArray().Where(l => l.TryGetProperty("uuid", out _)).Select(l => l.GetProperty("uuid").GetString()!).ToList();

    [Fact]
    public void A_resumed_conversation_is_read_back_newest_page_first_and_earlier_turns_on_request()
    {
        var chat = new CodexChat(@"C:\work", Thread, "", "", CodexChat.Full);
        var record = new HostRecord();
        var next = Sent(chat.FromCli(J(Response(Id(Sent(chat.Start())[0]), "{}")), record, T0));
        var resume = next.Single(m => Method(m) == "thread/resume");
        Assert.Equal((Thread, true), (resume.GetProperty("params").GetProperty("threadId").GetString(), resume.GetProperty("params").GetProperty("excludeTurns").GetBoolean()));
        var opened = chat.FromCli(J(Response(Id(resume), ThreadResult.Replace("THREAD", Thread).Replace("\"preview\":\"\"", "\"preview\":\"what was first asked\""))), record, T0);
        var seed = Sent(opened).Single(m => Method(m) == "thread/turns/list");
        Assert.Equal(("thread/turns/list", "desc", "full"), (Method(seed), seed.GetProperty("params").GetProperty("sortDirection").GetString(), seed.GetProperty("params").GetProperty("itemsView").GetString()));
        Assert.False(seed.GetProperty("params").TryGetProperty("cursor", out _));

        // The app server gives the newest turn first; a viewer reads oldest first, and a stopped turn says it was stopped.
        var served = chat.FromCli(J(Response(Id(seed), Page("cursor-1",
            Turn("t3", "completed", UserItem("u3", "third"), AgentItem("a3", "three")),
            Turn("t2", "interrupted", UserItem("u2", "second"))))), record, T0);
        var reset = served.Single(e => e.Kind == ChatEffectKind.Reset).Seed!;
        Assert.Equal((Thread, "what was first asked", true), (reset.Session, reset.Title, reset.Earlier));
        var lines = reset.Lines.Select(l => J(Encoding.UTF8.GetString(l))).ToList();
        Assert.Equal(new[] { "second", "[Request interrupted by user]", "third", "three" }, lines.Select(l => l.GetProperty("message").GetProperty("content") is { ValueKind: JsonValueKind.String } s ? s.GetString()! : l.GetProperty("message").GetProperty("content")[0].GetProperty("text").GetString()!));
        Assert.All(lines, l => Assert.True(l.GetProperty("history").GetBoolean()));
        Assert.Equal((Thread, "what was first asked", "idle"), (record.SessionId, record.Title, record.AgentStatus));

        // Before the oldest message shown: the page after the one given out, by the cursor that came with it.
        var ask = chat.History("h1", "u2", "viewer-a");
        Assert.Equal("cursor-1", Sent(ask).Single().GetProperty("params").GetProperty("cursor").GetString());
        var page = chat.FromCli(J(Response(Id(Sent(ask).Single()), Page(null, Turn("t1", "completed", UserItem("u1", "first"), AgentItem("a1", "one"))))), record, T0).Single();
        Assert.Equal((ChatEffectKind.Reply, "viewer-a"), (page.Kind, page.Tag));
        Assert.Equal(("history", "h1", JsonValueKind.Null), (Type(Of(page)), Of(page).GetProperty("request").GetString(), Of(page).GetProperty("next").ValueKind));
        Assert.Equal(new[] { "u1", "a1" }, Uuids(Of(page)));
        // And before that there is nothing, which is said without asking again.
        var none = chat.History("h2", "u1", "viewer-a").Single();
        Assert.Equal((ChatEffectKind.Reply, 0), (none.Kind, Of(none).GetProperty("lines").GetArrayLength()));

        // A viewer whose oldest message is in the middle of a page (its scrollback had dropped lines) is found from the newest turn back.
        var walk = chat.History("h3", "a3", "viewer-b");
        Assert.False(Sent(walk).Single().GetProperty("params").TryGetProperty("cursor", out _));
        var found = chat.FromCli(J(Response(Id(Sent(walk).Single()), Page("cursor-1",
            Turn("t3", "completed", UserItem("u3", "third"), AgentItem("a3", "three")),
            Turn("t2", "interrupted", UserItem("u2", "second"))))), record, T0).Single();
        Assert.Equal("viewer-b", found.Tag);
        Assert.Equal(new[] { "u2", "u3" }, Uuids(Of(found)));
        Assert.Equal(JsonValueKind.Number, Of(found).GetProperty("next").ValueKind);
        // One further back than the first page is looked for on the next, and one that is nowhere gets nothing.
        var far = chat.History("h4", "a1", "viewer-b");
        var onward = chat.FromCli(J(Response(Id(Sent(far).Single()), Page("cursor-1", Turn("t3", "completed", UserItem("u3", "third"))))), record, T0);
        Assert.Equal("cursor-1", Sent(onward).Single().GetProperty("params").GetProperty("cursor").GetString());
        var last = chat.FromCli(J(Response(Id(Sent(onward).Single()), Page(null, Turn("t1", "completed", UserItem("u1", "first"), AgentItem("a1", "one"))))), record, T0).Single();
        Assert.Equal(new[] { "u1" }, Uuids(Of(last)));
        var lost = chat.History("h5", "no-such-message", "viewer-b");
        Assert.Equal(0, Of(chat.FromCli(J(Response(Id(Sent(lost).Single()), Page(null, Turn("t1", "completed", UserItem("u1", "first"))))), record, T0).Single()).GetProperty("lines").GetArrayLength());
    }

    [Fact]
    public void More_history_than_the_scrollback_holds_keeps_the_newest_and_says_there_is_more()
    {
        var chat = new CodexChat(@"C:\work", Thread, "", "", CodexChat.Full, budget: 600);
        var record = new HostRecord();
        var next = Sent(chat.FromCli(J(Response(Id(Sent(chat.Start())[0]), "{}")), record, T0));
        var seed = Sent(chat.FromCli(J(Response(Id(next.Single(m => Method(m) == "thread/resume")), ThreadResult.Replace("THREAD", Thread))), record, T0)).Single(m => Method(m) == "thread/turns/list");
        var reset = chat.FromCli(J(Response(Id(seed), Page(null, Turn("t1", "completed", UserItem("u1", new string('a', 400)), AgentItem("a1", new string('b', 400)), UserItem("u2", "short"), AgentItem("a2", "tail"))))), record, T0)
            .Single(e => e.Kind == ChatEffectKind.Reset).Seed!;
        Assert.True(reset.Earlier);
        Assert.Equal(new[] { "u2", "a2" }, reset.Lines.Select(l => J(Encoding.UTF8.GetString(l)).GetProperty("uuid").GetString()));
        Assert.True(reset.Lines.Sum(l => l.Length + 1) <= 600);
    }

    [Fact]
    public void The_conversation_it_was_started_on_being_gone_starts_a_new_one_and_says_so()
    {
        var chat = new CodexChat(@"C:\work", Thread, "", "", CodexChat.Full);
        var record = new HostRecord();
        var next = Sent(chat.FromCli(J(Response(Id(Sent(chat.Start())[0]), "{}")), record, T0));
        var failed = chat.FromCli(J(Failure(Id(next.Single(m => Method(m) == "thread/resume")), "no rollout found")), record, T0);
        Assert.Equal("thread/start", Method(Sent(failed).Single()));
        Assert.Equal("Could not resume that conversation: no rollout found A new one was started.", Kept(failed).Single().GetProperty("text").GetString());
        chat.FromCli(J(Response(Id(Sent(failed).Single()), ThreadResult.Replace("THREAD", Other))), record, T0);
        Assert.Equal(Other, record.SessionId);
    }

    [Fact]
    public void Conversations_in_the_folder_are_listed_and_moving_to_one_serves_it_without_a_restart()
    {
        var (chat, record) = Open();
        var list = Sent(chat.Sessions("s1", "viewer-a")).Single();
        Assert.Equal(("thread/list", @"C:\work", "updated_at", true), (Method(list), list.GetProperty("params").GetProperty("cwd").GetString(), list.GetProperty("params").GetProperty("sortKey").GetString(), list.GetProperty("params").GetProperty("useStateDbOnly").GetBoolean()));
        var listed = chat.FromCli(J(Response(Id(list), "{\"data\":[{\"id\":\"" + Thread + "\",\"name\":null,\"preview\":\"the one open here\",\"updatedAt\":300},{\"id\":\"" + Other + "\",\"name\":\"Named thread\",\"preview\":\"p\",\"updatedAt\":200},"
            + "{\"id\":\"33333333-3333-4333-8333-333333333333\",\"name\":null,\"preview\":\"first   words\\nof it\",\"updatedAt\":100},{\"id\":\"44444444-4444-4444-8444-444444444444\",\"name\":null,\"preview\":\"\",\"updatedAt\":50}]}")), record, T0).Single();
        Assert.Equal((ChatEffectKind.Reply, "viewer-a"), (listed.Kind, listed.Tag));
        var sessions = Of(listed).GetProperty("sessions").EnumerateArray().ToList();
        Assert.Equal(new[] { (Other, "Named thread", 200000L), ("33333333-3333-4333-8333-333333333333", "first words of it", 100000L) }, sessions.Select(s => (s.GetProperty("id").GetString()!, s.GetProperty("title").GetString()!, s.GetProperty("at").GetInt64())));
        Assert.Equal(Thread, Of(listed).GetProperty("current").GetString());

        // Not something to move to: told why, and nothing is asked of the app server.
        foreach (var (session, why) in new[] { ("..\\elsewhere", "not in this folder"), (Thread, "the one open here") })
        {
            var refused = chat.Resume("r0", session, "viewer-a").Single();
            Assert.Equal(ChatEffectKind.Reply, refused.Kind);
            Assert.Contains(why, Of(refused).GetProperty("error").GetString());
        }
        chat.FromViewer(J(UserSays("busy now")), record, T0);
        Assert.Contains("Stop the current turn first", Of(chat.Resume("r0", Other, "viewer-a").Single()).GetProperty("error").GetString());
        chat.FromCli(J(Note("turn/completed", "{\"threadId\":\"" + Thread + "\",\"turn\":{\"id\":\"turn-1\",\"status\":\"completed\"}}")), record, T0);

        var resume = Sent(chat.Resume("r1", Other, "viewer-a")).Single();
        Assert.Equal(("thread/resume", Other), (Method(resume), resume.GetProperty("params").GetProperty("threadId").GetString()));
        Assert.Contains("already changing", Of(chat.Resume("r2", "33333333-3333-4333-8333-333333333333", "viewer-b").Single()).GetProperty("error").GetString());
        var seed = Sent(chat.FromCli(J(Response(Id(resume), ThreadResult.Replace("THREAD", Other).Replace("\"name\":null", "\"name\":\"Named thread\"").Replace("gpt-6-astra", "gpt-6-luna"))), record, T0)).Single(m => Method(m) == "thread/turns/list");
        // Nothing a viewer sees has changed yet, and the record still names the conversation being left.
        Assert.Equal(Thread, record.SessionId);
        var served = chat.FromCli(J(Response(Id(seed), Page(null, Turn("o1", "completed", UserItem("ou1", "said there"), AgentItem("oa1", "answered there"))))), record, T0);
        var reset = served.Single(e => e.Kind == ChatEffectKind.Reset).Seed!;
        Assert.Equal((Other, "Named thread", false, 2), (reset.Session, reset.Title, reset.Earlier, reset.Lines.Count));
        // It goes on with the model the conversation was on.
        Assert.Equal((Other, "Named thread", "gpt-6-luna"), (record.SessionId, record.Title, record.Model));

        // News of the conversation left behind is no longer this session's.
        Assert.Empty(chat.FromCli(J(Item("completed", AgentItem("late", "from the old one"))), record, T0));
        Assert.Equal(Other, Sent(chat.FromViewer(J(UserSays("here now")), record, T0)).Single().GetProperty("params").GetProperty("threadId").GetString());

        // One that will not come up: the asker is told, and the session stays where it is.
        chat.FromCli(J(Note("turn/completed", "{\"threadId\":\"" + Other + "\",\"turn\":{\"id\":\"t\",\"status\":\"completed\"}}")), record, T0);
        var bad = Sent(chat.Resume("r3", "33333333-3333-4333-8333-333333333333", "viewer-b")).Single();
        var told = chat.FromCli(J(Failure(Id(bad), "thread not found")), record, T0).Single();
        Assert.Equal((ChatEffectKind.Reply, "viewer-b", "Could not resume that conversation: thread not found"), (told.Kind, told.Tag, Of(told).GetProperty("error").GetString()));
        Assert.Equal(Other, record.SessionId);
        Assert.Equal("thread/resume", Method(Sent(chat.Resume("r4", Thread, "viewer-b")).Single()));
    }

    [Fact]
    public void Codex_reloads_skills_via_skills_list_and_reports_the_diff()
    {
        var (chat, record) = Open();
        var reloadAsk = chat.Commands("c1", "viewer-a");
        var req = Sent(reloadAsk).Single();
        Assert.Equal("skills/list", Method(req));
        Assert.True(req.GetProperty("params").GetProperty("forceReload").GetBoolean());

        var replied = chat.FromCli(J(Response(Id(req), """{"data":[{"cwd":"C:\\work","skills":[{"name":"deploy","shortDescription":"Deploy app","enabled":true},{"name":"hidden","description":"Off","enabled":false}]}]}""")), record, T0);
        var catalog = Of(replied.Single(e => e.Kind == ChatEffectKind.Frame));
        Assert.True(catalog.GetProperty("reload").GetBoolean());
        var cmdNames = catalog.GetProperty("commands").EnumerateArray().Select(c => c.GetProperty("name").GetString()).ToList();
        Assert.Equal(new[] { "review", "compact", "deploy" }, cmdNames);

        var reply = replied.Single(e => e.Kind == ChatEffectKind.Reply);
        var frame = J(Encoding.UTF8.GetString(reply.Data));
        Assert.Equal(("viewer-a", "commands", "c1", true, 1), (reply.Tag, frame.GetProperty("type").GetString(), frame.GetProperty("request").GetString(), frame.GetProperty("ok").GetBoolean(), frame.GetProperty("count").GetInt32()));
        Assert.Equal(new[] { "deploy" }, frame.GetProperty("added").EnumerateArray().Select(e => e.GetString()));
    }

    [Fact]
    public void A_rename_is_codexs_own_request_and_no_turn()
    {
        var (chat, record) = Open();
        var asked = chat.Rename("n1", "ship the thing", "viewer-a", record);
        var set = Sent(asked).Single();
        Assert.Equal(("thread/name/set", Thread, "ship the thing"), (Method(set), set.GetProperty("params").GetProperty("threadId").GetString(), set.GetProperty("params").GetProperty("name").GetString()));
        Assert.Single(asked);
        Assert.Equal("", record.Title);

        var answered = chat.FromCli(J(Response(Id(set), "{}")), record, T0);
        Assert.Empty(Sent(answered));
        Assert.Empty(Kept(answered));
        var title = Of(answered.Single(e => e.Kind == ChatEffectKind.Frame));
        Assert.Equal(("title", "ship the thing"), (Type(title), title.GetProperty("title").GetString()));
        var reply = answered.Single(e => e.Kind == ChatEffectKind.Reply);
        Assert.Equal(("viewer-a", """{"type":"renamed","request":"n1","ok":true,"name":"ship the thing"}"""), (reply.Tag, Raw(reply)));
        Assert.Equal("ship the thing", record.Title);
        Assert.NotEqual("busy", record.AgentStatus);

        // The first message does not take the title back, and what Codex then says of the name changes nothing.
        var turn = chat.FromViewer(J(UserSays("what is left to do")), record, T0);
        Assert.Equal("turn/start", Method(Sent(turn).Single()));
        Assert.DoesNotContain(chat.FromCli(J(Item("completed", UserItem("u1", "what is left to do"))), record, T0), e => e.Kind == ChatEffectKind.Frame);
        Assert.Equal("ship the thing", record.Title);
        Assert.Empty(chat.FromCli(J(Note("thread/name/updated", "{\"threadId\":\"" + Thread + "\",\"threadName\":\"ship the thing\"}")), record, T0));
        Assert.Equal("ship the thing", record.Title);
    }

    [Fact]
    public void A_rename_answered_after_the_chat_moved_on_does_not_name_the_conversation_it_moved_to()
    {
        var (chat, record) = Open();
        var set = Sent(chat.Rename("n1", "for the one left", "viewer-a", record)).Single();
        var resume = Sent(chat.Resume("r1", Other, "viewer-a")).Single();
        var seed = Sent(chat.FromCli(J(Response(Id(resume), ThreadResult.Replace("THREAD", Other).Replace("\"name\":null", "\"name\":\"Named thread\""))), record, T0)).Single(m => Method(m) == "thread/turns/list");
        chat.FromCli(J(Response(Id(seed), Page(null, Turn("o1", "completed", UserItem("ou1", "said there"), AgentItem("oa1", "answered there"))))), record, T0);
        Assert.Equal((Other, "Named thread"), (record.SessionId, record.Title));

        var late = chat.FromCli(J(Response(Id(set), "{}")), record, T0);
        Assert.Equal(("viewer-a", """{"type":"renamed","request":"n1","ok":true,"name":"for the one left"}"""), (late.Single().Tag, Raw(late.Single())));
        Assert.Equal("Named thread", record.Title);
    }

    [Fact]
    public void A_rename_codex_refuses_is_told_to_the_viewer_that_asked_and_one_before_any_thread_goes_nowhere()
    {
        var (chat, record) = Open();
        var set = Sent(chat.Rename("n1", "taken", "viewer-a", record)).Single();
        var refused = chat.FromCli(J(Failure(Id(set), "thread name must not be empty")), record, T0).Single();
        Assert.Equal((ChatEffectKind.Reply, "viewer-a", """{"type":"renamed","request":"n1","ok":false,"error":"thread name must not be empty"}"""), (refused.Kind, refused.Tag, Raw(refused)));
        Assert.Equal("", record.Title);

        var early = new CodexChat(@"C:\work", "", "", "", CodexChat.Full);
        var none = early.Rename("n2", "too soon", "viewer-b", new HostRecord()).Single();
        Assert.Equal((ChatEffectKind.Reply, "viewer-b", """{"type":"renamed","request":"n2","ok":false,"error":"There is no conversation to name yet."}"""), (none.Kind, none.Tag, Raw(none)));
    }

    [Fact]
    public void An_initial_title_on_a_new_thread_sets_codex_thread_name_and_survives_initial_prompt()
    {
        var chat = new CodexChat(@"C:\work", "", "", "", CodexChat.Full, initialTitle: "  Codex\nRefactor  ");
        var record = new HostRecord { Title = "Codex Refactor" };
        var hello = Sent(chat.Start()).Single();
        chat.FromViewer(J("""{"type":"user","message":{"role":"user","content":"Audit the whole repo"}}"""), record, T0);
        var next = Sent(chat.FromCli(J(Response(Id(hello), "{}")), record, T0));
        var started = Sent(chat.FromCli(J(Response(Id(next.Single(m => Method(m) == "thread/start")), ThreadResult.Replace("THREAD", Thread))), record, T0));

        int setPos = started.FindIndex(m => Method(m) == "thread/name/set");
        int turnPos = started.FindIndex(m => Method(m) == "turn/start");
        Assert.True(setPos >= 0 && turnPos > setPos);
        Assert.Equal(Thread, started[setPos].GetProperty("params").GetProperty("threadId").GetString());
        Assert.Equal("Codex Refactor", started[setPos].GetProperty("params").GetProperty("name").GetString());
        Assert.Equal("Codex Refactor", record.Title);
        Assert.DoesNotContain(chat.FromCli(J(Item("completed", UserItem("u1", "Audit the whole repo"))), record, T0), e => e.Kind == ChatEffectKind.Frame);
        Assert.Equal("Codex Refactor", record.Title);
        chat.FromCli(J(Note("thread/name/updated", "{\"threadId\":\"" + Thread + "\",\"threadName\":\"Newer Name\"}")), record, T0);
        Assert.Equal("Newer Name", record.Title);
        Assert.Empty(chat.FromCli(J(Response(Id(started[setPos]), "{}")), record, T0));
        Assert.Equal("Newer Name", record.Title);

        var resumed = new CodexChat(@"C:\work", Thread, "", "", CodexChat.Full, initialTitle: "Carried Preview");
        var rRec = new HostRecord();
        var h2 = Sent(resumed.Start()).Single();
        var n2 = Sent(resumed.FromCli(J(Response(Id(h2), "{}")), rRec, T0));
        var rOut = Sent(resumed.FromCli(J(Response(Id(n2.Single(m => Method(m) == "thread/resume")), ThreadResult.Replace("THREAD", Thread))), rRec, T0));
        Assert.DoesNotContain(rOut, m => Method(m) == "thread/name/set");
    }

    [Fact]
    public void A_name_given_to_the_thread_becomes_the_title_and_what_is_not_an_object_is_let_go()
    {
        var (chat, record) = Open();
        var named = chat.FromCli(J(Note("thread/name/updated", "{\"threadId\":\"" + Thread + "\",\"threadName\":\"Retry fix\"}")), record, T0);
        Assert.Equal(("Retry fix", "Retry fix"), (record.Title, Of(named.Single()).GetProperty("title").GetString()));
        // Named: what is said next does not rename it.
        Assert.DoesNotContain(chat.FromCli(J(Item("completed", UserItem("u9", "something else"))), record, T0), e => e.Kind == ChatEffectKind.Frame);
        foreach (string odd in new[] { "[]", "7", "{\"method\":\"turn/started\"}", "{\"method\":\"item/completed\",\"params\":[]}", "{\"id\":999,\"result\":{}}", "{\"method\":\"turn/completed\",\"params\":{\"threadId\":\"" + Thread + "\",\"turn\":null}}" })
            chat.FromCli(J(odd), record, T0);
        foreach (string odd in new[] { "{\"type\":\"user\"}", "{\"type\":\"user\",\"message\":7}", "{\"type\":\"control_response\",\"response\":5}", "{\"type\":\"control_request\",\"request\":[]}", "{}" })
            Assert.DoesNotContain(chat.FromViewer(J(odd), record, T0), e => e.Kind == ChatEffectKind.ToCli && Method(Of(e)) != "turn/start");
    }

    [Theory]
    [InlineData("--dangerously-bypass-approvals-and-sandbox", CodexChat.Full)]
    [InlineData("-m gpt-6-astra --yolo", CodexChat.Full)]
    [InlineData("", CodexChat.Ask)]
    [InlineData("--sandbox workspace-write", CodexChat.Ask)]
    public void A_new_codex_chat_asks_first_unless_the_decks_codex_flags_skip_approval(string flags, string mode) =>
        Assert.Equal(mode, HostManager.CodexChatMode(flags));

    [Fact]
    public void Codex_is_found_on_the_path_or_where_its_installer_puts_it_and_the_chat_command_is_its_app_server()
    {
        var exists = new HashSet<string>(StringComparer.OrdinalIgnoreCase) { @"D:\tools\codex.exe", @"C:\Users\x\AppData\Local\Programs\OpenAI\Codex\bin\codex.exe" };
        Assert.Equal(@"D:\tools\codex.exe", HostManager.FindCodexExe(@"C:\Windows;""D:\tools"";C:\other", @"C:\Users\x\AppData\Local", exists.Contains));
        Assert.Equal(@"C:\Users\x\AppData\Local\Programs\OpenAI\Codex\bin\codex.exe", HostManager.FindCodexExe(@"C:\Windows", @"C:\Users\x\AppData\Local", exists.Contains));
        Assert.Null(HostManager.FindCodexExe(@"C:\Windows", @"C:\nowhere", exists.Contains));
        var found = HostManager.CodexExeLocator;
        try
        {
            HostManager.CodexExeLocator = () => @"D:\tools\codex.exe";
            Assert.Equal("\"D:\\tools\\codex.exe\" app-server", HostManager.CodexChatCommand());
            Assert.Equal("\"D:\\tools\\codex.exe\" app-server", HostManager.TranslatedChatCommand(SessionProvider.Codex));
            HostManager.CodexExeLocator = () => null;
            Assert.Throws<InvalidOperationException>(() => HostManager.CodexChatCommand());
        }
        finally { HostManager.CodexExeLocator = found; }
    }

    [Fact]
    public void Agy_is_found_on_the_path_or_in_its_own_folder_and_OpenCode_through_its_npm_shim()
    {
        var exists = new HashSet<string>(StringComparer.OrdinalIgnoreCase) { @"D:\tools\agy.exe", @"C:\Users\x\AppData\Local\agy\bin\agy.exe" };
        Assert.Equal(@"D:\tools\agy.exe", HostManager.FindOnPath("agy.exe", @"C:\Windows;""D:\tools"";C:\other", exists.Contains, @"C:\Users\x\AppData\Local\agy\bin"));
        Assert.Equal(@"C:\Users\x\AppData\Local\agy\bin\agy.exe", HostManager.FindOnPath("agy.exe", @"C:\Windows; ;", exists.Contains, @"C:\Users\x\AppData\Local\agy\bin"));
        Assert.Null(HostManager.FindOnPath("agy.exe", @"C:\Windows", exists.Contains));

        var npm = new HashSet<string>(StringComparer.OrdinalIgnoreCase) { @"C:\nvm4w\nodejs\opencode.cmd", @"C:\nvm4w\nodejs\node_modules\@opencode\cli\bin\opencode.exe" };
        Assert.Equal(@"C:\nvm4w\nodejs\node_modules\@opencode\cli\bin\opencode.exe", HostManager.FindOpenCodeExe(@"C:\Windows;C:\nvm4w\nodejs", npm.Contains));
        Assert.Null(HostManager.FindOpenCodeExe(@"C:\Windows;C:\nvm4w\nodejs", p => p.EndsWith("opencode.cmd", StringComparison.OrdinalIgnoreCase)));
        Assert.Null(HostManager.FindOpenCodeExe(@"C:\Windows", npm.Contains));
        var native = new HashSet<string>(StringComparer.OrdinalIgnoreCase) { @"D:\bin\opencode.exe" };
        Assert.Equal(@"D:\bin\opencode.exe", HostManager.FindOpenCodeExe(@"C:\Windows;D:\bin", native.Contains));
    }

    [Fact]
    public void Goal_tracker_loads_on_thread_open_and_resumes_pauses_and_clears_via_codex_rpcs()
    {
        var chat = new CodexChat(@"C:\work", "", "", "", CodexChat.Full);
        var record = new HostRecord();
        var hello = Sent(chat.Start());
        var next = Sent(chat.FromCli(J(Response(Id(hello[0]), "{}")), record, T0));
        var opened = Sent(chat.FromCli(J(Response(Id(next.Single(m => Method(m) == "thread/start")), ThreadResult.Replace("THREAD", Thread))), record, T0));

        // Opening a thread asks Codex for its active goal.
        var goalGet = opened.Single(m => Method(m) == "thread/goal/get");
        Assert.Equal(Thread, goalGet.GetProperty("params").GetProperty("threadId").GetString());

        var loaded = chat.FromCli(J(Response(Id(goalGet), """{"goal":{"threadId":"THREAD","objective":"Ship Axe-Fx parity","status":"paused","tokenBudget":50000000,"tokensUsed":48436545,"timeUsedSeconds":366186,"createdAt":100,"updatedAt":200}}""".Replace("THREAD", Thread))), record, T0);
        var frame = Of(loaded.Single(e => e.Kind == ChatEffectKind.Frame));
        Assert.Equal("goal", Type(frame));
        Assert.Equal(("Ship Axe-Fx parity", "paused", 50000000L, 48436545L), (
            frame.GetProperty("goal").GetProperty("objective").GetString(),
            frame.GetProperty("goal").GetProperty("status").GetString(),
            frame.GetProperty("goal").GetProperty("tokenBudget").GetInt64(),
            frame.GetProperty("goal").GetProperty("tokensUsed").GetInt64()));
        Assert.Equal(frame.GetRawText(), chat.GoalFrame());

        // Clicking Resume sends thread/goal/set with status=active, preserving objective and tokenBudget.
        var resumeAsk = chat.FromViewer(J("""{"type":"control_request","request_id":"sd-set-g1","request":{"subtype":"set_goal","status":"active"}}"""), record, T0);
        var setReq = Sent(resumeAsk).Single();
        Assert.Equal("thread/goal/set", Method(setReq));
        var sp = setReq.GetProperty("params");
        Assert.Equal((Thread, "Ship Axe-Fx parity", "active", 50000000L, "user"), (
            sp.GetProperty("threadId").GetString(),
            sp.GetProperty("objective").GetString(),
            sp.GetProperty("status").GetString(),
            sp.GetProperty("tokenBudget").GetInt64(),
            sp.GetProperty("origin").GetString()));

        var setDone = chat.FromCli(J(Response(Id(setReq), """{"goal":{"threadId":"THREAD","objective":"Ship Axe-Fx parity","status":"active","tokenBudget":50000000,"tokensUsed":48436545,"timeUsedSeconds":366186,"createdAt":100,"updatedAt":201}}""".Replace("THREAD", Thread))), record, T0);
        Assert.Equal("active", Of(setDone.Single(e => e.Kind == ChatEffectKind.Frame)).GetProperty("goal").GetProperty("status").GetString());
        Assert.Equal("success", Passed(setDone).Single().GetProperty("response").GetProperty("subtype").GetString());

        // Live thread/goal/updated notification updates the frame.
        var pushed = chat.FromCli(J(Note("thread/goal/updated", """{"threadId":"THREAD","turnId":"t1","goal":{"threadId":"THREAD","objective":"Ship Axe-Fx parity","status":"complete","tokenBudget":null,"tokensUsed":49000000,"timeUsedSeconds":370000,"createdAt":100,"updatedAt":202}}""".Replace("THREAD", Thread))), record, T0);
        Assert.Equal("complete", Of(pushed.Single(e => e.Kind == ChatEffectKind.Frame)).GetProperty("goal").GetProperty("status").GetString());

        // Clicking Clear sends thread/goal/clear and broadcasts goal: null.
        var clearAsk = chat.FromViewer(J("""{"type":"control_request","request_id":"sd-set-g2","request":{"subtype":"clear_goal"}}"""), record, T0);
        var clearReq = Sent(clearAsk).Single();
        Assert.Equal(("thread/goal/clear", Thread, "user"), (Method(clearReq), clearReq.GetProperty("params").GetProperty("threadId").GetString(), clearReq.GetProperty("params").GetProperty("origin").GetString()));
        var cleared = chat.FromCli(J(Response(Id(clearReq), """{"cleared":true}""")), record, T0);
        Assert.Equal(JsonValueKind.Null, Of(cleared.Single(e => e.Kind == ChatEffectKind.Frame)).GetProperty("goal").ValueKind);
    }

    [Fact]
    public void Plan_updates_and_streaming_plan_deltas_forward_into_the_chat_stream()
    {
        var chat = new CodexChat(@"C:\work", "", "", "", CodexChat.Full);
        var record = new HostRecord();
        var hello = Sent(chat.Start());
        var next = Sent(chat.FromCli(J(Response(Id(hello[0]), "{}")), record, T0));
        chat.FromCli(J(Response(Id(next.Single(m => Method(m) == "thread/start")), ThreadResult.Replace("THREAD", Thread))), record, T0);
        var delta = chat.FromCli(J(Note("item/plan/delta", """{"threadId":"THREAD","turnId":"t1","itemId":"p1","delta":"## Plan"}""".Replace("THREAD", Thread))), record, T0);
        var live = Passed(delta).Single();
        Assert.Equal("text_delta", live.GetProperty("event").GetProperty("delta").GetProperty("type").GetString());
        Assert.Equal("## Plan", live.GetProperty("event").GetProperty("delta").GetProperty("text").GetString());

        var plan = chat.FromCli(J(Note("turn/plan/updated", """{"threadId":"THREAD","turnId":"t1","explanation":"Two steps left","plan":[{"step":"Inspect schema","status":"completed"},{"step":"Wire handler","status":"inProgress"},{"step":"Run tests","status":"pending"}]}""".Replace("THREAD", Thread))), record, T0);
        var line = Kept(plan).Single();
        Assert.Equal(("system", "plan_steps", "Two steps left"), (Type(line), line.GetProperty("subtype").GetString(), line.GetProperty("explanation").GetString()));
        var steps = line.GetProperty("steps");
        Assert.Equal(3, steps.GetArrayLength());
        Assert.Equal(("Inspect schema", "done"), (steps[0].GetProperty("title").GetString(), steps[0].GetProperty("status").GetString()));
        Assert.Equal(("Wire handler", "in_progress"), (steps[1].GetProperty("title").GetString(), steps[1].GetProperty("status").GetString()));
        Assert.Equal(("Run tests", "pending"), (steps[2].GetProperty("title").GetString(), steps[2].GetProperty("status").GetString()));
    }

    [Fact]
    public void Live_tool_deltas_turn_diff_token_usage_and_rate_limits_update_stream_and_state_frames()
    {
        var (chat, record) = Open();

        // Live command & file output deltas + MCP tool progress
        var cmdDelta = chat.FromCli(J(Note("item/commandExecution/outputDelta", """{"threadId":"THREAD","turnId":"t1","itemId":"c1","delta":"building...\n"}""".Replace("THREAD", Thread))), record, T0);
        var liveCmd = Passed(cmdDelta).Single();
        Assert.Equal(("system", "tool_output_delta", "c1", "building...\n"), (Type(liveCmd), liveCmd.GetProperty("subtype").GetString(), liveCmd.GetProperty("tool_use_id").GetString(), liveCmd.GetProperty("delta").GetString()));

        var fileDelta = chat.FromCli(J(Note("item/fileChange/outputDelta", """{"threadId":"THREAD","turnId":"t1","itemId":"f1","delta":"patched a.cs\n"}""".Replace("THREAD", Thread))), record, T0);
        Assert.Equal("f1", Passed(fileDelta).Single().GetProperty("tool_use_id").GetString());

        var mcpProg = chat.FromCli(J(Note("item/mcpToolCall/progress", """{"threadId":"THREAD","turnId":"t1","itemId":"m1","message":"Indexing 3/10"}""".Replace("THREAD", Thread))), record, T0);
        var liveMcp = Passed(mcpProg).Single();
        Assert.Equal(("tool_progress", "m1", "Indexing 3/10"), (liveMcp.GetProperty("subtype").GetString(), liveMcp.GetProperty("tool_use_id").GetString(), liveMcp.GetProperty("message").GetString()));

        // Turn diff update + clear on next turn start
        var diffFx = chat.FromCli(J(Note("turn/diff/updated", """{"threadId":"THREAD","turnId":"t1","diff":"diff --git a/a.cs b/a.cs\n+new line\n-old line"}""".Replace("THREAD", Thread))), record, T0);
        var diffFrame = Of(diffFx.Single(e => e.Kind == ChatEffectKind.Frame));
        Assert.Equal("turn_diff", Type(diffFrame));
        Assert.Contains("+new line", diffFrame.GetProperty("diff").GetString());

        // Token usage updates HostRecord + broadcasts usage frame
        var usageFx = chat.FromCli(J(Note("thread/tokenUsage/updated", """{"threadId":"THREAD","turnId":"t1","tokenUsage":{"total":{"totalTokens":85000,"inputTokens":70000,"cachedInputTokens":50000,"cacheWriteInputTokens":0,"outputTokens":15000,"reasoningOutputTokens":4000},"last":{"totalTokens":44000,"inputTokens":42000,"cachedInputTokens":30000,"cacheWriteInputTokens":0,"outputTokens":2000,"reasoningOutputTokens":500},"modelContextWindow":200000}}""".Replace("THREAD", Thread))), record, T0);
        Assert.Equal((42000L, 200000L), (record.ContextTokens, record.ContextWindow));
        var usageFrame = Of(usageFx.Single(e => e.Kind == ChatEffectKind.Frame));
        Assert.Equal(("usage", 42000L, 200000L, 85000L), (Type(usageFrame), usageFrame.GetProperty("contextTokens").GetInt64(), usageFrame.GetProperty("contextWindow").GetInt64(), usageFrame.GetProperty("totalTokens").GetInt64()));

        // Rate limits update + StateFrames carries all three for newly attaching viewers
        var rlFx = chat.FromCli(J(Note("account/rateLimits/updated", """{"rateLimits":{"limitId":"codex","limitName":"Codex","primary":{"usedPercent":78,"windowDurationMins":300,"resetsAt":1800000000},"secondary":{"usedPercent":35,"windowDurationMins":10080,"resetsAt":1800500000}}}""")), record, T0);
        var rlFrame = Of(rlFx.Single(e => e.Kind == ChatEffectKind.Frame));
        Assert.Equal(("rate_limits", 78), (Type(rlFrame), rlFrame.GetProperty("primary").GetProperty("usedPercent").GetInt32()));
        Assert.Equal(3, chat.StateFrames().Count);

        // Next turn clears the previous turn diff
        var nextTurn = chat.FromCli(J(Note("turn/started", """{"threadId":"THREAD","turn":{"id":"t2"}}""".Replace("THREAD", Thread))), record, T0);
        var clearedDiff = Of(nextTurn.Single(e => e.Kind == ChatEffectKind.Frame));
        Assert.Equal(("turn_diff", ""), (Type(clearedDiff), clearedDiff.GetProperty("diff").GetString()));
        Assert.Equal(2, chat.StateFrames().Count);
    }

    [Fact]
    public void Plan_mode_slash_review_compact_guardian_reviews_and_server_queue_work()
    {
        var (chat, record) = Open(model: "gpt-6-astra", effort: "high");

        // Plan mode sends collaborationMode: { mode: "plan", settings: ... } and untrusted approvalPolicy
        var setPlan = chat.FromViewer(J("""{"type":"control_request","request_id":"sd-set-p1","request":{"subtype":"set_permission_mode","mode":"plan"}}"""), record, T0);
        Assert.Equal("plan", record.PermissionMode);
        Assert.Equal("success", Passed(setPlan).Single().GetProperty("response").GetProperty("subtype").GetString());
        var turnReq = Sent(chat.FromViewer(J(UserSays("design it")), record, T0)).Single();
        var turnParams = turnReq.GetProperty("params");
        Assert.Equal("untrusted", turnParams.GetProperty("approvalPolicy").GetString());
        Assert.Equal("plan", turnParams.GetProperty("collaborationMode").GetProperty("mode").GetString());
        Assert.Equal("high", turnParams.GetProperty("collaborationMode").GetProperty("settings").GetProperty("reasoning_effort").GetString());
        // Finish turn so /compact and /review can run
        chat.FromCli(J(Response(Id(turnReq), """{"turn":{"id":"t1"}}""")), record, T0);
        chat.FromCli(J(Note("turn/completed", """{"threadId":"THREAD","turn":{"id":"t1","status":"completed"}}""".Replace("THREAD", Thread))), record, T0);

        // /compact calls thread/compact/start and thread/compacted emits compact_boundary
        var compactReq = Sent(chat.FromViewer(J(UserSays("/compact")), record, T0)).Single();
        Assert.Equal(("thread/compact/start", Thread), (Method(compactReq), compactReq.GetProperty("params").GetProperty("threadId").GetString()));
        var compacted = chat.FromCli(J(Note("thread/compacted", """{"threadId":"THREAD","turnId":"t1"}""".Replace("THREAD", Thread))), record, T0);
        Assert.Equal("compact_boundary", Kept(compacted).Single().GetProperty("subtype").GetString());

        // /review base main calls review/start with baseBranch target
        var reviewReq = Sent(chat.FromViewer(J(UserSays("/review base main")), record, T0)).Single();
        Assert.Equal("review/start", Method(reviewReq));
        Assert.Equal(("baseBranch", "main"), (reviewReq.GetProperty("params").GetProperty("target").GetProperty("type").GetString(), reviewReq.GetProperty("params").GetProperty("target").GetProperty("branch").GetString()));

        // Guardian review started -> live progress; denied -> durable guardian_denied; override -> approveGuardianDeniedAction -> guardian_approved
        var gStart = chat.FromCli(J(Note("item/autoApprovalReview/started", """{"threadId":"THREAD","turnId":"t2","reviewId":"rev-1","targetItemId":"cmd-1"}""".Replace("THREAD", Thread))), record, T0);
        Assert.Equal(("tool_progress", "cmd-1", "Guardian reviewing…"), (Passed(gStart).Single().GetProperty("subtype").GetString(), Passed(gStart).Single().GetProperty("tool_use_id").GetString(), Passed(gStart).Single().GetProperty("message").GetString()));

        var gDeny = chat.FromCli(J(Note("item/autoApprovalReview/completed", """{"threadId":"THREAD","turnId":"t2","reviewId":"rev-1","targetItemId":"cmd-1","review":{"status":"denied","riskLevel":"high","rationale":"Modifies system files"}}""".Replace("THREAD", Thread))), record, T0);
        var denied = Kept(gDeny).Single();
        Assert.Equal(("guardian_denied", "cmd-1", "rev-1", "high"), (denied.GetProperty("subtype").GetString(), denied.GetProperty("tool_use_id").GetString(), denied.GetProperty("review_id").GetString(), denied.GetProperty("risk_level").GetString()));

        var approveAsk = chat.FromViewer(J("""{"type":"control_request","request_id":"sd-set-g9","request":{"subtype":"approve_guardian","reviewId":"rev-1"}}"""), record, T0);
        var approveReq = Sent(approveAsk).Single();
        Assert.Equal(("thread/approveGuardianDeniedAction", Thread, "rev-1"), (Method(approveReq), approveReq.GetProperty("params").GetProperty("threadId").GetString(), approveReq.GetProperty("params").GetProperty("reviewId").GetString()));
        var approved = chat.FromCli(J(Response(Id(approveReq), "{}")), record, T0);
        Assert.Equal(("guardian_approved", "rev-1"), (Kept(approved).Single().GetProperty("subtype").GetString(), Kept(approved).Single().GetProperty("review_id").GetString()));

        // Server queue changed emits queue frame
        var qFx = chat.FromCli(J(Note("thread/queue/changed", """{"threadId":"THREAD","queuedSubmissions":[{"id":"q1"},{"id":"q2"}]}""".Replace("THREAD", Thread))), record, T0);
        Assert.Equal(("queue", 2), (Type(Of(qFx.Single(e => e.Kind == ChatEffectKind.Frame))), Of(qFx.Single(e => e.Kind == ChatEffectKind.Frame)).GetProperty("count").GetInt32()));
    }

    [Fact]
    public void Codex_mcp_status_reload_and_mcp_elicitation_round_trip_cleanly()
    {
        var (chat, record) = Open();

        // Reload chains config/mcpServer/reload -> mcpServerStatus/list -> mcp reply frame
        var reloadReq = Sent(chat.Mcp("m1", J("""{"type":"mcp","request":"m1","action":"reload"}"""), "v1")).Single();
        Assert.Equal("config/mcpServer/reload", Method(reloadReq));
        var listReq = Sent(chat.FromCli(J(Response(Id(reloadReq), "{}")), record, T0)).Single();
        Assert.Equal("mcpServerStatus/list", Method(listReq));
        var listed = chat.FromCli(J(Response(Id(listReq), """{"data":[{"name":"linear","authStatus":"loggedIn","tools":{"list_issues":{"description":"List issues"}}}]}""")), record, T0);
        var reply = listed.Single(e => e.Kind == ChatEffectKind.Reply);
        var mcpFrame = J(Encoding.UTF8.GetString(reply.Data));
        Assert.Equal(("v1", "mcp", "m1", true, "Codex"), (reply.Tag, Type(mcpFrame), mcpFrame.GetProperty("request").GetString(), mcpFrame.GetProperty("ok").GetBoolean(), mcpFrame.GetProperty("agent").GetString()));
        Assert.Equal("linear", mcpFrame.GetProperty("servers")[0].GetProperty("name").GetString());

        // MCP elicitation request becomes AskUserQuestion and answers with { action: "accept", content: { env: "prod" } }
        var asked = chat.FromCli(J("""{"id":99,"method":"mcpServer/elicitation/request","params":{"serverName":"deploy","message":"Choose target","requestedSchema":{"type":"object","properties":{"env":{"type":"string","title":"Environment","enum":["beta","prod"]}}}}}"""), record, T0);
        var card = Kept(asked).Single();
        Assert.Equal(("control_request", "AskUserQuestion"), (Type(card), card.GetProperty("request").GetProperty("tool_name").GetString()));
        string reqId = card.GetProperty("request_id").GetString()!;
        Assert.Equal("waiting", record.AgentStatus);

        var answered = chat.FromViewer(J("""{"type":"control_response","response":{"subtype":"success","request_id":"REQ","response":{"behavior":"allow","updatedInput":{"answers":{"Environment":"prod"},"elicit":{"env":"prod"}}}}}""".Replace("REQ", reqId)), record, T0);
        var cliRes = Sent(answered).Single();
        Assert.Equal(99, cliRes.GetProperty("id").GetInt32());
        Assert.Equal(("accept", "prod"), (cliRes.GetProperty("result").GetProperty("action").GetString(), cliRes.GetProperty("result").GetProperty("content").GetProperty("env").GetString()));
    }

    [Fact]
    public void Codex_fork_and_rewind_branch_and_revert_threads_with_turn_ids_on_user_messages()
    {
        var (chat, record) = Open();

        // User message carries turn_id from item/completed
        var uItem = chat.FromCli(J(Note("item/completed", """{"threadId":"THREAD","turnId":"turn-7","item":{"type":"userMessage","id":"u7","content":[{"type":"text","text":"hello"}]}}""".Replace("THREAD", Thread))), record, T0);
        Assert.Equal("turn-7", Kept(uItem).Single().GetProperty("turn_id").GetString());

        // Fork sends thread/fork with lastTurnId and switches to forked thread
        var forkReq = Sent(chat.Fork("f1", "u7", "turn-7", "v1")).Single();
        Assert.Equal("thread/fork", Method(forkReq));
        Assert.Equal((Thread, "turn-7", true), (forkReq.GetProperty("params").GetProperty("threadId").GetString(), forkReq.GetProperty("params").GetProperty("lastTurnId").GetString(), forkReq.GetProperty("params").GetProperty("excludeTurns").GetBoolean()));
        var forked = chat.FromCli(J(Response(Id(forkReq), ThreadResult.Replace("THREAD", Other))), record, T0);
        var fReply = J(Encoding.UTF8.GetString(forked.Single(e => e.Kind == ChatEffectKind.Reply).Data));
        Assert.Equal(("forked", "f1", true, Other), (Type(fReply), fReply.GetProperty("request").GetString(), fReply.GetProperty("ok").GetBoolean(), fReply.GetProperty("session").GetString()));
        Assert.Equal(Other, chat.Thread);
        // Complete the post-fork seed so the session is idle again
        var seedReq = Sent(forked).Single(m => Method(m) == "thread/turns/list");
        chat.FromCli(J(Response(Id(seedReq), Page(null))), record, T0);

        // Dry-run rewind replies immediately; real rewind sends thread/revert with beforeTurnId and reseeds
        var dry = chat.Rewind("rw1", "u7", "turn-7", true, "v1").Single();
        Assert.True(J(Encoding.UTF8.GetString(dry.Data)).GetProperty("dryRun").GetBoolean());
        var revReq = Sent(chat.Rewind("rw2", "u7", "turn-7", false, "v1")).Single();
        Assert.Equal(("thread/revert", Other, "turn-7"), (Method(revReq), revReq.GetProperty("params").GetProperty("threadId").GetString(), revReq.GetProperty("params").GetProperty("beforeTurnId").GetString()));
        var reverted = chat.FromCli(J(Response(Id(revReq), "{}")), record, T0);
        Assert.Contains(Sent(reverted), m => Method(m) == "thread/turns/list");
        Assert.True(J(Encoding.UTF8.GetString(reverted.Single(e => e.Kind == ChatEffectKind.Reply).Data)).GetProperty("ok").GetBoolean());
    }
}
