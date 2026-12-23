//! The ChatModel behaviours `Tests/js/chat.test.js` holds `wwwroot/chat.js` to, ported line for line where the
//! two can be compared, with the lines shaped as Claude Code 2.1.322 writes them in stream-json mode.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

use sd_chat_core::bars::{BarTone, steps_summary};
use sd_chat_core::display::{
    DisplayBlock, Interaction, RunState, SubView, ToolDetail, ToolOutput, ToolState, always_offer, plan_text, run_overview, tool_brief, tool_state, tool_view,
};
use sd_chat_core::gist::step_window;
use sd_chat_core::js::parse_iso8601;
use sd_chat_core::model::{
    ChatModel, ChatState, Decision, ItemBody, ItemKey, NoteKind, PAUSE_MS, RequestKind, SUB_SHOWN, SubEntry, Tone, ToolCall, ToolIdx, ToolResult, swarm_word,
};
use sd_chat_core::wire::{
    Catalog, ClientMessage, Goal, HOST_REPLAYS, HostFrame, HistoryAsk, RateLimits, Settings, Snapshot, Usage, Wire, bg_tasks_from_frame,
};
use serde_json::{Value, json};

// ---- lines ----

fn echo(text: &str) -> Value {
    json!({ "type": "user", "isReplay": true, "message": { "role": "user", "content": text }, "parent_tool_use_id": null })
}

fn said(text: &str) -> Value {
    json!({ "type": "assistant", "message": { "role": "assistant", "content": [{ "type": "text", "text": text }] }, "parent_tool_use_id": null })
}

fn thought(text: &str) -> Value {
    json!({ "type": "assistant", "message": { "role": "assistant", "content": [{ "type": "thinking", "thinking": text }] }, "parent_tool_use_id": null })
}

fn used(id: &str, name: &str, input: Value) -> Value {
    json!({ "type": "assistant", "message": { "role": "assistant", "content": [{ "type": "tool_use", "id": id, "name": name, "input": input }] }, "parent_tool_use_id": null })
}

fn returned_as(id: &str, content: Value, is_error: bool) -> Value {
    json!({ "type": "user", "message": { "role": "user", "content": [{ "type": "tool_result", "tool_use_id": id, "content": content, "is_error": is_error }] }, "parent_tool_use_id": null })
}

fn returned(id: &str, text: &str) -> Value {
    returned_as(id, json!(text), false)
}

fn done() -> Value {
    json!({ "type": "result", "subtype": "success", "is_error": false, "result": "ok" })
}

fn asks(request_id: &str, tool_use_id: &str, name: &str, input: Value) -> Value {
    json!({ "type": "control_request", "request_id": request_id, "request": { "subtype": "can_use_tool", "tool_name": name, "input": input, "tool_use_id": tool_use_id, "description": format!("wants to {name}") } })
}

fn stream(event: Value) -> Value {
    json!({ "type": "stream_event", "event": event, "parent_tool_use_id": null })
}

fn began(kind: &str) -> Value {
    stream(json!({ "type": "content_block_start", "content_block": { "type": kind } }))
}

fn grew(text: &str) -> Value {
    stream(json!({ "type": "content_block_delta", "delta": { "type": "text_delta", "text": text } }))
}

fn with(mut line: Value, extra: Value) -> Value {
    for (k, v) in extra.as_object().expect("an object") {
        line[k] = v.clone();
    }
    line
}

/// As read back from a transcript: marked as history, and not a replay.
fn hist(mut line: Value) -> Value {
    line.as_object_mut().expect("an object").remove("isReplay");
    line["history"] = json!(true);
    line
}

/// As the host reads it back from a transcript, with its place in the file.
fn old(at: i64, line: Value) -> Value {
    with(line, json!({ "history": true, "at": at, "uuid": format!("u{at}") }))
}

fn under(parent: &str, line: Value) -> Value {
    with(line, json!({ "parent_tool_use_id": parent }))
}

fn task(subtype: &str, tool_use_id: &str, extra: Value) -> Value {
    with(json!({ "type": "system", "subtype": subtype, "tool_use_id": tool_use_id, "task_id": "k1" }), extra)
}

fn roster(members: Value, title: &str) -> Value {
    json!({ "type": "system", "subtype": "swarm_roster", "title": title, "members": members })
}

fn member(name: &str, state: &str, activity: &str, steps: u32, failed: bool) -> Value {
    json!({ "name": name, "role": "worker", "state": state, "activity": activity, "steps": steps, "failed": failed })
}

fn posted(seq: Value, agent: &str, text: &str, timestamp: Option<&str>) -> Value {
    let mut line = json!({ "type": "system", "subtype": "swarm_post", "seq": seq, "agent": agent, "text": text });
    if let Some(t) = timestamp {
        line["timestamp"] = json!(t);
    }
    line
}

// ---- reading the model ----

fn feed(m: &mut ChatModel, lines: impl IntoIterator<Item = Value>) {
    for line in lines {
        m.ingest_durable_line(&line);
    }
}

fn answer(m: &mut ChatModel, wire: &str) {
    m.ingest_durable_line(&serde_json::from_str(wire).expect("wire is JSON"));
}

fn kind(body: &ItemBody) -> &'static str {
    match body {
        ItemBody::Time { .. } => "time",
        ItemBody::User(_) => "user",
        ItemBody::AssistantText(_) => "assistant",
        ItemBody::Thinking(_) => "thinking",
        ItemBody::Note(_) => "note",
        ItemBody::ToolRun(_) => "tools",
        ItemBody::Tool(_) => "tool",
        ItemBody::SwarmRoster(_) => "swarm",
        ItemBody::SwarmPost(_) => "post",
    }
}

fn kinds(m: &ChatModel) -> Vec<&'static str> {
    m.items().iter().map(|i| kind(&i.body)).collect()
}

fn text(body: &ItemBody) -> String {
    match body {
        ItemBody::User(u) => u.text.clone(),
        ItemBody::AssistantText(t) | ItemBody::Thinking(t) => t.text.clone(),
        ItemBody::Note(n) => n.text.clone(),
        _ => String::new(),
    }
}

fn text_at(m: &ChatModel, i: usize) -> String {
    text(&m.items()[i].body)
}

/// What a viewer shows of the conversation's words, `*` marking a message still being said.
fn shown(m: &ChatModel) -> Vec<String> {
    m.items()
        .iter()
        .filter_map(|i| match &i.body {
            ItemBody::User(u) => Some(format!("user:{}", u.text)),
            ItemBody::AssistantText(t) => Some(format!("assistant{}:{}", if t.draft { "*" } else { "" }, t.text)),
            ItemBody::Note(n) => Some(format!("note:{}", n.text)),
            _ => None,
        })
        .collect()
}

/// Every call of the conversation, in order, wherever it is drawn.
fn calls(m: &ChatModel) -> Vec<ToolIdx> {
    m.items()
        .iter()
        .flat_map(|i| match &i.body {
            ItemBody::ToolRun(list) => list.clone(),
            ItemBody::Tool(t) => vec![*t],
            _ => Vec::new(),
        })
        .collect()
}

fn call<'a>(m: &'a ChatModel, id: &str) -> &'a ToolCall {
    m.tool_by_id(id).unwrap_or_else(|| panic!("no call {id}"))
}

fn idx(m: &ChatModel, id: &str) -> ToolIdx {
    m.tool_index(id).unwrap_or_else(|| panic!("no call {id}"))
}

fn ids(m: &ChatModel, list: &[ToolIdx]) -> Vec<String> {
    list.iter().map(|&i| m.tool(i).id.clone()).collect()
}

fn run_at(m: &ChatModel, i: usize) -> Vec<ToolIdx> {
    match &m.items()[i].body {
        ItemBody::ToolRun(list) => list.clone(),
        other => panic!("item {i} is {}", kind(other)),
    }
}

fn result(text: &str, error: bool) -> Option<ToolResult> {
    Some(ToolResult { text: text.into(), error })
}

fn marks(m: &ChatModel) -> Vec<i64> {
    m.items()
        .iter()
        .filter_map(|i| match i.body {
            ItemBody::Time { at_ms } => Some(at_ms),
            _ => None,
        })
        .collect()
}

fn at_of(m: &ChatModel, i: usize) -> Option<i64> {
    match &m.items()[i].body {
        ItemBody::User(u) => u.at_ms,
        ItemBody::AssistantText(t) | ItemBody::Thinking(t) => t.at_ms,
        ItemBody::SwarmPost(p) => p.at_ms,
        ItemBody::Time { at_ms } => Some(*at_ms),
        _ => None,
    }
}

fn pending(m: &ChatModel, key: ItemKey) -> bool {
    match &m.item(key).expect("the message").body {
        ItemBody::User(u) => u.pending,
        _ => panic!("not a message"),
    }
}

fn keys(m: &ChatModel) -> Vec<ItemKey> {
    m.items().iter().map(|i| i.key).collect()
}

/// The rev of every call drawn in a row of its own or in a run, by id: a run draws again only the calls whose rev moved.
fn revs(m: &ChatModel) -> BTreeMap<String, u64> {
    calls(m).into_iter().map(|i| (m.tool(i).id.clone(), m.tool(i).rev)).collect()
}

fn moved(m: &mut ChatModel, change: impl FnOnce(&mut ChatModel)) -> Vec<String> {
    let before = revs(m);
    change(m);
    revs(m).into_iter().filter(|(id, rev)| before.get(id).copied().unwrap_or(0) != *rev).map(|(id, _)| id).collect()
}

// ---- times ----

fn day(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> i64 {
    parse_iso8601(&format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:00Z")).expect("a time")
}

fn iso(ms: i64) -> String {
    let days = ms.div_euclid(86_400_000);
    let rem = ms.rem_euclid(86_400_000);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{:03}Z", rem / 3_600_000, rem / 60_000 % 60, rem / 1000 % 60, rem % 1000)
}

fn stamped(line: Value, t: i64) -> Value {
    with(line, json!({ "timestamp": iso(t) }))
}

fn clocked(start: i64) -> (ChatModel, Arc<AtomicI64>) {
    let clock = Arc::new(AtomicI64::new(start));
    let read = clock.clone();
    (ChatModel::new().with_clock(Arc::new(move || read.load(Ordering::SeqCst))), clock)
}

#[test]
fn the_test_clock_writes_what_it_reads() {
    let t = day(2026, 11, 10, 23, 59) + 30_123;
    assert_eq!(iso(t), "2026-11-10T23:59:30.123Z");
    assert_eq!(parse_iso8601(&iso(t)), Some(t));
    assert_eq!(iso(day(2024, 2, 29, 0, 0)), "2024-02-29T00:00:00.000Z");
}

// ---- a turn ----

#[test]
fn a_finished_turn_reads_as_the_message_the_tool_with_its_result_and_the_reply() {
    let mut m = ChatModel::new();
    feed(&mut m, [echo("make the file"), used("t1", "Write", json!({ "file_path": "a.txt", "content": "x" })), returned("t1", "File created"), said("Done."), done()]);
    assert_eq!(kinds(&m), ["user", "tools", "assistant"]);
    assert_eq!(text_at(&m, 0), "make the file");
    assert_eq!(call(&m, "t1").result, result("File created", false));
    assert_eq!(text_at(&m, 2), "Done.");
    assert_eq!(m.state(), ChatState::Idle);
}

#[test]
fn a_tool_result_given_as_blocks_is_read_as_text_and_a_failed_one_is_marked() {
    let mut m = ChatModel::new();
    feed(&mut m, [used("t1", "Bash", json!({ "command": "false" })), returned_as("t1", json!([{ "type": "text", "text": "exit 1" }, { "type": "text", "text": "boom" }]), true)]);
    assert_eq!(call(&m, "t1").result, result("exit 1\nboom", true));
}

#[test]
fn streamed_text_becomes_the_finished_message_in_place_never_a_second_copy() {
    let mut m = ChatModel::new();
    m.ingest_live_line(&json!({ "type": "system", "subtype": "init", "session_id": "s1", "model": "claude-haiku-5-5" }));
    assert_eq!(m.model(), "claude-haiku-5-5");
    m.ingest_durable_line(&echo("hi"));
    m.ingest_live_line(&stream(json!({ "type": "message_start" })));
    m.ingest_live_line(&began("text"));
    m.ingest_live_line(&grew("Hel"));
    m.ingest_live_line(&grew("lo"));
    assert_eq!(kinds(&m), ["user", "assistant"]);
    assert_eq!(shown(&m), ["user:hi", "assistant*:Hello"]);
    let draft = m.items()[1].key;
    m.ingest_durable_line(&said("Hello there"));
    assert_eq!(kinds(&m), ["user", "assistant"]);
    assert_eq!(m.items()[1].key, draft);
    assert_eq!(shown(&m), ["user:hi", "assistant:Hello there"]);
}

#[test]
fn finished_messages_after_several_streamed_blocks_land_on_their_own_drafts_in_order() {
    let mut m = ChatModel::new();
    m.ingest_live_line(&stream(json!({ "type": "message_start" })));
    m.ingest_live_line(&began("text"));
    m.ingest_live_line(&grew("first"));
    m.ingest_live_line(&began("tool_use"));
    m.ingest_live_line(&began("text"));
    m.ingest_live_line(&grew("second"));
    feed(&mut m, [said("first."), used("t1", "Read", json!({ "file_path": "x" })), said("second.")]);
    assert_eq!(shown(&m), ["assistant:first.", "assistant:second."]);
}

#[test]
fn a_thinking_block_with_nothing_to_show_leaves_no_row_behind() {
    let mut m = ChatModel::new();
    m.ingest_live_line(&began("thinking"));
    m.ingest_durable_line(&thought(""));
    assert!(kinds(&m).is_empty());
    assert_eq!(m.take_dirty().removed.len(), 1);
    m.ingest_durable_line(&thought("weighing it"));
    assert_eq!(kinds(&m), ["thinking"]);
}

#[test]
fn consecutive_thinking_blocks_collapse_into_one_fold() {
    let thought_with = |uuid: &str, text: &str| {
        json!({ "type": "assistant", "uuid": uuid, "message": { "role": "assistant", "content": [{ "type": "thinking", "thinking": text }] }, "parent_tool_use_id": null })
    };
    let mut m = ChatModel::new();
    m.ingest_durable_line(&thought_with("msg_a:reasoning:0:t", "5184 = 12 + 4*"));
    m.ingest_durable_line(&thought_with("msg_a:reasoning:0:t.7405", "1296; next step."));
    m.ingest_durable_line(&thought_with("msg_b:reasoning:0:t", "Separate thought."));
    assert_eq!(kinds(&m), ["thinking"]);
    assert_eq!(text_at(&m, 0), "5184 = 12 + 4* 1296; next step.\n\nSeparate thought.");

    m.ingest_live_line(&began("thinking"));
    m.ingest_live_line(&stream(json!({ "type": "content_block_delta", "delta": { "type": "thinking_delta", "thinking": "Streamed thought." } })));
    m.ingest_durable_line(&thought_with("msg_c:reasoning:0:t", "Streamed thought."));
    assert_eq!(kinds(&m), ["thinking"]);
    assert_eq!(text_at(&m, 0), "5184 = 12 + 4* 1296; next step.\n\nSeparate thought.\n\nStreamed thought.");

    m.ingest_durable_line(&used("t1", "Read", json!({ "file_path": "x" })));
    m.ingest_durable_line(&thought_with("msg_d:reasoning:0:t", "After tool."));
    assert_eq!(kinds(&m), ["thinking", "tools", "thinking"]);

    let mut paged = ChatModel::new();
    paged.ingest_durable_line(&thought_with("msg_p:reasoning:0:t.2", "second half"));
    paged.prepend_history(&[thought_with("msg_p:reasoning:0:t", "first half")], None);
    assert_eq!(kinds(&paged), ["thinking"]);
    assert_eq!(text_at(&paged, 0), "first half second half");
}

#[test]
fn a_message_typed_here_shows_at_once_and_is_matched_with_the_session_copy_not_doubled() {
    let mut m = ChatModel::new();
    let mine = m.add_pending_user("do the thing", vec![], vec![], vec![]);
    assert!(pending(&m, mine));
    m.ingest_durable_line(&echo("do the thing"));
    assert_eq!(kinds(&m), ["user"]);
    assert!(!pending(&m, mine));
    m.ingest_durable_line(&echo("typed in another window"));
    assert_eq!(shown(&m), ["user:do the thing", "user:typed in another window"]);
}

// ---- asking the person ----

#[test]
fn a_permission_request_waits_for_an_answer_and_the_answer_closes_it() {
    let mut m = ChatModel::new();
    feed(&mut m, [echo("write it"), used("t1", "Write", json!({ "file_path": "a.txt" })), asks("r1", "t1", "Write", json!({ "file_path": "a.txt" }))]);
    assert_eq!(m.state(), ChatState::Waiting);
    let t1 = idx(&m, "t1");
    let req = m.request_of(t1).expect("a request").clone();
    assert!(req.open);
    assert_eq!(req.description, "wants to Write");
    answer(&mut m, &Wire::allow(&req, None, &[], None));
    let req = m.request_of(t1).expect("a request");
    assert!(!req.open);
    assert_eq!(req.decision, Decision::Allow);
    assert_eq!(m.state(), ChatState::Busy);
}

#[test]
fn a_declined_request_and_a_withdrawn_one_both_stop_waiting() {
    let mut m = ChatModel::new();
    feed(&mut m, [echo("go"), used("t1", "Bash", json!({ "command": "rm x" })), asks("r1", "t1", "Bash", json!({ "command": "rm x" }))]);
    let req = m.request_of(idx(&m, "t1")).expect("a request").clone();
    answer(&mut m, &Wire::deny(&req, None));
    assert_eq!(m.request_of(idx(&m, "t1")).expect("a request").decision, Decision::Deny);
    feed(&mut m, [used("t2", "Bash", json!({ "command": "ls" })), asks("r2", "t2", "Bash", json!({ "command": "ls" }))]);
    assert_eq!(m.state(), ChatState::Waiting);
    m.ingest_durable_line(&json!({ "type": "control_cancel_request", "request_id": "r2" }));
    assert_eq!(m.request_of(idx(&m, "t2")).expect("a request").decision, Decision::Cancelled);
    assert_eq!(m.state(), ChatState::Busy);
}

#[test]
fn a_question_carries_the_answer_that_was_given() {
    let mut m = ChatModel::new();
    let input = json!({ "questions": [{ "question": "Tea or coffee?", "header": "Drink", "multiSelect": false, "options": [{ "label": "Tea", "description": "Tea" }, { "label": "Coffee", "description": "Coffee" }] }] });
    feed(&mut m, [used("t1", "AskUserQuestion", input.clone()), asks("r1", "t1", "AskUserQuestion", input.clone())]);
    assert_eq!(kinds(&m), ["tool"]);
    let req = m.request_of(idx(&m, "t1")).expect("a request").clone();
    let picks = json!({ "Tea or coffee?": "Coffee" });
    let sent: Value = serde_json::from_str(&Wire::allow(&req, Some(&picks), &[], None)).expect("JSON");
    let updated = &sent["response"]["response"]["updatedInput"];
    assert_eq!(updated["answers"], picks);
    assert_eq!(updated["questions"], input["questions"]);
    assert!(updated.get("elicit").is_none());
    m.ingest_durable_line(&sent);
    assert_eq!(m.request_of(idx(&m, "t1")).expect("a request").answers, Some(picks));
    assert_eq!(tool_brief(&input), "Tea or coffee?");
}

#[test]
fn an_acp_elicitation_upgrades_an_existing_call_and_carries_structured_picks_beside_the_answers() {
    let mut m = ChatModel::new();
    m.ingest_durable_line(&used("t2", "AskUserQuestion", json!({ "questions": [{ "question": "Pick primary color?", "multiSelect": false, "options": [{ "label": "(Recommended) Red, bright", "description": "" }] }] })));
    let input = json!({ "questions": [
        { "key": "q1", "otherKey": "q1_other", "question": "Pick primary color?", "multiSelect": false, "allowOther": true, "options": [{ "id": "1", "label": "(Recommended) Red, bright", "description": "" }, { "id": "2", "label": "Blue", "description": "" }] },
        { "key": "q2", "otherKey": "q2_other", "question": "Pick toppings?", "multiSelect": true, "allowOther": true, "options": [{ "id": "1", "label": "Cheese, cheddar", "description": "" }, { "id": "2", "label": "Pepperoni", "description": "" }] },
    ] });
    m.ingest_durable_line(&asks("acp-e-1", "t2", "AskUserQuestion", input.clone()));
    assert_eq!(call(&m, "t2").name, "AskUserQuestion");
    assert_eq!(call(&m, "t2").input, input);
    let req = m.request_of(idx(&m, "t2")).expect("a request").clone();
    let answers = json!({ "Pick primary color?": "(Recommended) Red, bright", "Pick toppings?": "Cheese, cheddar, Pepperoni, Extra garlic, crispy" });
    let elicit = json!({ "q1": "1", "q2": ["1", "2"], "q2_other": "Extra garlic, crispy" });
    let sent: Value = serde_json::from_str(&Wire::allow(&req, Some(&answers), &[], Some(&elicit))).expect("JSON");
    assert_eq!(sent["response"]["response"]["updatedInput"]["elicit"], elicit);
    m.ingest_durable_line(&sent);
    let req = m.request_of(idx(&m, "t2")).expect("a request");
    assert!(!req.open);
    assert_eq!(req.answers.as_ref().expect("answers")["Pick primary color?"], "(Recommended) Red, bright");
    assert_eq!(tool_brief(&call(&m, "t2").input), "Pick primary color?");

    // A generic call inside a run is upgraded too when an elicitation arrives for it.
    feed(&mut m, [used("t3", "Ask question", json!({ "description": "Run ask_question" })), asks("acp-e-2", "t3", "AskUserQuestion", input.clone())]);
    assert_eq!(call(&m, "t3").name, "AskUserQuestion");
    assert_eq!(call(&m, "t3").input, input);
}

#[test]
fn a_request_keeps_what_the_cli_offers_to_remember_and_the_offer_is_put_in_words_or_not_made() {
    let mut m = ChatModel::new();
    m.ingest_durable_line(&used("t1", "Write", json!({ "file_path": "a.txt" })));
    let edits = vec![json!({ "type": "setMode", "mode": "acceptEdits", "destination": "session" })];
    m.ingest_durable_line(&json!({ "type": "control_request", "request_id": "r1", "request": { "subtype": "can_use_tool", "tool_name": "Write", "input": { "file_path": "a.txt" }, "tool_use_id": "t1", "permission_suggestions": edits } }));
    let req = m.request_of(idx(&m, "t1")).expect("a request").clone();
    assert_eq!(req.suggestions, edits);
    let offer = always_offer(&req.suggestions).expect("an offer");
    assert_eq!((offer.label.as_str(), offer.detail.as_str()), ("Allow all edits this session", ""));
    match tool_view(&m, idx(&m, "t1")).interaction {
        Interaction::Permission { always, .. } => assert_eq!(always, Some(offer)),
        other => panic!("{other:?}"),
    }

    let sent: Value = serde_json::from_str(&Wire::allow(&req, None, &req.suggestions, None)).expect("JSON");
    assert_eq!(sent["response"]["response"], json!({ "behavior": "allow", "updatedInput": { "file_path": "a.txt" }, "updatedPermissions": edits }));
    let bare: Value = serde_json::from_str(&Wire::allow(&req, None, &[], None)).expect("JSON");
    assert!(bare["response"]["response"].get("updatedPermissions").is_none());
    m.ingest_durable_line(&sent);
    assert_eq!(m.request_of(idx(&m, "t1")).expect("a request").granted, edits);

    let rule = json!({ "type": "addRules", "rules": [{ "toolName": "PowerShell", "ruleContent": "Get-Date" }, { "toolName": "Read" }], "behavior": "allow", "destination": "localSettings" });
    let at = |dest: &str| with(rule.clone(), json!({ "destination": dest }));
    let offer = always_offer(std::slice::from_ref(&rule)).expect("an offer");
    assert_eq!((offer.label.as_str(), offer.detail.as_str()), ("Always allow in this folder", "PowerShell: Get-Date\nRead"));
    assert_eq!(always_offer(&[at("session")]).expect("an offer").label, "Always allow this session");
    assert_eq!(always_offer(&[at("userSettings")]).expect("an offer").label, "Always allow everywhere");
    assert_eq!(always_offer(&[]), None);
    assert_eq!(always_offer(&[with(rule.clone(), json!({ "behavior": "deny" }))]), None);
    assert_eq!(always_offer(&[at("somewhereNew")]), None);
    assert_eq!(always_offer(&[rule.clone(), at("session")]), None);
    assert_eq!(always_offer(&[json!({ "type": "setMode", "mode": "bypassPermissions", "destination": "session" })]), None);
}

#[test]
fn a_plan_is_approved_into_a_mode_and_kept_planning_with_a_message() {
    let mut m = ChatModel::new();
    m.apply_frame(HostFrame::Settings(Settings::from_frame(&json!({ "mode": "plan", "resume": "bypassPermissions" }))));
    feed(&mut m, [used("p1", "ExitPlanMode", json!({ "plan": "# Plan" })), asks("r1", "p1", "ExitPlanMode", json!({ "plan": "# Plan" }))]);
    match tool_view(&m, idx(&m, "p1")).interaction {
        Interaction::Plan { request, text, exits } => {
            assert!(request.is_some());
            assert_eq!(text, "# Plan");
            assert_eq!(exits, ["bypassPermissions", "acceptEdits", "default"]);
        }
        other => panic!("{other:?}"),
    }
    let req = m.request_of(idx(&m, "p1")).expect("a request").clone();
    let mode = [json!({ "type": "setMode", "mode": "acceptEdits", "destination": "session" })];
    let approved: Value = serde_json::from_str(&Wire::allow(&req, None, &mode, None)).expect("JSON");
    assert_eq!(approved["response"]["response"]["updatedInput"], json!({ "plan": "# Plan" }));
    assert_eq!(approved["response"]["response"]["updatedPermissions"], json!(mode));
    let kept: Value = serde_json::from_str(&Wire::deny(&req, Some("keep planning"))).expect("JSON");
    assert_eq!(kept["response"]["response"], json!({ "behavior": "deny", "message": "keep planning" }));
    let plain: Value = serde_json::from_str(&Wire::deny(&req, None)).expect("JSON");
    assert_eq!(plain["response"]["response"]["message"], "The user declined this.");
}

#[test]
fn the_plan_is_read_from_the_request_for_approval_since_the_call_itself_can_carry_none() {
    let mut m = ChatModel::new();
    m.ingest_durable_line(&used("p1", "ExitPlanMode", json!({})));
    assert_eq!(plan_text(&m, idx(&m, "p1")), "");
    m.ingest_durable_line(&asks("r1", "p1", "ExitPlanMode", json!({ "plan": "# The plan", "planFilePath": "C:/x/plan.md" })));
    assert_eq!(plan_text(&m, idx(&m, "p1")), "# The plan");

    let mut back = ChatModel::new();
    back.ingest_durable_line(&with(used("p1", "ExitPlanMode", json!({})), json!({ "history": true })));
    let approval = ["User has approved your plan. You can now start coding.", "", "## Approved Plan:", "# The plan", "- one", ""].join("\n");
    back.ingest_durable_line(&with(returned("p1", &approval), json!({ "history": true })));
    assert_eq!(plan_text(&back, idx(&back, "p1")), "# The plan\n- one");

    let mut own = ChatModel::new();
    feed(&mut own, [used("a", "ExitPlanMode", json!({ "plan": "# In the call" })), used("b", "ExitPlanMode", json!({})), returned_as("b", json!("The user wants to keep planning."), true), used("c", "ExitPlanMode", json!({})), returned("c", "no marker here")]);
    assert_eq!(plan_text(&own, idx(&own, "a")), "# In the call");
    assert_eq!(plan_text(&own, idx(&own, "b")), "");
    assert_eq!(plan_text(&own, idx(&own, "c")), "");
}

#[test]
fn an_mcp_elicitation_is_a_question_card_answered_with_the_elicitation_shape() {
    let mut m = ChatModel::new();
    m.apply_frame(HostFrame::Catalog(Catalog::from_frame(&json!({ "agent": "Claude", "models": [], "commands": [], "modes": [], "mcp": true }))));
    assert!(m.catalog.mcp);
    m.ingest_durable_line(&json!({ "type": "control_request", "request_id": "req-e1", "request": {
        "subtype": "elicitation", "mcp_server_name": "github", "elicitation_id": "el-1", "message": "Pick repository",
        "requested_schema": { "type": "object", "properties": { "repo": { "type": "string", "title": "Repo", "enum": ["a", "b"] } } },
    } }));
    let tool = call(&m, "el-1");
    assert_eq!(tool.name, "AskUserQuestion");
    assert_eq!(tool.input["questions"][0]["key"], "repo");
    assert_eq!(tool.input["questions"][0]["header"], "MCP: github");
    assert_eq!(tool.input["questions"][0]["options"], json!([{ "id": "a", "label": "a" }, { "id": "b", "label": "b" }]));
    let req = m.request_of(idx(&m, "el-1")).expect("a request").clone();
    assert_eq!(req.kind, RequestKind::Elicitation);
    assert_eq!(tool_view(&m, idx(&m, "el-1")).interaction, Interaction::Question { request: tool.request, elicitation: true });

    let accept: Value = serde_json::from_str(&Wire::allow(&req, Some(&json!({ "Repo": "b" })), &[], Some(&json!({ "repo": "b" })))).expect("JSON");
    assert_eq!(accept["response"]["response"], json!({ "action": "accept", "content": { "repo": "b" } }));
    let decline: Value = serde_json::from_str(&Wire::deny(&req, None)).expect("JSON");
    assert_eq!(decline["response"]["response"], json!({ "action": "decline" }));
    m.ingest_durable_line(&accept);
    let req = m.request_of(idx(&m, "el-1")).expect("a request");
    assert!(!req.open);
    assert_eq!(req.decision, Decision::Allow);
    assert_eq!(req.answers, Some(json!({ "repo": "b" })));

    // One with no fields asks to accept what it says; one the server withdraws stops waiting.
    m.ingest_durable_line(&json!({ "type": "control_request", "request_id": "req-e2", "request": { "subtype": "elicitation", "mcp_server_name": "docs", "elicitation_id": "el-2", "message": "Sign in", "url": "https://example.test/login" } }));
    assert_eq!(call(&m, "el-2").input["questions"][0]["question"], "Sign in\nhttps://example.test/login");
    assert_eq!(m.state(), ChatState::Waiting);
    m.ingest_durable_line(&json!({ "type": "system", "subtype": "elicitation_complete", "elicitation_id": "el-2" }));
    assert_eq!(m.request_of(idx(&m, "el-2")).expect("a request").decision, Decision::Cancelled);
    assert_eq!(m.state(), ChatState::Idle);
}

// ---- ends of turns ----

#[test]
fn an_interrupt_keeps_what_was_said_so_far_and_marks_where_it_stopped() {
    let mut m = ChatModel::new();
    m.ingest_durable_line(&echo("count"));
    m.ingest_live_line(&began("text"));
    m.ingest_live_line(&grew("1\n2\n3"));
    m.ingest_durable_line(&json!({ "type": "user", "message": { "role": "user", "content": [{ "type": "text", "text": "[Request interrupted by user]" }] } }));
    m.ingest_durable_line(&json!({ "type": "result", "subtype": "error_during_execution", "is_error": true }));
    assert_eq!(shown(&m), ["user:count", "assistant:1\n2\n3", "note:Interrupted"]);
    assert_eq!(m.state(), ChatState::Idle);
}

#[test]
fn earlier_conversation_read_from_the_transcript_does_not_look_like_a_running_turn() {
    let mut m = ChatModel::new();
    feed(&mut m, [hist(echo("old question")), with(said("old answer"), json!({ "history": true }))]);
    assert_eq!(kinds(&m), ["user", "assistant"]);
    assert_eq!(m.state(), ChatState::Idle);
    m.ingest_durable_line(&echo("new question"));
    assert_eq!(m.state(), ChatState::Busy);
}

#[test]
fn a_failed_turn_says_why_a_subagent_stays_out_and_the_host_can_add_a_line() {
    let mut m = ChatModel::new();
    m.ingest_durable_line(&under("t9", said("inside a subagent")));
    m.ingest_durable_line(&json!({ "type": "result", "subtype": "error_max_turns", "is_error": true, "result": "" }));
    m.ingest_durable_line(&json!({ "type": "host", "subtype": "stderr", "text": "not logged in" }));
    m.ingest_durable_line(&json!({ "type": "result", "subtype": "error_during_execution", "is_error": true, "result": "x" }));
    m.ingest_durable_line(&json!({ "type": "result", "subtype": "success", "is_error": true, "result": "Credit balance is too low" }));
    let notes: Vec<(Tone, NoteKind, String)> = m
        .items()
        .iter()
        .filter_map(|i| match &i.body {
            ItemBody::Note(n) => Some((n.tone, n.kind, n.text.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(
        notes,
        [
            (Tone::Error, NoteKind::TurnError, "error max turns".to_string()),
            (Tone::Error, NoteKind::Stderr, "not logged in".to_string()),
            (Tone::Error, NoteKind::TurnError, "Credit balance is too low".to_string()),
        ]
    );
}

#[test]
fn text_the_cli_says_for_the_person_is_a_note_and_markup_meant_for_the_model_is_not_shown() {
    let mut m = ChatModel::new();
    m.ingest_durable_line(&json!({ "type": "user", "message": { "role": "user", "content": "Background task finished" } }));
    m.ingest_durable_line(&json!({ "type": "user", "message": { "role": "user", "content": "<task-notification>x</task-notification>" } }));
    assert_eq!(shown(&m), ["note:Background task finished"]);
}

#[test]
fn the_session_ending_closes_anything_still_open() {
    let mut m = ChatModel::new();
    feed(&mut m, [used("t1", "Write", json!({})), asks("r1", "t1", "Write", json!({}))]);
    m.exited(Some(1));
    assert_eq!(m.state(), ChatState::Ended);
    assert_eq!(m.exit_code(), Some(1));
    let req = m.request_of(idx(&m, "t1")).expect("a request");
    assert!(!req.open);
    assert_eq!(req.decision, Decision::Cancelled);
    assert!(call(&m, "t1").stopped);
}

#[test]
fn a_command_never_echoed_settles_when_its_turn_ends_and_a_late_echo_still_finds_it() {
    let mut m = ChatModel::new();
    let typed = m.add_pending_user("/context", vec![], vec![], vec![]);
    m.ingest_live_line(&json!({ "type": "system", "subtype": "init", "model": "claude-haiku-5-5" }));
    feed(&mut m, [said("## Context Usage"), done()]);
    assert!(!pending(&m, typed));
    assert_eq!(kinds(&m), ["user", "assistant"]);

    let late = m.add_pending_user("sent as the turn was ending", vec![], vec![], vec![]);
    m.ingest_durable_line(&done());
    assert!(!pending(&m, late));
    m.ingest_durable_line(&echo("sent as the turn was ending"));
    assert_eq!(kinds(&m).iter().filter(|k| **k == "user").count(), 2);
    feed(&mut m, [done(), echo("sent as the turn was ending")]);
    assert_eq!(kinds(&m).iter().filter(|k| **k == "user").count(), 3);
}

#[test]
fn what_a_local_command_printed_is_a_note_and_markup_meant_for_the_model_is_never_a_bubble() {
    let mut m = ChatModel::new();
    feed(
        &mut m,
        [
            echo("<local-command-stdout>Set model to `sonnet (claude-sonnet-5-5)`</local-command-stdout>"),
            hist(echo("<local-command-caveat>Caveat: generated by the user</local-command-caveat>")),
            hist(echo("<command-name>/model</command-name>")),
            echo("<local-command-stdout></local-command-stdout>"),
        ],
    );
    assert_eq!(shown(&m), ["note:Set model to `sonnet (claude-sonnet-5-5)`"]);
    assert_eq!(m.state(), ChatState::Idle);
}

#[test]
fn a_summary_of_earlier_conversation_and_a_compaction_are_notes() {
    let mut m = ChatModel::new();
    m.ingest_durable_line(&with(echo("The conversation so far: lots"), json!({ "compactSummary": true })));
    m.ingest_durable_line(&json!({ "type": "system", "subtype": "compact_boundary" }));
    m.ingest_durable_line(&json!({ "type": "system", "subtype": "api_retry", "error": { "message": "overloaded" } }));
    match &m.items()[0].body {
        ItemBody::Note(n) => {
            assert_eq!(n.kind, NoteKind::CompactSummary);
            assert_eq!(n.text, "Earlier conversation was summarized");
            assert_eq!(n.detail.as_deref(), Some("The conversation so far: lots"));
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(shown(&m)[1..], ["note:Conversation compacted", "note:overloaded"]);
}

#[test]
fn the_session_says_what_it_offers_and_what_is_in_force_and_a_refused_change_is_said_once() {
    let mut m = ChatModel::new();
    m.apply_frame(HostFrame::Catalog(Catalog::from_frame(&json!({ "type": "catalog", "models": [{ "value": "haiku", "resolved": "claude-haiku-5-5", "name": "Haiku", "efforts": ["low"] }], "commands": [{ "name": "compact", "description": "Summarize", "hint": "" }] }))));
    m.apply_frame(HostFrame::Settings(Settings::from_frame(&json!({ "type": "settings", "mode": "plan", "model": "claude-haiku-5-5", "effort": "low", "resume": "bypassPermissions" }))));
    assert_eq!(m.settings, Settings { mode: "plan".into(), model: "claude-haiku-5-5".into(), effort: "low".into(), resume: "bypassPermissions".into() });
    m.apply_frame(HostFrame::Settings(Settings::from_frame(&json!({ "type": "settings", "mode": "plan", "model": "claude-haiku-5-5", "effort": "low" }))));
    assert_eq!(m.settings.resume, "");
    assert_eq!(m.model(), "claude-haiku-5-5");
    assert_eq!(m.catalog.model_in_force(m.model(), "").map(|e| e.value.as_str()), Some("haiku"));
    m.reset();
    assert_eq!(m.catalog.commands.len(), 1);
    assert_eq!(m.settings.mode, "plan");

    m.ingest_live_line(&json!({ "type": "control_response", "response": { "subtype": "error", "request_id": "sd-set-abc", "error": "Unknown model: nope" } }));
    m.ingest_live_line(&json!({ "type": "control_response", "response": { "subtype": "success", "request_id": "sd-set-abd", "response": { "mode": "plan" } } }));
    m.ingest_live_line(&json!({ "type": "control_response", "response": { "subtype": "error", "request_id": "interrupt-1", "error": "nothing to interrupt" } }));
    assert_eq!(shown(&m), ["note:Unknown model: nope"]);
    assert!(matches!(&m.items()[0].body, ItemBody::Note(n) if n.tone == Tone::Error && n.kind == NoteKind::SettingRefused));
}

// ---- attachments ----

#[test]
fn a_message_sent_with_images_keeps_its_previews_and_is_matched_by_words_and_count() {
    let mut m = ChatModel::new();
    let mine = m.add_pending_user("what is this", vec!["blob:one".into(), "blob:two".into()], vec![], vec![]);
    m.ingest_durable_line(&json!({ "type": "user", "isReplay": true, "message": { "role": "user", "content": [{ "type": "text", "text": "what is this" }, { "type": "image", "source": { "type": "base64", "data": "", "omitted": 9 } }] } }));
    assert!(pending(&m, mine));
    let counts: Vec<(String, usize)> = m.items().iter().filter_map(|i| if let ItemBody::User(u) = &i.body { Some((u.text.clone(), u.image_count)) } else { None }).collect();
    assert_eq!(counts, [("what is this".to_string(), 0), ("what is this".to_string(), 1)]);
    m.ingest_durable_line(&json!({ "type": "user", "isReplay": true, "message": { "role": "user", "content": [{ "type": "text", "text": "what is this" }, { "type": "image", "source": {} }, { "type": "image", "source": {} }] } }));
    assert!(!pending(&m, mine));
    assert!(matches!(&m.item(mine).expect("mine").body, ItemBody::User(u) if u.images == ["blob:one", "blob:two"]));
    assert_eq!(m.items().len(), 2);

    m.ingest_durable_line(&json!({ "type": "user", "history": true, "message": { "role": "user", "content": [{ "type": "image", "source": {} }] } }));
    assert!(matches!(&m.items()[2].body, ItemBody::User(u) if u.text.is_empty() && u.image_count == 1));
}

#[test]
fn a_message_with_pdfs_and_one_with_audio_match_the_session_echo_by_text_and_count() {
    let mut m = ChatModel::new();
    let mine = m.add_pending_user("review this", vec![], vec!["invoice.pdf".into()], vec![]);
    m.ingest_durable_line(&json!({ "type": "user", "isReplay": true, "message": { "role": "user", "content": "review this" } }));
    assert!(pending(&m, mine));
    m.ingest_durable_line(&json!({ "type": "user", "isReplay": true, "message": { "role": "user", "content": [{ "type": "text", "text": "review this" }, { "type": "document", "title": "invoice.pdf", "source": { "type": "base64", "media_type": "application/pdf", "data": "", "omitted": 8 } }] } }));
    assert!(!pending(&m, mine));
    m.ingest_durable_line(&json!({ "type": "user", "history": true, "message": { "role": "user", "content": [{ "type": "document", "title": "spec.pdf", "source": { "type": "base64", "media_type": "application/pdf", "data": "", "omitted": 99 } }] } }));
    assert!(matches!(&m.items().last().expect("one").body, ItemBody::User(u) if u.text.is_empty() && u.doc_count == 1 && u.docs == ["spec.pdf"]));

    let mut a = ChatModel::new();
    a.apply_frame(HostFrame::Catalog(Catalog::from_frame(&json!({ "agent": "Antigravity", "models": [], "commands": [], "modes": [], "audio": true }))));
    assert!(a.catalog.audio);
    let note = a.add_pending_user("listen to this", vec![], vec![], vec!["note.wav".into()]);
    a.ingest_durable_line(&json!({ "type": "user", "isReplay": true, "message": { "role": "user", "content": [{ "type": "text", "text": "listen to this" }, { "type": "audio", "source": { "type": "base64", "media_type": "audio/wav", "data": "", "omitted": 8 } }] } }));
    assert_eq!(kinds(&a), ["user"]);
    assert!(!pending(&a, note));
    assert!(matches!(&a.items()[0].body, ItemBody::User(u) if u.audios == ["note.wav"]));
}

// ---- runs ----

#[test]
fn calls_made_one_after_another_are_one_run_and_words_a_question_or_a_plan_end_it() {
    let mut m = ChatModel::new();
    feed(&mut m, [echo("look around"), used("t1", "Read", json!({ "file_path": "a" })), used("t2", "Read", json!({ "file_path": "b" })), returned("t1", "A"), used("t3", "Grep", json!({ "pattern": "x" }))]);
    assert_eq!(kinds(&m), ["user", "tools"]);
    assert_eq!(ids(&m, &run_at(&m, 1)), ["t1", "t2", "t3"]);

    // A result repaints the run the call is drawn in, since the call has no row of its own.
    m.take_dirty();
    m.ingest_durable_line(&returned("t3", "hit"));
    assert_eq!(m.take_dirty().changed, [m.items()[1].key]);

    feed(
        &mut m,
        [
            said("Found it."),
            used("t4", "Edit", json!({ "file_path": "a", "old_string": "x", "new_string": "y" })),
            used("q1", "AskUserQuestion", json!({ "questions": [] })),
            used("t5", "Bash", json!({ "command": "ls" })),
            used("p1", "ExitPlanMode", json!({ "plan": "# Plan" })),
            used("t6", "Bash", json!({ "command": "pwd" })),
        ],
    );
    assert_eq!(kinds(&m), ["user", "tools", "assistant", "tools", "tool", "tools", "tool", "tools"]);
    let lengths: Vec<usize> = m.items().iter().filter_map(|i| if let ItemBody::ToolRun(l) = &i.body { Some(l.len()) } else { None }).collect();
    assert_eq!(lengths, [3, 1, 1, 1]);
    assert_eq!(ids(&m, &calls(&m)), ["t1", "t2", "t3", "t4", "q1", "t5", "p1", "t6"]);
}

#[test]
fn a_run_says_how_many_calls_it_holds_of_what_and_how_it_stands() {
    let mut m = ChatModel::new();
    feed(&mut m, [used("r1", "Read", json!({})), returned("r1", ""), used("r2", "Read", json!({})), returned("r2", ""), used("g1", "Grep", json!({})), returned("g1", "")]);
    let three = run_at(&m, 0);
    let o = run_overview(&m, &three);
    assert_eq!((o.words.as_str(), o.breakdown.as_str(), o.about.as_str(), o.failed, o.asking, o.running, o.state), ("3 tool calls", "Read 2, Grep", "", 0, false, false, RunState::Done));
    assert_eq!(o.going, idx(&m, "g1"));

    // Where its commands say what they are for, the run says that.
    feed(
        &mut m,
        [
            used("s1", "Shell", json!({ "command": "az webapp log tail", "summary": "Read the worker start lines" })),
            returned("s1", ""),
            used("s2", "Shell", json!({ "command": "a", "summary": "Start the review" })),
            used("s3", "Shell", json!({ "command": "b", "summary": "  " })),
            used("s4", "Shell", json!({ "command": "c", "summary": "Show the  changed files" })),
            used("b1", "Bash", json!({ "command": "npm test", "description": "Run the tests" })),
        ],
    );
    let r1 = idx(&m, "r1");
    assert_eq!(run_overview(&m, &[r1, idx(&m, "s1")]).about, "Read the worker start lines");
    assert_eq!(run_overview(&m, &[idx(&m, "s2"), idx(&m, "s3"), idx(&m, "s4")]).about, "Start the review · Show the changed files");
    assert_eq!(run_overview(&m, &[idx(&m, "b1"), r1]).about, "");

    // While a run is at work the call it names is the latest still going.
    feed(&mut m, [used("slow", "Agent", json!({})), used("quick", "Read", json!({})), returned("quick", "")]);
    assert_eq!(run_overview(&m, &[r1, idx(&m, "slow"), idx(&m, "quick")]).going, idx(&m, "slow"));
    feed(&mut m, [used("bad", "Bash", json!({})), returned_as("bad", json!("no"), true), used("open", "Bash", json!({}))]);
    assert_eq!(run_overview(&m, &[r1, idx(&m, "bad")]).state, RunState::Failed);
    assert_eq!(run_overview(&m, &[r1, idx(&m, "open")]).state, RunState::Running);

    feed(&mut m, [used("d1", "Bash", json!({})), asks("rd", "d1", "Bash", json!({}))]);
    let req = m.request_of(idx(&m, "d1")).expect("a request").clone();
    answer(&mut m, &Wire::deny(&req, None));
    assert_eq!(run_overview(&m, &[idx(&m, "d1"), r1]).state, RunState::Done);
    assert_eq!(tool_state(&m, idx(&m, "d1")), ToolState::Denied);

    // Waiting on the person outranks everything else that is true of the run.
    feed(&mut m, [used("w1", "Write", json!({})), asks("rw", "w1", "Write", json!({}))]);
    assert_eq!(run_overview(&m, &[idx(&m, "bad"), idx(&m, "w1")]).state, RunState::Asking);

    // A call cut off is not running.
    m.ingest_durable_line(&done());
    assert_eq!(run_overview(&m, &[r1, idx(&m, "open")]).state, RunState::Done);
    assert_eq!(tool_state(&m, idx(&m, "open")), ToolState::Stopped);
}

#[test]
fn a_call_read_back_from_the_transcript_without_its_result_was_cut_off_not_left_running() {
    let mut m = ChatModel::new();
    feed(&mut m, [old(100, echo("read it")), old(200, used("t1", "Read", json!({ "file_path": "a" }))), old(300, returned("t1", "text")), old(400, used("t2", "Bash", json!({ "command": "sleep 600" })))]);
    let flags: Vec<(String, bool, bool)> = calls(&m).iter().map(|&i| (m.tool(i).id.clone(), m.tool(i).result.is_some(), m.tool(i).stopped)).collect();
    assert_eq!(flags, [("t1".to_string(), true, true), ("t2".to_string(), false, true)]);
    let o = run_overview(&m, &run_at(&m, 1));
    assert_eq!((o.running, o.state), (false, RunState::Done));
    assert_eq!(m.state(), ChatState::Idle);
    m.ingest_durable_line(&used("t3", "Bash", json!({ "command": "sleep 1" })));
    assert!(run_overview(&m, &run_at(&m, 1)).running);
}

// ---- subagents ----

#[test]
fn what_a_subagent_does_is_kept_under_its_call_and_the_call_says_where_it_has_got_to() {
    let mut m = ChatModel::new();
    feed(
        &mut m,
        [
            echo("count the files"),
            used("a1", "Agent", json!({ "description": "Count files", "prompt": "Count the files in src." })),
            task("task_started", "a1", json!({ "description": "Count files", "is_backgrounded": false })),
            under("a1", json!({ "type": "user", "message": { "role": "user", "content": [{ "type": "text", "text": "Count the files in src." }] } })),
        ],
    );
    let agent = idx(&m, "a1");
    assert_eq!(m.live_step(agent), "");
    assert!(m.task_running(agent));

    m.take_dirty();
    feed(&mut m, [under("a1", used("c1", "Glob", json!({ "pattern": "src/**" }))), task("task_progress", "a1", json!({ "description": "Finding src/**", "last_tool_name": "Glob", "usage": { "tool_uses": 1 } }))]);
    assert_eq!(kinds(&m), ["user", "tool"]);
    assert_eq!(ids(&m, &calls(&m)), ["a1"]);
    let c1 = idx(&m, "c1");
    assert_eq!(m.tool(agent).children, [SubEntry::Tool(c1)]);
    assert_eq!(m.tool(c1).parent, Some(agent));
    assert_eq!(m.tool(c1).holder, None);
    // What is drawn again is the row holding the call, however deep the change was.
    assert_eq!(m.take_dirty().changed, [m.items()[1].key]);
    assert_eq!(m.live_step(agent), "Finding src/**");

    m.ingest_durable_line(&under("a1", returned("c1", "a.js b.js")));
    assert_eq!(m.tool(c1).result, result("a.js b.js", false));
    assert_eq!(m.take_dirty().changed, [m.items()[1].key]);
    m.ingest_durable_line(&under("a1", json!({ "type": "assistant", "message": { "role": "assistant", "content": [{ "type": "text", "text": "Two files." }, { "type": "tool_use", "id": "c2", "name": "Read", "input": { "file_path": "a.js" } }] } })));
    m.ingest_durable_line(&task("task_progress", "a1", json!({ "description": "Reading a.js", "usage": { "tool_uses": 2 } })));
    assert_eq!(m.tool(agent).children, [SubEntry::Tool(c1), SubEntry::Said("Two files.".into()), SubEntry::Tool(idx(&m, "c2"))]);
    assert_eq!(m.live_step(agent), "Reading a.js, 2 tool uses");
    assert!(run_overview(&m, &[agent]).running);
    let view = tool_view(&m, agent);
    assert_eq!(view.live_step, "Reading a.js, 2 tool uses");
    assert!(matches!(&view.subagents[..], [SubView::Tool(a), SubView::Said(s), SubView::Tool(b)] if a.id == "c1" && a.state == ToolState::Done && s == "Two files." && b.id == "c2" && b.state == ToolState::Running));

    m.ingest_durable_line(&task("task_notification", "a1", json!({ "status": "completed", "summary": "done" })));
    assert!(!m.task_running(agent));
    m.ingest_durable_line(&returned("a1", "There are 2 files."));
    assert_eq!(m.live_step(agent), "");
    assert_eq!(m.tool(agent).result, result("There are 2 files.", false));
    // Lines about a call this never saw are let go.
    feed(&mut m, [under("gone", used("c9", "Read", json!({}))), task("task_progress", "gone", json!({ "description": "x" }))]);
    assert_eq!(kinds(&m), ["user", "tool"]);
    // Each subagent is a line of its own; other calls still gather.
    feed(&mut m, [used("a2", "Agent", json!({ "description": "Another", "prompt": "p" })), used("r1", "Read", json!({ "file_path": "a" })), used("r2", "Read", json!({ "file_path": "b" }))]);
    assert_eq!(kinds(&m), ["user", "tool", "tool", "tools"]);
}

#[test]
fn a_question_from_inside_a_subagent_is_a_question_of_the_call_and_of_its_run() {
    let mut m = ChatModel::new();
    feed(&mut m, [used("r1", "Read", json!({ "file_path": "a" })), used("a1", "Agent", json!({ "description": "Tidy up", "prompt": "p" })), task("task_started", "a1", json!({ "description": "Tidy up" })), under("a1", used("c1", "Bash", json!({ "command": "del x" })))]);
    let agent = idx(&m, "a1");
    assert!(!m.asks(agent));
    m.take_dirty();
    m.ingest_durable_line(&asks("q1", "c1", "Bash", json!({ "command": "del x" })));
    assert_eq!(m.state(), ChatState::Waiting);
    assert!(m.request_of(idx(&m, "c1")).expect("a request").open);
    assert!(m.asks(agent));
    assert_eq!(run_overview(&m, &[idx(&m, "r1"), agent]).state, RunState::Asking);
    assert_eq!(tool_state(&m, agent), ToolState::Asking);
    assert!(tool_view(&m, agent).opens);
    assert_eq!(m.take_dirty().changed, [m.items()[1].key]);
    m.ingest_durable_line(&json!({ "type": "control_response", "response": { "subtype": "success", "request_id": "q1", "response": { "behavior": "allow", "updatedInput": {} } } }));
    assert!(!m.asks(agent));
}

#[test]
fn a_subagent_sent_to_the_background_is_at_work_after_its_call_returned_and_after_the_turn_ended() {
    let mut m = ChatModel::new();
    feed(
        &mut m,
        [
            used("a1", "Agent", json!({ "description": "Long job", "prompt": "p" })),
            task("task_started", "a1", json!({ "description": "Long job", "is_backgrounded": true })),
            returned("a1", "Started in the background."),
            under("a1", used("c1", "Bash", json!({ "command": "sleep 60" }))),
            task("task_progress", "a1", json!({ "description": "Running sleep 60", "usage": { "tool_uses": 1 } })),
            done(),
        ],
    );
    let agent = idx(&m, "a1");
    assert!(m.task_running(agent));
    assert!(!call(&m, "c1").stopped);
    assert_eq!(m.live_step(agent), "Running sleep 60");
    assert!(run_overview(&m, &[agent]).running);
    assert_eq!(tool_state(&m, agent), ToolState::Running);
    m.ingest_durable_line(&task("task_notification", "a1", json!({ "status": "completed" })));
    assert!(!m.task_running(agent));
    assert!(!run_overview(&m, &[agent]).running);

    // One in the foreground ends with the turn, its unfinished calls with it.
    let mut f = ChatModel::new();
    feed(&mut f, [used("a2", "Agent", json!({ "description": "Short job", "prompt": "p" })), task("task_started", "a2", json!({ "description": "Short job", "is_backgrounded": false })), under("a2", used("c2", "Bash", json!({ "command": "x" }))), done()]);
    assert!(!f.task_running(idx(&f, "a2")));
    assert!(call(&f, "c2").stopped);
}

#[test]
fn when_the_session_ends_a_background_subagent_and_its_calls_are_over_and_a_finished_call_is_as_it_was() {
    let mut m = ChatModel::new();
    feed(
        &mut m,
        [
            used("a1", "Agent", json!({ "description": "Long job", "prompt": "p" })),
            task("task_started", "a1", json!({ "description": "Long job", "is_backgrounded": true })),
            returned("a1", "Started in the background."),
            under("a1", used("c1", "Bash", json!({ "command": "sleep 60" }))),
            used("d1", "Read", json!({ "file_path": "x" })),
            returned("d1", "ok"),
            done(),
        ],
    );
    let agent = idx(&m, "a1");
    assert!(m.task_running(agent));
    m.exited(Some(0));
    assert!(!m.task_running(agent));
    assert!(!run_overview(&m, &[agent]).running);
    assert!(call(&m, "c1").stopped);
    assert!(!call(&m, "d1").stopped);
}

#[test]
fn a_subagent_that_has_reported_and_is_set_going_again_is_at_work_again() {
    let mut m = ChatModel::new();
    feed(&mut m, [used("a1", "Agent", json!({ "description": "File Lister", "prompt": "p" })), returned("a1", ""), task("task_started", "a1", json!({ "description": "File Lister", "is_backgrounded": true })), done()]);
    let agent = idx(&m, "a1");
    assert!(m.task_running(agent));
    m.ingest_durable_line(&task("task_notification", "a1", json!({ "status": "completed" })));
    assert!(!m.task_running(agent));
    m.ingest_durable_line(&task("task_started", "a1", json!({ "description": "File Lister", "is_backgrounded": true })));
    assert!(m.task_running(agent));
    assert!(run_overview(&m, &[agent]).running);
}

#[test]
fn a_subagent_shows_its_latest_steps_and_counts_the_ones_before() {
    let mut m = ChatModel::new();
    m.ingest_durable_line(&used("a1", "Agent", json!({ "prompt": "p" })));
    for n in 0..SUB_SHOWN + 5 {
        m.ingest_durable_line(&under("a1", said(&format!("step {n}"))));
    }
    let view = tool_view(&m, idx(&m, "a1"));
    assert_eq!(view.subagents.len(), SUB_SHOWN);
    assert_eq!(view.subagent_earlier, 5);
    assert_eq!(view.subagents[0], SubView::Said("step 5".into()));
    assert_eq!(view.detail, ToolDetail::SubagentPrompt("p".into()));
}

// ---- a timer, and calls a turn leaves running ----

#[test]
fn a_timer_left_running_when_the_turn_ends_is_still_running_and_done_when_it_reports() {
    let mut m = ChatModel::new();
    feed(&mut m, [echo("remind me"), used("s1", "Schedule", json!({ "DurationSeconds": 60 })), used("t1", "Bash", json!({ "command": "sleep 99" })), said("Scheduled."), done()]);
    assert!(call(&m, "t1").stopped);
    assert!(!call(&m, "s1").stopped);
    assert_eq!(call(&m, "s1").result, None);
    assert_eq!(tool_state(&m, idx(&m, "s1")), ToolState::Waiting);
    m.ingest_durable_line(&returned("s1", "fired"));
    assert_eq!(call(&m, "s1").result, result("fired", false));
    assert_eq!(tool_state(&m, idx(&m, "s1")), ToolState::Done);
    feed(&mut m, [echo("again"), used("s2", "Schedule", json!({ "DurationSeconds": 600 })), done(), echo("go on"), used("t2", "Bash", json!({ "command": "sleep 99" }))]);
    assert_eq!((call(&m, "s2").stopped, call(&m, "t2").stopped), (false, false));
    m.exited(Some(0));
    assert_eq!((call(&m, "s2").stopped, call(&m, "t2").stopped), (true, true));
    assert_eq!(call(&m, "s1").result, result("fired", false));

    let mut back = ChatModel::new();
    back.ingest_durable_line(&with(used("s9", "Schedule", json!({})), json!({ "history": true })));
    assert!(call(&back, "s9").stopped);
}

#[test]
fn calls_the_end_of_a_turn_says_are_still_running_are_not_cut_off_and_the_rest_are() {
    let mut m = ChatModel::new();
    feed(&mut m, [echo("run both"), used("b1", "Shell", json!({ "command": "long job" })), used("c1", "Shell", json!({ "command": "cut off" })), said("Waiting."), with(done(), json!({ "running": ["b1"] }))]);
    assert_eq!((call(&m, "b1").stopped, call(&m, "c1").stopped), (false, true));
    assert!(run_overview(&m, &calls(&m)).running);
    m.ingest_durable_line(&returned("b1", "finished"));
    assert_eq!(call(&m, "b1").result, result("finished", false));

    let mut plain = ChatModel::new();
    feed(&mut plain, [used("x1", "Shell", json!({})), with(done(), json!({ "running": "x1" }))]);
    assert!(call(&plain, "x1").stopped);
}

// ---- the advisor and other tools the service runs ----

fn advisor_call() -> Value {
    json!({ "type": "assistant", "message": { "id": "msg_1", "role": "assistant", "content": [{ "type": "server_tool_use", "id": "srvtoolu_014aFH", "name": "advisor", "input": {} }] }, "parent_tool_use_id": null })
}

fn advisor_result(content: Value) -> Value {
    json!({ "type": "assistant", "message": { "id": "msg_1", "role": "assistant", "content": [{ "type": "advisor_tool_result", "tool_use_id": "srvtoolu_014aFH", "content": content }] }, "parent_tool_use_id": null })
}

#[test]
fn a_consult_of_the_advisor_is_a_call_of_its_own_that_runs_until_its_result_comes() {
    let mut m = ChatModel::new();
    feed(&mut m, [used("t1", "Read", json!({ "file_path": "a.txt" })), advisor_call()]);
    assert_eq!(kinds(&m), ["tools", "tool"]);
    let advisor = call(&m, "srvtoolu_014aFH");
    assert_eq!((advisor.name.as_str(), advisor.result.is_none(), advisor.is_server_tool), ("Advisor", true, true));
    m.ingest_durable_line(&advisor_result(json!({ "type": "advisor_redacted_result", "encrypted_content": "EswDCioIFRgC" })));
    assert_eq!(call(&m, "srvtoolu_014aFH").result, result("Reviewed the conversation. Its advice went to the model and is not shown here.", false));
    m.ingest_durable_line(&said("advisor said yes"));
    assert_eq!(kinds(&m), ["tools", "tool", "assistant"]);

    let mut open = ChatModel::new();
    feed(&mut open, [advisor_call(), advisor_result(json!({ "type": "advisor_result", "text": "Check the empty case first." }))]);
    assert_eq!(call(&open, "srvtoolu_014aFH").result, result("Check the empty case first.", false));
    let mut down = ChatModel::new();
    feed(&mut down, [advisor_call(), advisor_result(json!({ "type": "advisor_tool_result_error", "error_code": "overloaded" }))]);
    assert_eq!(call(&down, "srvtoolu_014aFH").result, result("Advisor unavailable (overloaded)", true));
    let mut late = ChatModel::new();
    late.ingest_durable_line(&advisor_result(json!({ "type": "advisor_result", "text": "x" })));
    assert!(late.items().is_empty());

    let mut back = ChatModel::new();
    back.ingest_durable_line(&with(advisor_call(), json!({ "history": true })));
    assert!(call(&back, "srvtoolu_014aFH").stopped);
    back.ingest_durable_line(&with(advisor_result(json!({ "type": "advisor_redacted_result", "encrypted_content": "x" })), json!({ "history": true })));
    assert_eq!(call(&back, "srvtoolu_014aFH").result.as_ref().map(|r| r.error), Some(false));

    let mut web = ChatModel::new();
    web.ingest_durable_line(&json!({ "type": "assistant", "message": { "role": "assistant", "content": [{ "type": "server_tool_use", "id": "s1", "name": "web_search", "input": { "query": "windows conpty" } }] }, "parent_tool_use_id": null }));
    assert_eq!(kinds(&web), ["tools"]);
    assert_eq!((call(&web, "s1").name.as_str(), call(&web, "s1").input["query"].as_str()), ("web_search", Some("windows conpty")));
    web.ingest_durable_line(&json!({ "type": "assistant", "message": { "role": "assistant", "content": [{ "type": "web_search_tool_result", "tool_use_id": "s1", "content": [{ "type": "text", "text": "three results" }] }] }, "parent_tool_use_id": null }));
    assert_eq!(call(&web, "s1").result, result("three results", false));
}

// ---- earlier conversation ----

#[test]
fn the_oldest_message_shown_says_what_to_ask_the_host_for_its_place_else_its_uuid() {
    let mut m = ChatModel::new();
    assert_eq!(m.history_ask(), None);
    m.ingest_durable_line(&json!({ "type": "host", "subtype": "note", "text": "not a message" }));
    assert_eq!(m.history_ask(), None);
    feed(&mut m, [old(4200, echo("from the transcript")), old(4800, said("answer"))]);
    assert_eq!(m.history_ask(), Some(HistoryAsk { before: Some(4200), uuid: Some("u4200".into()) }));
    let mut placed = ChatModel::new();
    placed.ingest_durable_line(&with(echo("a place and no uuid"), json!({ "history": true, "at": 77 })));
    assert_eq!(placed.history_ask(), Some(HistoryAsk { before: Some(77), uuid: None }));

    let mut live = ChatModel::new();
    live.ingest_durable_line(&under("a1", with(used("c1", "Read", json!({})), json!({ "uuid": "sub" }))));
    live.ingest_durable_line(&with(said("live answer"), json!({ "uuid": "abc-1" })));
    assert_eq!(live.history_ask(), Some(HistoryAsk { before: None, uuid: Some("abc-1".into()) }));
    let mut bare = ChatModel::new();
    bare.ingest_durable_line(&said("no uuid at all"));
    assert_eq!(bare.history_ask(), None);
    m.reset();
    assert_eq!(m.history_ask(), None);

    // A message kept only because its turn was cut off is in the scrollback and nowhere else.
    let mut cut = ChatModel::new();
    cut.ingest_durable_line(&with(said("cut off"), json!({ "uuid": "cut-1", "partial": true })));
    assert_eq!(cut.history_ask(), None);
    cut.ingest_durable_line(&with(said("whole"), json!({ "uuid": "a-2" })));
    assert_eq!(cut.history_ask(), Some(HistoryAsk { before: None, uuid: Some("a-2".into()) }));
}

#[test]
fn a_page_of_earlier_conversation_goes_in_ahead_and_a_call_meets_the_result_that_came_before_it() {
    let mut m = ChatModel::new();
    feed(&mut m, [old(900, returned("t2", "the file")), old(950, said("It says hello.")), done()]);
    m.set_earlier(true);
    m.take_dirty();
    let shown_keys = keys(&m);

    let added = m.prepend_history(&[old(500, echo("read both")), old(600, used("t1", "Read", json!({ "file_path": "gone" }))), old(700, used("t2", "Read", json!({ "file_path": "a" })))], Some(480));
    assert_eq!(added, 2);
    assert_eq!(kinds(&m), ["user", "tools", "assistant"]);
    assert_eq!(keys(&m)[2..], shown_keys[..]);
    assert_eq!(m.take_dirty().changed, keys(&m)[..2]);
    let t1 = call(&m, "t1");
    assert!(t1.result.is_none() && t1.stopped);
    assert_eq!(call(&m, "t2").result, result("the file", false));
    assert_eq!(m.history_ask(), Some(HistoryAsk { before: Some(500), uuid: Some("u500".into()) }));
    assert!(m.earlier());

    assert_eq!(m.prepend_history(&[old(100, echo("the very first"))], None), 1);
    assert_eq!([text_at(&m, 0), text_at(&m, 1)], ["the very first", "read both"]);
    assert_eq!(m.history_ask(), Some(HistoryAsk { before: Some(100), uuid: Some("u100".into()) }));
    assert!(!m.earlier());

    m.set_earlier(true);
    assert_eq!(m.prepend_history(&[], None), 0);
    assert_eq!(m.history_ask(), Some(HistoryAsk { before: Some(100), uuid: Some("u100".into()) }));
    assert!(!m.earlier());
    // A call loaded from an earlier page is still the call a late line is about.
    m.ingest_durable_line(&returned("t1", "found after all"));
    assert_eq!(call(&m, "t1").result, result("found after all", false));
}

#[test]
fn a_run_of_calls_split_by_where_a_page_ends_is_one_run_once_the_page_is_in() {
    let mut m = ChatModel::new();
    feed(&mut m, [old(500, used("t3", "Read", json!({ "file_path": "c" }))), old(600, returned("t3", "c")), old(700, said("All read."))]);
    let run = m.items()[0].key;
    m.take_dirty();
    let added = m.prepend_history(&[old(100, echo("read three")), old(200, used("t1", "Read", json!({ "file_path": "a" }))), old(300, returned("t1", "a")), old(400, used("t2", "Read", json!({ "file_path": "b" })))], None);
    assert_eq!(added, 1);
    assert_eq!(kinds(&m), ["user", "tools", "assistant"]);
    // The run already on the page is the one kept, so it is drawn again where it stands.
    assert_eq!(m.items()[1].key, run);
    let list = run_at(&m, 1);
    assert_eq!(ids(&m, &list), ["t1", "t2", "t3"]);
    assert!(list.iter().all(|&i| m.tool(i).holder == Some(run)));
    assert_eq!(m.take_dirty().changed, [run, m.items()[0].key]);
    // A result for a call of the earlier half repaints the kept run.
    m.ingest_durable_line(&returned("t2", "b"));
    assert_eq!(m.take_dirty().changed, [run]);
    match &m.display_blocks()[1] {
        DisplayBlock::ToolRun { key, tools, .. } => {
            assert_eq!(*key, run);
            assert_eq!(tools.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), ["t1", "t2", "t3"]);
        }
        other => panic!("{other:?}"),
    }

    let mut apart = ChatModel::new();
    apart.ingest_durable_line(&old(500, used("t3", "Read", json!({}))));
    apart.prepend_history(&[old(200, used("t1", "Read", json!({}))), old(300, said("Now the next."))], None);
    assert_eq!(kinds(&apart), ["tools", "assistant", "tools"]);
}

#[test]
fn a_page_that_is_a_subagent_and_its_work_moves_the_place_to_ask_from_and_puts_the_work_under_its_call() {
    let mut m = ChatModel::new();
    m.ingest_durable_line(&with(said("It ran them all."), json!({ "uuid": "a-9" })));
    assert_eq!(m.oldest().map(|o| o.uuid.as_str()), Some("a-9"));
    m.prepend_history(
        &[
            with(used("c1", "Agent", json!({ "description": "File Lister", "prompt": "p" })), json!({ "uuid": "c1" })),
            with(returned("c1", ""), json!({ "uuid": "c1:r" })),
            task("task_started", "c1", json!({ "description": "File Lister", "is_backgrounded": true })),
            with(under("c1", used("s1", "Shell", json!({ "command": "dir" }))), json!({ "uuid": "s1" })),
            with(under("c1", returned("s1", "a.txt")), json!({ "uuid": "s1:r" })),
            task("task_notification", "c1", json!({ "status": "completed" })),
        ],
        Some(7),
    );
    assert_eq!(m.oldest().map(|o| o.uuid.as_str()), Some("c1"));
    assert!(m.earlier());
    assert_eq!(m.history_ask(), Some(HistoryAsk { before: None, uuid: Some("c1".into()) }));
    let agent = idx(&m, "c1");
    assert_eq!(m.tool(agent).children.len(), 1);
    assert_eq!(call(&m, "s1").result, result("a.txt", false));
    assert_eq!(call(&m, "s1").parent, Some(agent));
    assert!(!m.task_running(agent));

    let mut cut = ChatModel::new();
    cut.ingest_durable_line(&with(said("It ran them all."), json!({ "uuid": "a-9" })));
    cut.prepend_history(&[with(under("c1", used("s1", "Shell", json!({ "command": "dir" }))), json!({ "uuid": "s1" })), task("task_notification", "c1", json!({ "status": "completed" }))], Some(7));
    assert_eq!(cut.oldest().map(|o| o.uuid.as_str()), Some("a-9"));
    assert!(calls(&cut).is_empty());
}

// ---- times ----

#[test]
fn a_conversation_starts_with_its_time_and_says_the_time_again_after_an_hour_of_quiet() {
    let mut m = ChatModel::new();
    let t = [day(2026, 11, 10, 10, 0), day(2026, 11, 10, 10, 5), day(2026, 11, 10, 11, 4), day(2026, 11, 10, 11, 5), day(2026, 11, 10, 12, 5), day(2026, 11, 10, 12, 6)];
    feed(&mut m, [stamped(echo("one"), t[0]), stamped(said("first"), t[1]), stamped(echo("two"), t[2]), stamped(said("second"), t[3]), stamped(echo("three"), t[4]), stamped(said("third"), t[5])]);
    assert_eq!(kinds(&m), ["time", "user", "assistant", "user", "assistant", "time", "user", "assistant"]);
    assert_eq!(marks(&m), [t[0], t[4]]);
    assert_eq!(m.last_at(), Some(t[5]));
    assert_eq!(at_of(&m, 1), Some(t[0]));
    assert!(m.is_dirty(m.items()[0].key) && m.is_dirty(m.items()[5].key));
    assert!(matches!(m.display_blocks()[5], DisplayBlock::TimeDivider { at_ms, .. } if at_ms == t[4]));
}

#[test]
fn a_new_day_is_said_even_when_little_time_has_passed() {
    let mut m = ChatModel::new();
    let (late, early) = (day(2026, 11, 10, 23, 50), day(2026, 11, 11, 0, 10));
    feed(&mut m, [stamped(echo("before midnight"), late), stamped(said("ok"), late + 60_000), stamped(echo("after midnight"), early)]);
    assert_eq!(kinds(&m), ["time", "user", "assistant", "time", "user"]);
    assert_eq!(marks(&m), [late, early]);

    // A day is the person's own: two hours east of UTC, 23:50 and 00:10 UTC are the same day.
    let mut east = ChatModel::new().with_local_offset(Arc::new(|_| 2 * 3_600_000));
    feed(&mut east, [stamped(echo("before midnight"), late), stamped(said("ok"), late + 60_000), stamped(echo("after midnight"), early)]);
    assert_eq!(marks(&east), [late]);
}

#[test]
fn lines_that_carry_no_time_get_no_marks_and_neither_does_a_subagents_side() {
    let mut m = ChatModel::new();
    feed(&mut m, [echo("hello"), said("hi"), done()]);
    assert_eq!(kinds(&m), ["user", "assistant"]);
    assert_eq!(m.last_at(), None);
    let t = day(2026, 11, 10, 10, 0);
    feed(&mut m, [stamped(echo("run it"), t), stamped(used("a1", "Agent", json!({ "prompt": "look" })), t + 1000), stamped(under("a1", said("from the subagent")), t + 3 * PAUSE_MS)]);
    assert_eq!(m.last_at(), Some(t + 1000));
    assert_eq!(m.mark_at(), None);
}

#[test]
fn times_that_go_backwards_are_not_a_pause_and_do_not_move_the_clock() {
    let mut m = ChatModel::new();
    let t = day(2026, 11, 10, 10, 0);
    feed(&mut m, [stamped(echo("one"), t), stamped(said("reply"), t + 30 * 60_000), stamped(echo("queued earlier"), t + 10 * 60_000)]);
    assert_eq!(m.last_at(), Some(t + 30 * 60_000));
    m.ingest_durable_line(&stamped(said("again"), t + 75 * 60_000));
    assert_eq!(marks(&m), [t]);
    assert_eq!(m.last_at(), Some(t + 75 * 60_000));
}

#[test]
fn a_pause_that_ends_in_a_tools_result_is_said_ahead_of_the_next_thing_shown() {
    let mut m = ChatModel::new();
    let t = day(2026, 11, 10, 10, 0);
    let back = t + 150 * 60_000;
    feed(&mut m, [stamped(echo("build it"), t), stamped(used("t1", "Bash", json!({ "command": "make" })), t + 60_000), stamped(returned("t1", "built"), back)]);
    assert_eq!(kinds(&m), ["time", "user", "tools"]);
    assert_eq!(m.mark_at(), Some(back));
    m.ingest_durable_line(&stamped(said("Built."), back + 30_000));
    assert_eq!(kinds(&m), ["time", "user", "tools", "time", "assistant"]);
    assert_eq!(marks(&m), [t, back]);
    assert_eq!(m.mark_at(), None);
}

#[test]
fn a_message_sent_from_here_is_timed_by_this_viewers_clock_until_the_sessions_own_copy_says_when() {
    let start = day(2026, 11, 10, 10, 0);
    let (mut m, clock) = clocked(start);
    m.add_pending_user("hello", vec![], vec![], vec![]);
    assert_eq!(kinds(&m), ["time", "user"]);
    assert_eq!(at_of(&m, 1), Some(start));
    m.ingest_durable_line(&stamped(echo("hello"), start + 2000));
    assert_eq!(kinds(&m), ["time", "user"]);
    assert_eq!(at_of(&m, 1), Some(start + 2000));
    let later = start + 20 * 60_000;
    clock.store(later, Ordering::SeqCst);
    let more = m.add_pending_user("more", vec![], vec![], vec![]);
    assert_eq!(kinds(&m), ["time", "user", "user"]);
    assert_eq!(at_of(&m, 2), Some(later));
    m.ingest_durable_line(&echo("more"));
    assert!(!pending(&m, more));
    assert_eq!(at_of(&m, 2), Some(later));
    assert_eq!(m.last_activity_ms(), Some(later));
}

#[test]
fn a_reply_that_streams_in_after_a_long_quiet_has_its_time_above_it_once() {
    let start = day(2026, 11, 10, 10, 0);
    let (mut m, clock) = clocked(start);
    feed(&mut m, [stamped(echo("wake me later"), start), stamped(said("Will do."), start + 5000), done()]);
    let later = start + 3 * PAUSE_MS;
    clock.store(later, Ordering::SeqCst);
    m.ingest_live_line(&began("text"));
    m.ingest_live_line(&grew("It is later."));
    assert_eq!(kinds(&m), ["time", "user", "assistant", "time", "assistant"]);
    assert_eq!(at_of(&m, 3), Some(later));
    m.ingest_durable_line(&stamped(said("It is later."), later + 4000));
    assert_eq!(kinds(&m), ["time", "user", "assistant", "time", "assistant"]);
    assert_eq!(shown(&m).last().map(String::as_str), Some("assistant:It is later."));
}

#[test]
fn earlier_conversation_put_ahead_takes_the_top_time_away_when_there_was_no_pause_there() {
    let mut m = ChatModel::new();
    let t = day(2026, 11, 10, 12, 0);
    feed(&mut m, [stamped(echo("later question"), t), stamped(said("later answer"), t + 60_000)]);
    assert_eq!(kinds(&m), ["time", "user", "assistant"]);
    let top = m.items()[0].key;
    m.take_dirty();
    m.prepend_history(&[stamped(echo("earlier question"), t - 30 * 60_000), stamped(said("earlier answer"), t - 20 * 60_000)], None);
    assert_eq!(kinds(&m), ["time", "user", "assistant", "user", "assistant"]);
    assert_eq!(marks(&m), [t - 30 * 60_000]);
    assert!(m.item(top).is_none());
    assert!(m.is_dirty(top));
    assert!(m.take_dirty().removed.contains(&top));
    assert_eq!(m.last_at(), Some(t + 60_000));
}

#[test]
fn earlier_conversation_put_ahead_keeps_the_top_time_when_there_was_a_pause_there() {
    let mut m = ChatModel::new();
    let t = day(2026, 11, 10, 12, 0);
    feed(&mut m, [stamped(echo("later question"), t), stamped(said("later answer"), t + 60_000)]);
    m.prepend_history(&[stamped(echo("earlier question"), t - 3 * PAUSE_MS), stamped(said("earlier answer"), t - 3 * PAUSE_MS + 60_000)], None);
    assert_eq!(kinds(&m), ["time", "user", "assistant", "time", "user", "assistant"]);
    assert_eq!(marks(&m), [t - 3 * PAUSE_MS, t]);
}

#[test]
fn a_run_cut_by_where_a_page_ends_is_one_run_again_with_no_time_between_its_halves() {
    let mut m = ChatModel::new();
    let t = day(2026, 11, 10, 10, 0);
    feed(&mut m, [stamped(used("t2", "Read", json!({ "file_path": "b" })), t + 120_000), stamped(returned("t2", "b"), t + 121_000)]);
    assert_eq!(kinds(&m), ["time", "tools"]);
    m.prepend_history(&[stamped(echo("read both"), t), stamped(used("t1", "Read", json!({ "file_path": "a" })), t + 60_000), stamped(returned("t1", "a"), t + 61_000)], None);
    assert_eq!(kinds(&m), ["time", "user", "tools"]);
    assert_eq!(ids(&m, &calls(&m)), ["t1", "t2"]);
}

#[test]
fn a_pause_the_earlier_page_ended_on_is_said_where_the_shown_part_begins() {
    let t = day(2026, 11, 10, 9, 0);
    let back = t + 2 * PAUSE_MS;
    let older = [stamped(echo("build it"), t), stamped(used("t1", "Bash", json!({ "command": "make" })), t + 60_000), stamped(returned("t1", "built"), back)];
    let mut with_time = ChatModel::new();
    with_time.ingest_durable_line(&stamped(said("Built."), back + 30_000));
    with_time.prepend_history(&older, None);
    assert_eq!(kinds(&with_time), ["time", "user", "tools", "time", "assistant"]);
    let mut without = ChatModel::new();
    without.ingest_durable_line(&said("Built."));
    without.prepend_history(&older, None);
    assert_eq!(kinds(&without), ["time", "user", "tools", "time", "assistant"]);
    assert_eq!(marks(&without), [t, back]);
}

#[test]
fn starting_over_forgets_the_clock() {
    let mut m = ChatModel::new();
    let t = day(2026, 11, 10, 10, 0);
    feed(&mut m, [stamped(echo("one"), t), stamped(returned("nothing", "x"), t + 2 * PAUSE_MS)]);
    assert_eq!(m.mark_at(), Some(t + 2 * PAUSE_MS));
    m.reset();
    assert_eq!((m.last_at(), m.mark_at()), (None, None));
    m.ingest_durable_line(&stamped(echo("another conversation"), t - 5 * PAUSE_MS));
    assert_eq!(marks(&m), [t - 5 * PAUSE_MS]);
}

#[test]
fn a_pause_is_the_start_an_hour_or_a_change_of_day() {
    let m = ChatModel::new();
    let t = day(2026, 11, 10, 10, 0);
    assert!(m.pause_before(None, t));
    assert!(!m.pause_before(Some(t), t + PAUSE_MS - 1));
    assert!(m.pause_before(Some(t), t + PAUSE_MS));
    assert!(m.pause_before(Some(day(2026, 11, 10, 23, 59)), day(2026, 11, 11, 0, 1)));
    assert_eq!(PAUSE_MS, 3_600_000);
}

// ---- every viewer shows the same, whenever it attached ----

#[test]
fn a_viewer_told_what_is_being_said_whole_shows_what_one_that_watched_it_grow_shows() {
    let (mut watched, mut late) = (ChatModel::new(), ChatModel::new());
    for m in [&mut watched, &mut late] {
        m.ingest_durable_line(&echo("go"));
    }
    for line in [began("text"), grew("half "), grew("said")] {
        watched.ingest_live_line(&line);
    }
    for line in [began("text"), grew("half said")] {
        late.ingest_live_line(&line);
    }
    assert_eq!(shown(&late), shown(&watched));
    assert_eq!(shown(&late), ["user:go", "assistant*:half said"]);
    for m in [&mut watched, &mut late] {
        m.ingest_live_line(&grew(" and done"));
        feed(m, [said("half said and done"), done()]);
    }
    assert_eq!(shown(&late), shown(&watched));
    assert_eq!(shown(&late), ["user:go", "assistant:half said and done"]);
}

#[test]
fn a_turn_interrupted_mid_reply_leaves_the_same_in_a_viewer_that_watched_and_one_that_reads_later() {
    let lines = [
        echo("go"),
        with(said("half said"), json!({ "partial": true })),
        json!({ "type": "user", "message": { "role": "user", "content": [{ "type": "text", "text": "[Request interrupted by user]" }] } }),
        json!({ "type": "result", "subtype": "error_during_execution", "is_error": true }),
    ];
    let (mut watched, mut later) = (ChatModel::new(), ChatModel::new());
    watched.ingest_durable_line(&lines[0]);
    for line in [began("text"), grew("half "), grew("said")] {
        watched.ingest_live_line(&line);
    }
    feed(&mut watched, lines[1..].iter().cloned());
    feed(&mut later, lines.iter().cloned());
    assert_eq!(shown(&later), shown(&watched));
    assert_eq!(shown(&later), ["user:go", "assistant:half said", "note:Interrupted"]);
    assert!(matches!(&later.items()[1].body, ItemBody::AssistantText(t) if t.partial));
}

#[test]
fn a_viewer_that_attaches_again_drops_what_it_had_of_a_message_being_said_when_the_host_says_it_whole() {
    let mut m = ChatModel::new();
    m.ingest_durable_line(&echo("go"));
    m.ingest_live_line(&began("text"));
    m.ingest_live_line(&grew("half "));
    m.attached(HOST_REPLAYS - 1);
    assert_eq!(shown(&m), ["user:go", "assistant*:half "]);
    m.attached(HOST_REPLAYS);
    assert_eq!(shown(&m), ["user:go"]);
    for line in [began("text"), grew("half said and"), grew(" done")] {
        m.ingest_live_line(&line);
    }
    m.ingest_durable_line(&said("half said and done"));
    assert_eq!(shown(&m), ["user:go", "assistant:half said and done"]);
    assert_eq!(HOST_REPLAYS, 7);
}

#[test]
fn a_message_of_nothing_but_white_space_is_not_a_message_kept_or_being_said() {
    let blank = "\n\n";
    let (mut watched, mut later) = (ChatModel::new(), ChatModel::new());
    for m in [&mut watched, &mut later] {
        m.ingest_durable_line(&echo("go"));
    }
    watched.ingest_live_line(&began("text"));
    watched.ingest_live_line(&grew(blank));
    for m in [&mut watched, &mut later] {
        m.ingest_durable_line(&said(blank));
    }
    watched.ingest_live_line(&began("text"));
    watched.ingest_live_line(&grew("Answer"));
    for m in [&mut watched, &mut later] {
        feed(m, [said("Answer"), done()]);
    }
    assert_eq!(shown(&watched), ["user:go", "assistant:Answer"]);
    assert_eq!(shown(&later), shown(&watched));
}

#[test]
fn messages_left_open_when_a_turn_ends_are_each_ended_by_their_own_line_the_blank_ones_too() {
    let (mut watched, mut later) = (ChatModel::new(), ChatModel::new());
    for m in [&mut watched, &mut later] {
        m.ingest_durable_line(&echo("go"));
    }
    for line in [began("text"), grew("   "), began("text"), grew("Last words")] {
        watched.ingest_live_line(&line);
    }
    for m in [&mut watched, &mut later] {
        feed(m, [with(said("   "), json!({ "partial": true })), with(said("Last words"), json!({ "partial": true })), done()]);
    }
    assert_eq!(shown(&watched), ["user:go", "assistant:Last words"]);
    assert_eq!(shown(&later), shown(&watched));
}

// ---- revs ----

#[test]
fn a_result_a_question_and_its_answer_each_move_the_rev_of_their_own_call_and_of_no_other() {
    let mut m = ChatModel::new();
    feed(&mut m, [echo("do it"), used("t1", "Bash", json!({ "command": "a" })), used("t2", "Write", json!({ "file_path": "b.txt" })), used("t3", "Read", json!({ "file_path": "c.txt" }))]);
    assert_eq!(kinds(&m), ["user", "tools"]);
    assert_eq!(moved(&mut m, |m| m.ingest_durable_line(&returned("t1", "ok"))), ["t1"]);
    assert_eq!(moved(&mut m, |m| m.ingest_durable_line(&asks("r2", "t2", "Write", json!({ "file_path": "b.txt" })))), ["t2"]);
    let req = m.request_of(idx(&m, "t2")).expect("a request").clone();
    assert_eq!(moved(&mut m, |m| answer(m, &Wire::allow(&req, None, &[], None))), ["t2"]);
    assert_eq!(moved(&mut m, |m| m.ingest_durable_line(&returned_as("t3", json!("boom"), true))), ["t3"]);
}

#[test]
fn the_end_of_a_turn_moves_the_rev_of_the_calls_it_leaves_unfinished_or_unanswered_and_of_no_finished_one() {
    let mut m = ChatModel::new();
    feed(&mut m, [echo("do it"), used("t1", "Bash", json!({ "command": "a" })), returned("t1", "ok"), used("t2", "Bash", json!({ "command": "b" })), used("t3", "Write", json!({ "file_path": "c.txt" })), asks("r3", "t3", "Write", json!({ "file_path": "c.txt" }))]);
    assert_eq!(moved(&mut m, |m| m.ingest_durable_line(&done())), ["t2", "t3"]);
    assert!(call(&m, "t2").stopped);
    assert_eq!(m.request_of(idx(&m, "t3")).expect("a request").decision, Decision::Cancelled);
}

#[test]
fn a_session_that_ends_moves_the_rev_of_a_call_cut_off_in_the_middle() {
    let mut m = ChatModel::new();
    feed(&mut m, [echo("do it"), used("t1", "Bash", json!({ "command": "a" })), returned("t1", "ok"), used("t2", "Bash", json!({ "command": "b" }))]);
    assert_eq!(moved(&mut m, |m| m.exited(Some(1))), ["t2"]);
}

#[test]
fn what_a_subagent_does_and_what_it_reports_moves_the_rev_of_the_call_that_started_it() {
    let mut m = ChatModel::new();
    feed(&mut m, [echo("count the files"), used("a1", "Agent", json!({ "description": "Count files", "prompt": "Count the files in src." }))]);
    assert_eq!(moved(&mut m, |m| m.ingest_durable_line(&task("task_started", "a1", json!({ "description": "Count files", "is_backgrounded": false })))), ["a1"]);
    assert_eq!(moved(&mut m, |m| m.ingest_durable_line(&under("a1", used("c1", "Glob", json!({ "pattern": "src/**" }))))), ["a1"]);
    assert_eq!(moved(&mut m, |m| m.ingest_durable_line(&task("task_progress", "a1", json!({ "description": "Finding src/**", "usage": { "tool_uses": 1 } })))), ["a1"]);
    assert_eq!(moved(&mut m, |m| m.ingest_durable_line(&under("a1", returned("c1", "src/a.js")))), ["a1"]);
    assert_eq!(moved(&mut m, |m| m.ingest_durable_line(&task("task_notification", "a1", json!({ "status": "completed" })))), ["a1"]);
}

#[test]
fn a_display_block_rev_moves_whenever_what_it_draws_changes() {
    let mut m = ChatModel::new();
    feed(&mut m, [used("t1", "Bash", json!({ "command": "a" })), used("t2", "Bash", json!({ "command": "b" }))]);
    let rev = |m: &ChatModel| match &m.display_blocks()[0] {
        DisplayBlock::ToolRun { rev, .. } => *rev,
        other => panic!("{other:?}"),
    };
    let before = rev(&m);
    m.ingest_durable_line(&returned("t2", "ok"));
    let after = rev(&m);
    assert!(after > before);
    m.ingest_durable_line(&json!({ "type": "system", "subtype": "tool_progress", "tool_use_id": "t1", "message": "half way" }));
    assert!(rev(&m) > after);
}

// ---- swarms ----

#[test]
fn a_swarm_is_one_card_where_its_first_roster_came_brought_up_to_date_in_place() {
    let mut m = ChatModel::new();
    feed(&mut m, [echo("start a swarm"), used("s1", "Swarm", json!({ "description": "add" })), roster(json!([member("parser", "working", "", 1, false)]), "Made-up swarm"), said("The swarm is up.")]);
    let card = m.items()[2].key;
    let rev = m.items()[2].rev;
    m.take_dirty();
    m.ingest_durable_line(&roster(json!([member("docs", "waiting", "", 0, false), member("parser", "working", "Run the tests", 5, true)]), "Renamed"));
    assert_eq!(kinds(&m), ["user", "tools", "swarm", "assistant"]);
    assert_eq!(m.items()[2].key, card);
    assert!(m.items()[2].rev > rev);
    match &m.items()[2].body {
        ItemBody::SwarmRoster(s) => {
            assert_eq!(s.title, "Renamed");
            let got: Vec<(&str, &str, &str, f64, bool)> = s.members.iter().map(|x| (x.name.as_str(), x.state.as_str(), x.activity.as_str(), x.steps, x.failed)).collect();
            assert_eq!(got, [("docs", "waiting", "", 0.0, false), ("parser", "working", "Run the tests", 5.0, true)]);
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(m.take_dirty().changed, [card]);
    m.ingest_durable_line(&roster(json!([member("parser", "working", "", 1, false), { "role": "worker" }, null]), "Made-up swarm"));
    assert!(matches!(&m.items()[2].body, ItemBody::SwarmRoster(s) if s.members.len() == 1 && s.members[0].name == "parser"));
    m.ingest_durable_line(&roster(Value::Null, "Still here"));
    assert!(matches!(&m.items()[2].body, ItemBody::SwarmRoster(s) if s.title == "Still here" && s.members.is_empty()));
    m.reset();
    m.ingest_durable_line(&roster(json!([member("parser", "working", "", 1, false)]), "Made-up swarm"));
    assert_ne!(m.swarm(), Some(card));
    assert_eq!(kinds(&m), ["swarm"]);
}

#[test]
fn posts_on_the_board_are_shown_in_the_order_they_come_each_once_and_say_when_they_were_posted() {
    let mut m = ChatModel::new();
    m.ingest_durable_line(&roster(json!([member("parser", "working", "", 1, false)]), "Made-up swarm"));
    let when = "2026-03-04T10:05:00.000Z";
    feed(&mut m, [posted(json!(1), "coordinator", "**Brief**", Some(when)), posted(json!(2), "parser", "on it", None), posted(json!(1), "coordinator", "**Brief**", Some(when)), posted(json!("x"), "nobody", "not a post", None)]);
    let posts: Vec<(i64, String, String, Option<i64>)> = m.items().iter().filter_map(|i| if let ItemBody::SwarmPost(p) = &i.body { Some((p.seq, p.agent.clone(), p.text.clone(), p.at_ms)) } else { None }).collect();
    let at = parse_iso8601(when);
    assert_eq!(posts, [(1, "coordinator".into(), "**Brief**".into(), at), (2, "parser".into(), "on it".into(), None)]);
    assert_eq!(m.last_at(), at);
    assert_eq!(kinds(&m), ["swarm", "time", "post", "post"]);
    assert_eq!(m.state(), ChatState::Idle);
    assert!(matches!(m.display_blocks()[3], DisplayBlock::SwarmPost { folds: false, .. }));
}

#[test]
fn a_page_with_the_swarm_in_it_leaves_one_card_where_the_earliest_roster_put_it_and_no_post_twice() {
    let mut m = ChatModel::new();
    feed(&mut m, [with(said("Later."), json!({ "uuid": "a2" })), roster(json!([member("parser", "working", "Run the tests", 5, false)]), "Made-up swarm"), posted(json!(2), "parser", "on it", None)]);
    let shown_card = m.swarm().expect("a card");
    m.prepend_history(&[echo("start a swarm"), roster(json!([member("parser", "working", "", 1, false)]), "Made-up swarm"), posted(json!(1), "coordinator", "brief", None), posted(json!(2), "parser", "on it", None)], None);
    assert_eq!(kinds(&m), ["user", "swarm", "post", "assistant", "post"]);
    assert!(m.take_dirty().removed.contains(&shown_card));
    let card = m.swarm().expect("a card");
    assert_ne!(card, shown_card);
    assert!(matches!(&m.item(card).expect("the card").body, ItemBody::SwarmRoster(s) if s.members[0].activity == "Run the tests" && s.members[0].steps == 5.0));
    let seqs: Vec<i64> = m.items().iter().filter_map(|i| if let ItemBody::SwarmPost(p) = &i.body { Some(p.seq) } else { None }).collect();
    assert_eq!(seqs, [1, 2]);
    feed(&mut m, [roster(json!([member("parser", "waiting", "", 6, false)]), "Made-up swarm"), posted(json!(1), "coordinator", "brief", None)]);
    assert_eq!(kinds(&m), ["user", "swarm", "post", "assistant", "post"]);
    assert!(matches!(&m.item(card).expect("the card").body, ItemBody::SwarmRoster(s) if s.members[0].state == "waiting"));
    m.prepend_history(&[echo("earlier still")], None);
    assert_eq!(m.swarm(), Some(card));
    assert_eq!(kinds(&m).iter().filter(|k| **k == "swarm").count(), 1);
}

#[test]
fn a_member_reads_as_working_waiting_or_stopped_and_none_is_at_work_once_the_session_has_ended() {
    let mut m = ChatModel::new();
    m.ingest_durable_line(&roster(json!([member("parser", "working", "", 1, false), member("docs", "waiting", "", 1, false), member("old", "killed", "", 1, false)]), "Made-up swarm"));
    let card = m.swarm().expect("a card");
    let words = |m: &ChatModel| match &m.item(card).expect("the card").body {
        ItemBody::SwarmRoster(s) => s.members.iter().map(|x| swarm_word(x, s.ended)).collect::<Vec<_>>(),
        other => panic!("{other:?}"),
    };
    assert_eq!(words(&m), ["working", "waiting", "stopped"]);
    let rev = m.item(card).expect("the card").rev;
    m.exited(Some(0));
    assert!(m.item(card).expect("the card").rev > rev);
    assert_eq!(words(&m), ["stopped", "stopped", "stopped"]);
}

// ---- what the session reports beside the conversation ----

#[test]
fn a_goal_frame_survives_a_reset_and_a_null_goal_clears_it() {
    let mut m = ChatModel::new();
    assert_eq!(m.goal, None);
    m.apply_frame(HostFrame::Goal(Goal::from_frame(&json!({ "type": "goal", "goal": { "objective": "Ship Axe-Fx parity", "status": "paused", "tokensUsed": 1000, "timeUsedSeconds": 120 } }))));
    let goal = m.goal.clone().expect("a goal");
    assert_eq!((goal.objective.as_str(), goal.status.as_str(), goal.tokens_used), ("Ship Axe-Fx parity", "paused", 1000.0));
    m.reset();
    assert_eq!(m.goal.as_ref().map(|g| g.status.as_str()), Some("paused"));
    m.apply_frame(HostFrame::Goal(Goal::from_frame(&json!({ "type": "goal", "goal": null }))));
    assert_eq!(m.goal, None);
}

#[test]
fn steps_are_tracked_from_update_steps_plan_steps_todo_write_and_task_create_and_update() {
    let mut m = ChatModel::new();
    m.ingest_durable_line(&echo("ship it"));
    m.ingest_durable_line(&used("u1", "update_steps", json!({ "steps": [{ "title": "Inspect files", "status": "done" }, { "title": "Apply patch", "status": "in_progress" }, { "title": "Run tests", "status": "pending" }] })));
    let sum = steps_summary(m.steps(), true).expect("steps");
    assert_eq!((sum.done, sum.total, sum.badge.as_str(), sum.headline.as_str(), sum.visible), (1, 3, "1/3 steps", "Apply patch", true));
    let rev = m.steps_rev();

    m.ingest_durable_line(&used("u2", "update_steps", json!({ "steps": [{ "title": "Inspect files", "status": "done" }, { "title": "Apply patch", "status": "done" }, { "title": "Run tests", "status": "done" }] })));
    assert!(m.steps_rev() > rev);
    assert!(steps_summary(m.steps(), true).expect("steps").visible);
    m.ingest_durable_line(&done());
    assert!(!steps_summary(m.steps(), m.busy()).expect("steps").visible);

    m.ingest_durable_line(&json!({ "type": "system", "subtype": "plan_steps", "explanation": "Checking build", "steps": [{ "title": "Compile", "status": "failed" }] }));
    let sum = steps_summary(m.steps(), false).expect("steps");
    assert_eq!(m.steps().expect("steps").explanation, "Checking build");
    assert_eq!((sum.badge.as_str(), sum.tone, sum.visible), ("0/1 steps · 1 failed", BarTone::Bad, true));

    m.ingest_durable_line(&used("td1", "TodoWrite", json!({ "todos": [{ "content": "Write tests", "activeForm": "Writing tests", "status": "in_progress" }, { "content": "Merge PR", "status": "pending" }] })));
    let sum = steps_summary(m.steps(), true).expect("steps");
    assert_eq!((sum.headline.as_str(), sum.total), ("Writing tests", 2));

    let mut m2 = ChatModel::new();
    for i in 1..=9 {
        m2.ingest_durable_line(&used(&format!("tc{i}"), "TaskCreate", json!({ "subject": format!("Task {i}") })));
    }
    m2.ingest_durable_line(&used("tu1", "TaskUpdate", json!({ "taskId": "5", "status": "in_progress", "activeForm": "Doing Task 5" })));
    m2.ingest_durable_line(&used("tu2", "TaskUpdate", json!({ "taskId": "1", "status": "completed" })));
    let items = &m2.steps().expect("steps").items;
    assert_eq!(items.len(), 9);
    let win = step_window(items, 7);
    assert_eq!((win.end - win.start, win.earlier_count, win.more_count), (7, 1, 1));
    assert_eq!(steps_summary(m2.steps(), true).expect("steps").headline, "Doing Task 5");
    m2.ingest_durable_line(&used("tu3", "TaskUpdate", json!({ "taskId": "9", "status": "deleted" })));
    assert_eq!(m2.steps().expect("steps").items.len(), 8);
}

#[test]
fn live_tool_output_and_progress_show_while_a_call_runs_and_go_when_it_returns() {
    let mut m = ChatModel::new();
    m.ingest_durable_line(&used("c1", "Shell", json!({ "command": "dotnet test" })));
    m.ingest_live_line(&json!({ "type": "system", "subtype": "tool_output_delta", "tool_use_id": "c1", "delta": "line 1\n" }));
    m.ingest_live_line(&json!({ "type": "system", "subtype": "tool_output_delta", "tool_use_id": "c1", "delta": "line 2\n" }));
    m.ingest_live_line(&json!({ "type": "system", "subtype": "tool_progress", "tool_use_id": "c1", "message": "Running 2/10" }));
    let c1 = idx(&m, "c1");
    assert_eq!(m.tool(c1).live_output, "line 1\nline 2\n");
    assert_eq!(m.live_step(c1), "Running 2/10");
    assert_eq!(tool_view(&m, c1).output, ToolOutput::Live("line 1\nline 2\n".into()));
    m.ingest_durable_line(&returned("c1", "done"));
    assert_eq!(m.live_step(c1), "");
    assert_eq!(tool_view(&m, c1).output, ToolOutput::Verdict("done".into()));

    m.apply_frame(HostFrame::Usage(Usage::from_frame(&json!({ "contextTokens": 160000, "contextWindow": 200000, "totalTokens": 320000 }))));
    assert_eq!(m.usage.as_ref().map(|u| u.context_tokens), Some(160_000.0));
    m.apply_frame(HostFrame::RateLimits(RateLimits::from_frame(&json!({ "limitName": "Codex", "primary": { "usedPercent": 92, "windowDurationMins": 300, "resetsAt": 0 } }))));
    assert_eq!(m.rate_limits.as_ref().map(|r| r.limit_name.as_str()), Some("Codex"));
    m.apply_frame(HostFrame::TurnDiff("diff --git a/a b/a".into()));
    assert_eq!(m.turn_diff, "diff --git a/a b/a");
}

#[test]
fn live_output_keeps_only_its_newest_part() {
    let mut m = ChatModel::new();
    m.ingest_durable_line(&used("c1", "Shell", json!({ "command": "yes" })));
    let chunk = "y".repeat(10_000);
    m.ingest_live_line(&json!({ "type": "system", "subtype": "tool_output_delta", "tool_use_id": "c1", "delta": chunk }));
    m.ingest_live_line(&json!({ "type": "system", "subtype": "tool_output_delta", "tool_use_id": "c1", "delta": format!("{chunk}END") }));
    let out = &call(&m, "c1").live_output;
    assert_eq!(out.len(), 16_000);
    assert!(out.ends_with("END"));
}

#[test]
fn a_guardian_review_is_kept_on_its_call_and_approving_it_is_said_by_the_host() {
    let mut m = ChatModel::new();
    m.ingest_durable_line(&used("cmd-1", "Shell", json!({ "command": "rm -rf tmp" })));
    m.ingest_durable_line(&json!({ "type": "system", "subtype": "guardian_denied", "tool_use_id": "cmd-1", "review_id": "rev-1", "status": "denied", "risk_level": "high", "rationale": "Destructive command" }));
    let g = call(&m, "cmd-1").guardian.clone().expect("a review");
    assert_eq!((g.review_id.as_str(), g.risk_level.as_str(), g.rationale.as_str(), g.approved), ("rev-1", "high", "Destructive command", false));
    assert_eq!(tool_view(&m, idx(&m, "cmd-1")).guardian, Some(g));
    m.ingest_durable_line(&json!({ "type": "system", "subtype": "guardian_approved", "review_id": "rev-1" }));
    assert!(call(&m, "cmd-1").guardian.as_ref().is_some_and(|g| g.approved));
    let approve: Value = serde_json::from_str(&Wire::approve_guardian("rev-1")).expect("JSON");
    assert!(approve["request_id"].as_str().is_some_and(|id| id.starts_with("sd-set-")));

    m.apply_frame(HostFrame::Queue(3));
    assert_eq!(m.queue_count, 3);
    m.apply_frame(HostFrame::Queue(0));
    assert_eq!(m.queue_count, 0);
}

#[test]
fn a_message_keeps_its_uuid_and_turn_id_and_can_be_forked_or_rewound_where_the_agent_allows() {
    let mut m = ChatModel::new();
    m.apply_frame(HostFrame::Catalog(Catalog::from_frame(&json!({ "agent": "Codex", "models": [], "commands": [], "modes": [], "fork": true, "rewind": true }))));
    assert!(m.catalog.fork && m.catalog.rewind);
    let mine = m.add_pending_user("first turn", vec![], vec![], vec![]);
    assert!(matches!(m.display_blocks()[0], DisplayBlock::User { can_fork: false, can_rewind: false, .. }));
    m.ingest_durable_line(&json!({ "type": "user", "uuid": "u-1", "turn_id": "t-1", "isReplay": true, "message": { "role": "user", "content": "first turn" } }));
    assert!(matches!(&m.item(mine).expect("mine").body, ItemBody::User(u) if u.uuid == "u-1" && u.turn_id == "t-1"));
    assert!(matches!(m.display_blocks()[0], DisplayBlock::User { can_fork: true, can_rewind: true, armed_rewind: None, .. }));

    match m.request_fork(mine) {
        ClientMessage::Fork { message_id, turn_id, .. } => assert_eq!((message_id.as_str(), turn_id.as_str()), ("u-1", "t-1")),
        other => panic!("{other:?}"),
    }
    assert_eq!(shown(&m).last().map(String::as_str), Some("note:Forking conversation…"));
    m.apply_frame(HostFrame::Forked { request: "f1".into(), ok: true, session: "0123456789abcdef".into(), error: String::new() });
    assert_eq!(shown(&m).last().map(String::as_str), Some("note:Forked conversation (01234567…)"));

    let ask = m.request_rewind(mine, true).expect("a rewind");
    let ClientMessage::Rewind { request, dry_run: true, .. } = ask else { panic!("{ask:?}") };
    m.apply_frame(HostFrame::Rewound { request, ok: true, dry_run: true, can_rewind: true, files_changed: vec!["a".into(), "b".into()], insertions: 3, deletions: 1, error: String::new() });
    assert!(matches!(m.display_blocks()[0], DisplayBlock::User { armed_rewind: Some("Confirm rewind (2 files, +3 -1)"), .. }));
    let ask = m.request_rewind(mine, false).expect("a rewind");
    let ClientMessage::Rewind { request, dry_run: false, .. } = ask else { panic!("{ask:?}") };
    m.apply_frame(HostFrame::Rewound { request, ok: true, dry_run: false, can_rewind: true, files_changed: vec!["a".into(), "b".into()], insertions: 3, deletions: 1, error: String::new() });
    assert_eq!(m.armed_rewind(), None);
    assert_eq!(shown(&m).last().map(String::as_str), Some("note:Rewound 2 files"));
    m.apply_frame(HostFrame::Rewound { request: "rw-x".into(), ok: false, dry_run: false, can_rewind: false, files_changed: vec![], insertions: 0, deletions: 0, error: String::new() });
    assert_eq!(shown(&m).last().map(String::as_str), Some("note:Could not rewind."));

    let mut notes = ChatModel::new();
    assert!(notes.request_rewind(999, true).is_none());
}

#[test]
fn background_tasks_scheduled_fires_task_answers_and_directory_changes_are_said() {
    let mut m = ChatModel::new();
    m.apply_frame(HostFrame::Catalog(Catalog::from_frame(&json!({ "agent": "Claude", "models": [], "commands": [], "modes": [], "bgTasks": true, "cd": true }))));
    assert!(m.catalog.bg_tasks && m.catalog.cd);
    m.apply_frame(HostFrame::BgTasks(bg_tasks_from_frame(&json!({ "tasks": [{ "id": "t1", "type": "local_bash", "description": "npm test", "canOutput": true }, { "description": "no id" }] }))));
    assert_eq!(m.bg_tasks.len(), 1);
    assert!(m.bg_tasks[0].can_output);
    m.ingest_durable_line(&json!({ "type": "system", "subtype": "scheduled_task_fire", "content": "Check PRs" }));
    assert_eq!(shown(&m), ["note:Scheduled task: Check PRs"]);

    let task_result = |ok: bool, action: &str, output: &str, error: &str| HostFrame::TaskResult { request: "ta1".into(), ok, action: action.into(), task_id: "t1".into(), output: output.into(), error: error.into() };
    m.apply_frame(task_result(true, "output", "  hello  ", ""));
    m.apply_frame(task_result(true, "output", "  ", ""));
    m.apply_frame(task_result(true, "stop", "", ""));
    m.apply_frame(task_result(true, "background", "", ""));
    m.apply_frame(task_result(true, "unknown", "", ""));
    m.apply_frame(task_result(false, "stop", "", ""));
    m.apply_frame(HostFrame::CwdChanged { request: "cd1".into(), ok: true, cwd: "C:/src".into(), error: String::new() });
    m.apply_frame(HostFrame::CwdChanged { request: "cd2".into(), ok: false, cwd: String::new(), error: "No such folder".into() });
    assert_eq!(
        shown(&m)[1..],
        [
            "note:Task t1 output:\nhello",
            "note:Task t1 has no output yet.",
            "note:Stopped task t1",
            "note:Sent running task to the background",
            "note:Task action failed.",
            "note:Working directory: C:/src",
            "note:No such folder",
        ]
    );
    assert!(matches!(m.task_action("stop", "t1"), ClientMessage::TaskAction { action, task_id, .. } if action == "stop" && task_id == "t1"));
    assert!(matches!(m.set_cwd("C:/src"), ClientMessage::SetCwd { path, .. } if path == "C:/src"));
}

#[test]
fn the_btw_drawer_keeps_the_last_six_and_sends_the_answered_ones_as_context() {
    let mut m = ChatModel::new();
    let first = m.ask_btw("what port?");
    assert!(matches!(&first, ClientMessage::Btw { question, history, .. } if question == "what port?" && history.is_empty()));
    assert_eq!(m.btw.pending.as_deref(), Some("what port?"));
    assert!(m.btw.visible());
    m.apply_frame(HostFrame::BtwAnswer { request: "btw1".into(), ok: true, question: "what port?".into(), response: "8317".into(), error: String::new() });
    assert_eq!(m.btw.pending, None);
    m.apply_frame(HostFrame::BtwAnswer { request: "btw2".into(), ok: false, question: "and why?".into(), response: String::new(), error: String::new() });
    assert_eq!(m.btw.entries[1].error, "Side question failed.");
    match m.ask_btw("next") {
        ClientMessage::Btw { history, .. } => assert_eq!(history.iter().map(|h| (h.question.as_str(), h.response.as_str())).collect::<Vec<_>>(), [("what port?", "8317")]),
        other => panic!("{other:?}"),
    }
    for n in 0..8 {
        m.btw.answered(format!("q{n}"), true, format!("a{n}"), String::new());
    }
    assert_eq!(m.btw.entries.len(), 6);
    assert_eq!(m.btw.entries[0].question, "q2");
    assert_eq!(m.btw.history().len(), 6);
    assert!(m.items().is_empty());
    m.btw.dismiss();
    assert!(!m.btw.visible());
}

// ---- the socket ----

fn snapshot(start: u64, epoch: u64, chat: u32) -> Snapshot {
    Snapshot { start, end: start, chat, epoch, session: "s-1".into(), title: "A chat".into(), ..Default::default() }
}

fn jsonl(lines: &[Value]) -> Vec<u8> {
    lines.iter().map(|l| format!("{l}\n")).collect::<String>().into_bytes()
}

#[test]
fn a_viewer_starts_over_when_the_scrollback_does_not_go_on_from_its_last_byte_or_the_host_moved() {
    let mut m = ChatModel::new();
    let first = m.apply_snapshot(&snapshot(0, 1, 11));
    assert!(first.started_over);
    assert_eq!((first.session.as_str(), m.stream.session.as_str(), m.stream.host_revision), ("s-1", "s-1", 11));
    let bytes = jsonl(&[echo("hello"), said("hi"), done()]);
    // Split anywhere, even inside a line: lines come out whole.
    let (a, b) = bytes.split_at(17);
    m.ingest_bytes(a);
    m.ingest_bytes(b);
    assert_eq!(shown(&m), ["user:hello", "assistant:hi"]);
    let seq = m.stream.seq;
    assert_eq!(seq, bytes.len() as u64);

    let again = m.apply_snapshot(&snapshot(seq, 1, 11));
    assert!(!again.started_over);
    assert_eq!(kinds(&m), ["user", "assistant"]);

    let kept = keys(&m);
    m.take_dirty();
    let moved_host = m.apply_snapshot(&snapshot(seq, 2, 11));
    assert!(moved_host.started_over);
    assert!(m.items().is_empty());
    assert_eq!(m.take_dirty().removed, kept);

    // A scrollback that begins mid-line drops the fragment.
    let mut cut = ChatModel::new();
    cut.apply_snapshot(&Snapshot { cut: Some(true), ..snapshot(40, 1, 11) });
    cut.ingest_bytes(b"lf of a line\"}\n");
    cut.ingest_bytes(&jsonl(&[echo("whole")]));
    assert_eq!(shown(&cut), ["user:whole"]);
}

#[test]
fn the_page_before_what_is_shown_is_asked_for_once_and_answered_into_place() {
    let mut m = ChatModel::new();
    m.apply_snapshot(&Snapshot { earlier: true, ..snapshot(0, 1, 11) });
    assert!(m.host_pages());
    m.ingest_bytes(&jsonl(&[old(500, echo("shown"))]));
    assert!(m.earlier());
    let ask = m.ask_earlier().expect("a question");
    let ClientMessage::History { request, ask: where_from } = ask else { panic!("{ask:?}") };
    assert_eq!(where_from, HistoryAsk { before: Some(500), uuid: Some("u500".into()) });
    assert!(m.ask_earlier().is_none(), "one at a time");
    // An answer to some other question is not this one.
    assert_eq!(m.apply_frame(HostFrame::History { request: "h-other".into(), lines: vec![old(100, echo("wrong"))], next: None }), sd_chat_core::model::FrameOutcome::Consumed);
    assert_eq!(kinds(&m), ["user"]);
    m.apply_frame(HostFrame::History { request, lines: vec![old(100, echo("before"))], next: None });
    assert_eq!(shown(&m), ["user:before", "user:shown"]);
    assert!(!m.earlier());
    // A snapshot after paging no longer says whether there is more.
    let seq = m.stream.seq;
    m.apply_snapshot(&Snapshot { earlier: true, ..snapshot(seq, 1, 11) });
    assert!(!m.earlier());
    assert!(m.ask_earlier().is_some());
    m.disconnected();
    assert!(m.ask_earlier().is_some());
}

#[test]
fn frames_the_model_has_no_part_in_are_handed_back() {
    let mut m = ChatModel::new();
    for frame in [
        HostFrame::Title("A name".into()),
        HostFrame::Size { cols: 80, rows: 24 },
        HostFrame::Renamed { request: "r".into(), ok: true, name: "x".into(), error: String::new() },
        HostFrame::decode(r#"{"type":"something_new","x":1}"#).expect("a frame"),
    ] {
        assert_eq!(m.apply_frame(frame.clone()), sd_chat_core::model::FrameOutcome::Passthrough(frame));
    }
    assert_eq!(m.apply_frame(HostFrame::Live(echo("ignored as live"))), sd_chat_core::model::FrameOutcome::Consumed);
    assert!(m.items().is_empty());
    m.apply_frame(HostFrame::Exit(Some(3)));
    assert_eq!((m.state(), m.exit_code()), (ChatState::Ended, Some(3)));
}

// ---- reading a call ----

#[test]
fn a_call_reads_as_what_it_was_asked_to_do_in_the_shape_easiest_to_read() {
    let mut m = ChatModel::new();
    feed(
        &mut m,
        [
            used("e1", "Edit", json!({ "file_path": "a", "old_string": "a\nb\nc", "new_string": "a\nB\nc" })),
            used("w1", "Write", json!({ "file_path": "a.txt", "content": "x" })),
            used("b1", "Bash", json!({ "command": "ls -la" })),
            used("b2", "Shell", json!({ "command": "az webapp log tail --name x", "summary": "Read the worker start lines" })),
            used("p1", "apply_patch", json!({ "diff": "diff --git a/a b/a\n-old\n+new" })),
            used("j1", "Grep", json!({ "pattern": "x", "glob": "*.rs" })),
            used("n1", "Ping", json!({})),
        ],
    );
    match tool_view(&m, idx(&m, "e1")).detail {
        ToolDetail::EditDiff(d) => assert_eq!(d.lines.iter().map(|l| format!("{}{}", l.kind.op(), l.text)).collect::<Vec<_>>(), [" a", "-b", "+B", " c"]),
        other => panic!("{other:?}"),
    }
    assert_eq!(tool_view(&m, idx(&m, "w1")).detail, ToolDetail::WriteFile("x".into()));
    let b1 = tool_view(&m, idx(&m, "b1"));
    assert_eq!((b1.brief.as_str(), b1.brief_is_prose, b1.detail), ("ls -la", false, ToolDetail::None));
    let b2 = tool_view(&m, idx(&m, "b2"));
    assert_eq!((b2.brief.as_str(), b2.brief_is_prose), ("Read the worker start lines", true));
    assert_eq!(b2.detail, ToolDetail::ShellCommand("az webapp log tail --name x".into()));
    assert!(matches!(tool_view(&m, idx(&m, "p1")).detail, ToolDetail::UnifiedDiff(_)));
    assert!(matches!(tool_view(&m, idx(&m, "j1")).detail, ToolDetail::Json(ref s) if s.contains("\"glob\"")));
    assert_eq!(tool_view(&m, idx(&m, "n1")).detail, ToolDetail::None);

    feed(&mut m, [returned("b1", "total 0"), returned("w1", "line one\nline two"), returned_as("e1", json!("no match"), true)]);
    assert_eq!(tool_view(&m, idx(&m, "b1")).output, ToolOutput::Verdict("total 0".into()));
    assert_eq!(tool_view(&m, idx(&m, "w1")).output, ToolOutput::Block { text: "line one\nline two".into(), error: false });
    assert_eq!(tool_view(&m, idx(&m, "e1")).output, ToolOutput::Block { text: "no match".into(), error: true });
    assert_eq!(tool_state(&m, idx(&m, "e1")), ToolState::Error);
    assert_eq!(ToolState::Error.word(), Some("failed"));
    assert_eq!(ToolState::Done.word(), None);
}

#[test]
fn a_thought_is_shown_by_its_gist() {
    let mut m = ChatModel::new();
    m.ingest_durable_line(&thought("**Checking the build**

The build on SQL Server is ready."));
    match &m.display_blocks()[0] {
        DisplayBlock::Thinking { gist, .. } => assert_eq!(gist, "Checking the build"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn up_brings_back_the_conversations_messages_and_not_one_still_unsent() {
    let mut m = ChatModel::new();
    feed(&mut m, [echo("one"), said("ok"), echo("two")]);
    m.add_pending_user("three", vec![], vec![], vec![]);
    assert_eq!(m.user_texts(), ["one", "two"]);
}

#[test]
fn whatever_arrives_moves_the_time_of_the_last_activity() {
    let (mut m, clock) = clocked(1_000);
    assert_eq!(m.last_activity_ms(), None);
    m.ingest_durable_line(&echo("x"));
    assert_eq!(m.last_activity_ms(), Some(1_000));
    clock.store(5_000, Ordering::SeqCst);
    m.ingest_live_line(&grew("y"));
    assert_eq!(m.last_activity_ms(), Some(5_000));
    assert!(m.busy());
    assert_eq!(m.state(), ChatState::Busy);
}
