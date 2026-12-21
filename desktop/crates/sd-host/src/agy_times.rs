//! When the messages of a replayed Antigravity conversation were said (`Host/AgyTimes.cs`).
//!
//! The replay has no times; the transcript on disk has one per step. The two are the same
//! conversation in the same order, told differently (measured, 1.5.13): what the person said is a
//! `USER_INPUT` step that wraps the words in a request and appends the agent's own context; what the
//! agent said is the `content` of a `PLANNER_RESPONSE`; and the replay runs together what the agent
//! said in steps that had only a system message between them.
//!
//! A wrong time is worse than none, so a line gets a time only when its words are found at the
//! next place they can be, the search never goes back, and nothing found leaves the line as it was.

use chrono::{DateTime, Utc};
use serde_json::Value;

use crate::agy_disk::{AgyStep, utf16_len};
use crate::chat_lines::stamped;

/// How many of the agent's later messages are looked at for one that the transcript skipped ahead of.
const AHEAD: usize = 6;
/// The shortest words that are looked for inside longer ones, or further ahead: shorter ones are found everywhere.
const TELLING: usize = 16;

pub fn stamp(lines: &[Vec<u8>], steps: &[AgyStep]) -> Vec<Vec<u8>> {
    let mut out = Vec::with_capacity(lines.len());
    let mut at = 0usize;
    let mut last: Option<DateTime<Utc>> = None;
    let mut timed = |line: &[u8], when: Option<DateTime<Utc>>| -> Vec<u8> {
        let Some(mut time) = when else {
            return line.to_vec();
        };
        if let Some(before) = last
            && time < before
        {
            time = before;
        }
        last = Some(time);
        stamped(line, time)
    };
    for line in lines {
        let (kind, words) = said(line);
        let told = plain(&words);
        if steps.is_empty() || told.is_empty() {
            out.push(line.clone());
            continue;
        }
        match kind {
            "user" => match asked(steps, at, &told) {
                Some(found) => {
                    out.push(timed(line, steps[found].at));
                    at = found + 1;
                }
                None => out.push(line.clone()),
            },
            "thinking" => match thought(steps, at, &told) {
                Some(found) => {
                    out.push(timed(line, steps[found].at));
                    at = found;
                }
                None => out.push(line.clone()),
            },
            "text" => {
                let (parts, whole) = spoken(steps, at, &told);
                if parts.is_empty() {
                    out.push(line.clone());
                    continue;
                }
                at = parts[parts.len() - 1] + 1;
                let pieces = if whole { apart(line, &words, steps, &parts) } else { None };
                match pieces {
                    None => out.push(timed(line, steps[parts[0]].at)),
                    Some(pieces) => {
                        for (piece, step) in pieces {
                            out.push(timed(&piece, steps[step].at));
                        }
                    }
                }
            }
            _ => out.push(line.clone()),
        }
    }
    out
}

/// The step that holds what the person said: the next one that does, however many the replay left out.
fn asked(steps: &[AgyStep], from: usize, told: &str) -> Option<usize> {
    (from..steps.len()).find(|&i| {
        if steps[i].kind != AgyStep::USER_INPUT {
            return false;
        }
        let asked = plain(request(&steps[i].content));
        // The agent can append to what was typed (measured: a command's name, after a slash). Anything else after
        // the words makes it another request that only begins the same way.
        asked == told || (asked.starts_with(told) && asked[told.len()..].starts_with('/'))
    })
}

/// The words between the marks Antigravity puts around what the person typed; all of it when there are none.
fn request(content: &str) -> &str {
    const OPEN: &str = "<USER_REQUEST>";
    const CLOSE: &str = "</USER_REQUEST>";
    let Some(start) = content.find(OPEN) else {
        return content;
    };
    let start = start + OPEN.len();
    match content[start..].find(CLOSE) {
        Some(end) => &content[start..start + end],
        None => &content[start..],
    }
}

/// The agent's step in this turn that thought these words.
fn thought(steps: &[AgyStep], from: usize, told: &str) -> Option<usize> {
    for (i, step) in steps.iter().enumerate().skip(from) {
        if step.kind == AgyStep::USER_INPUT {
            break;
        }
        let thought = plain(&step.thinking);
        if thought.is_empty() {
            continue;
        }
        if thought == told
            || (utf16_len(&thought).min(utf16_len(told)) >= TELLING && (thought.starts_with(told) || told.starts_with(thought.as_str())))
        {
            return Some(i);
        }
    }
    None
}

/// The agent's steps in this turn whose words, one after the other, are what was said; and whether
/// they are all of it: only then is it known where one step's words end and the next one's begin.
fn spoken(steps: &[AgyStep], from: usize, told: &str) -> (Vec<usize>, bool) {
    let mut parts = Vec::new();
    let mut rest = told;
    let mut looked = 0usize;
    for (i, step) in steps.iter().enumerate().skip(from) {
        if step.kind == AgyStep::USER_INPUT {
            break;
        }
        if step.kind != AgyStep::PLANNER {
            continue;
        }
        let said = plain(&step.content);
        if said.is_empty() {
            continue;
        }
        // Once a message has been passed over, a step is only taken for the start if its own words are enough to tell.
        if rest.starts_with(said.as_str()) && (!parts.is_empty() || looked == 0 || utf16_len(&said) >= TELLING) {
            parts.push(i);
            rest = rest[said.len()..].trim_start();
            if rest.is_empty() {
                return (parts, true);
            }
            continue;
        }
        // What comes after the first words has to follow at once. Before them, a message the replay left out
        // may stand in the way, and is passed over only for words long enough to tell apart.
        if !parts.is_empty() || utf16_len(told) < TELLING {
            break;
        }
        looked += 1;
        if looked >= AHEAD {
            break;
        }
    }
    (parts, false)
}

/// The message as the separate ones it was, when something came between the steps that said it:
/// none when it was one message, or when the places to cut cannot be found in its own text.
fn apart(line: &[u8], words: &str, steps: &[AgyStep], parts: &[usize]) -> Option<Vec<(Vec<u8>, usize)>> {
    let mut groups: Vec<Vec<usize>> = vec![vec![parts[0]]];
    for i in 1..parts.len() {
        let between = (parts[i - 1] + 1..parts[i]).any(|s| steps[s].kind != AgyStep::PLANNER);
        if between {
            groups.push(Vec::new());
        }
        groups.last_mut().expect("a group").push(parts[i]);
    }
    if groups.len() < 2 {
        return None;
    }
    let mut cuts = vec![0usize];
    let mut search = 0usize;
    for (g, group) in groups.iter().enumerate() {
        for &step in group {
            let said = steps[step].content.trim();
            let found = search + words.get(search..)?.find(said)?;
            if g > 0 && step == group[0] {
                cuts.push(found);
            }
            search = found + said.len();
        }
    }
    let whole: Value = serde_json::from_slice(line).ok()?;
    let content = whole.get("message")?.get("content")?.as_array()?;
    if content.len() != 1 {
        return None;
    }
    let id = whole.get("uuid")?.as_str()?.to_string();
    if id.is_empty() {
        return None;
    }
    let mut pieces = Vec::with_capacity(groups.len());
    for (g, group) in groups.iter().enumerate() {
        let end = if g + 1 < cuts.len() { cuts[g + 1] } else { words.len() };
        let text = &words[cuts[g]..end];
        let mut piece = whole.clone();
        let said = if g == 0 { text.trim_end() } else { text.trim() };
        piece["message"]["content"][0]["text"] = Value::String(said.to_string());
        if g > 0 {
            piece["uuid"] = Value::String(format!("{id}.{g}"));
        }
        pieces.push((serde_json::to_vec(&piece).ok()?, group[0]));
    }
    Some(pieces)
}

/// Who said a line and what: the person, or the agent thinking or speaking. Empty for a tool call, a result, or anything else.
fn said(line: &[u8]) -> (&'static str, String) {
    let Ok(root) = serde_json::from_slice::<Value>(line) else {
        return ("", String::new());
    };
    let Some(kind) = root.get("type").and_then(Value::as_str) else {
        return ("", String::new());
    };
    let Some(content) = root.get("message").filter(|m| m.is_object()).and_then(|m| m.get("content")) else {
        return ("", String::new());
    };
    let user = kind == "user";
    if !user && kind != "assistant" {
        return ("", String::new());
    }
    match content {
        Value::String(s) => {
            if user {
                ("user", s.clone())
            } else {
                ("", String::new())
            }
        }
        Value::Array(blocks) => {
            for block in blocks {
                let Some(named) = block.get("type").and_then(Value::as_str) else {
                    continue;
                };
                if named == "text"
                    && let Some(text) = block.get("text").and_then(Value::as_str)
                {
                    return (if user { "user" } else { "text" }, text.to_string());
                }
                if !user
                    && named == "thinking"
                    && let Some(thought) = block.get("thinking").and_then(Value::as_str)
                {
                    return ("thinking", thought.to_string());
                }
            }
            ("", String::new())
        }
        _ => ("", String::new()),
    }
}

/// The words with every run of white space as one space: the two tellings break lines differently.
fn plain(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut gap = false;
    for c in text.chars() {
        if c.is_whitespace() {
            gap = !out.is_empty();
            continue;
        }
        if gap {
            out.push(' ');
        }
        gap = false;
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agy_disk::tests::{asked, notice, outcome, planned};
    use serde_json::json;

    fn user(id: &str, text: &str) -> Vec<u8> {
        serde_json::to_vec(&json!({ "type": "user", "uuid": id, "isReplay": true, "message": { "role": "user", "content": text }, "parent_tool_use_id": null, "history": true })).unwrap()
    }

    fn agent(id: &str, block: Value) -> Vec<u8> {
        serde_json::to_vec(&json!({ "type": "assistant", "uuid": id, "message": { "role": "assistant", "content": [block] }, "parent_tool_use_id": null, "history": true }))
            .unwrap()
    }

    fn text(id: &str, t: &str) -> Vec<u8> {
        agent(id, json!({ "type": "text", "text": t }))
    }

    fn thought(id: &str, t: &str) -> Vec<u8> {
        agent(id, json!({ "type": "thinking", "thinking": t }))
    }

    fn called(id: &str, name: &str) -> Vec<u8> {
        agent(id, json!({ "type": "tool_use", "id": id, "name": name, "input": { "command": "dir" } }))
    }

    fn returned(id: &str) -> Vec<u8> {
        serde_json::to_vec(&json!({
            "type": "user", "uuid": format!("{id}:r"),
            "message": { "role": "user", "content": [{ "type": "tool_result", "tool_use_id": id, "content": "ok", "is_error": false }] },
            "parent_tool_use_id": null, "history": true,
        }))
        .unwrap()
    }

    fn steps(lines: &[String]) -> Vec<AgyStep> {
        lines.iter().map(|l| AgyStep::parse(l.as_bytes()).unwrap()).collect()
    }

    fn j(line: &[u8]) -> Value {
        serde_json::from_slice(line).unwrap()
    }

    fn when(line: &[u8]) -> Option<String> {
        j(line).get("timestamp").and_then(Value::as_str).map(str::to_string)
    }

    fn id(line: &[u8]) -> String {
        j(line)["uuid"].as_str().unwrap().to_string()
    }

    fn words(line: &[u8]) -> String {
        let v = j(line);
        match &v["message"]["content"] {
            Value::String(s) => s.clone(),
            c => c[0]["text"].as_str().unwrap().to_string(),
        }
    }

    fn at(clock: &str) -> String {
        format!("2026-03-04T{clock}Z")
    }

    fn st(clock: &str) -> Option<String> {
        Some(format!("2026-03-04T{clock}.000Z"))
    }

    fn whens(lines: &[Vec<u8>]) -> Vec<Option<String>> {
        lines.iter().map(|l| when(l)).collect()
    }

    fn ids_whens(lines: &[Vec<u8>]) -> Vec<(String, Option<String>)> {
        lines.iter().map(|l| (id(l), when(l))).collect()
    }

    fn p(index: i32, clock: &str, content: &str) -> String {
        planned(index, &at(clock), content, "", &[])
    }

    #[test]
    fn what_was_asked_thought_and_said_gets_the_time_of_the_step_that_holds_it() {
        let lines = vec![user("u-1", "count the files"), thought("a-1", "I will list them first."), called("call_1", "Shell"), returned("call_1"), text("a-2", "There are 12 files.")];
        let steps = steps(&[
            asked(0, &at("10:00:05"), "count the files"),
            planned(1, &at("10:00:06"), "", "I will list them first.", &[("run_command", "CommandLine", "\"dir\"")]),
            outcome(2, &at("10:00:09"), "Created At: now\n12 files", "DONE"),
            p(3, "10:00:11", "There are 12 files."),
        ]);
        let stamped = stamp(&lines, &steps);
        assert_eq!(whens(&stamped), vec![st("10:00:05"), st("10:00:06"), None, None, st("10:00:11")]);
        assert_eq!(stamped[2], lines[2]);
        assert_eq!(stamped[3], lines[3]);
        assert_eq!(stamped.iter().map(|l| id(l)).collect::<Vec<_>>(), vec!["u-1", "a-1", "call_1", "call_1:r", "a-2"]);
        assert_eq!(j(&stamped[4])["history"], json!(true));
    }

    #[test]
    fn what_the_person_typed_is_found_inside_what_the_agent_wrapped_around_it() {
        let steps1 = steps(&[
            json!({ "step_index": 0, "type": "USER_INPUT", "created_at": at("09:00:00"), "content": "<USER_REQUEST>\nplease tidy the notes folder and tell me what moved/teamwork\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nplease tidy other things too\n</ADDITIONAL_METADATA>" }).to_string(),
            p(1, "09:00:04", "Done:\n\n- a.txt moved"),
        ]);
        let stamped = stamp(&[user("u-1", "please tidy the notes folder and tell me what moved"), text("a-1", "Done:\n- a.txt moved")], &steps1);
        assert_eq!(whens(&stamped), vec![st("09:00:00"), st("09:00:04")]);
        let brief = steps(&[json!({ "step_index": 0, "type": "USER_INPUT", "created_at": at("09:30:00"), "content": "<USER_REQUEST>\ndo it/boost\n</USER_REQUEST>" }).to_string()]);
        assert_eq!(when(&stamp(&[user("u-1", "do it")], &brief)[0]), st("09:30:00"));
    }

    #[test]
    fn a_thought_is_looked_for_only_in_the_turn_it_was_thought_in() {
        let s = steps(&[
            asked(0, &at("10:00:00"), "first"),
            p(1, "10:00:01", "Hm."),
            asked(2, &at("10:30:00"), "second"),
            planned(3, &at("10:30:02"), "", "Let me weigh the two options carefully.", &[]),
        ]);
        let stamped = stamp(
            &[user("u-1", "first"), thought("a-1", "Let me weigh the two options carefully."), user("u-2", "second"), thought("a-2", "Let me weigh the two options carefully.")],
            &s,
        );
        assert_eq!(whens(&stamped), vec![st("10:00:00"), None, st("10:30:00"), st("10:30:02")]);
        let two = steps(&[
            asked(0, &at("11:00:00"), "go"),
            planned(1, &at("11:00:01"), "", "Something else entirely, at length.", &[]),
            planned(2, &at("11:00:07"), "", "Let me weigh the two options carefully.", &[]),
        ]);
        assert_eq!(when(&stamp(&[user("u-1", "go"), thought("a-1", "Let me weigh the two options carefully.")], &two)[1]), st("11:00:07"));
    }

    #[test]
    fn words_after_the_first_have_to_be_the_next_thing_said() {
        let s = steps(&[
            asked(0, &at("10:00:00"), "go"),
            p(1, "10:00:01", "Set for later."),
            notice(2, &at("10:00:40"), "fired"),
            p(3, "10:00:41", "Something the replay does not have."),
            p(4, "10:00:50", "It rings now, loudly."),
        ]);
        let stamped = stamp(&[user("u-1", "go"), text("a-1", "Set for later.\n\nIt rings now, loudly.")], &s);
        assert_eq!(ids_whens(&stamped), vec![("u-1".into(), st("10:00:00")), ("a-1".into(), st("10:00:01"))]);
    }

    #[test]
    fn short_words_are_not_taken_for_the_start_of_a_later_longer_request() {
        let s = steps(&[asked(0, &at("10:00:00"), "first"), p(1, "10:00:02", "Right."), asked(2, &at("11:00:00"), "go ahead and deploy it now"), p(3, "11:00:05", "Deployed.")]);
        assert_eq!(
            whens(&stamp(&[user("u-1", "first"), user("u-2", "go"), text("a-2", "Deployed, all of it, to every region.")], &s)),
            vec![st("10:00:00"), None, None]
        );
    }

    #[test]
    fn after_passing_over_a_message_only_a_step_with_words_enough_to_tell_is_taken() {
        let s = steps(&[asked(0, &at("10:00:00"), "go"), p(1, "10:00:01", "A remark the replay does not have."), p(2, "10:00:05", "Done.")]);
        assert_eq!(whens(&stamp(&[user("u-1", "go"), text("a-1", "Done. Everything was deployed as planned.")], &s)), vec![st("10:00:00"), None]);
        let parts = steps(&[
            asked(0, &at("10:00:00"), "go"),
            p(1, "10:00:01", "A remark the replay does not have."),
            p(2, "10:00:05", "The timer is set for forty seconds."),
            notice(3, &at("10:00:45"), "fired"),
            p(4, "10:00:46", "DING"),
        ]);
        assert_eq!(
            whens(&stamp(&[user("u-1", "go"), text("a-1", "The timer is set for forty seconds.\n\nDING")], &parts)),
            vec![st("10:00:00"), st("10:00:05"), st("10:00:46")]
        );
        let plain_steps = steps(&[asked(0, &at("10:00:00"), "go"), p(1, "10:00:05", "Done.")]);
        assert_eq!(
            whens(&stamp(&[user("u-1", "go"), text("a-1", "Done. Everything was deployed as planned.")], &plain_steps)),
            vec![st("10:00:00"), st("10:00:05")]
        );
    }

    #[test]
    fn a_message_only_partly_found_is_not_cut() {
        let s = steps(&[asked(0, &at("10:00:00"), "go"), p(1, "10:00:01", "Set."), notice(2, &at("10:00:40"), "fired"), p(3, "10:00:41", "DING")]);
        let stamped = stamp(&[user("u-1", "go"), text("a-1", "Set.\n\nDING and something more")], &s);
        assert_eq!(ids_whens(&stamped), vec![("u-1".into(), st("10:00:00")), ("a-1".into(), st("10:00:01"))]);
        assert_eq!(words(&stamped[1]), "Set.\n\nDING and something more");
    }

    #[test]
    fn a_message_the_replay_ran_together_is_the_separate_messages_it_was_each_with_its_time() {
        let lines = vec![user("u-1", "in 40 seconds say DING"), called("call_1", "Schedule"), text("a-1", "Timer set for 40 seconds.\n\nDING"), user("u-2", "thanks")];
        let s = steps(&[
            asked(0, &at("10:00:00"), "in 40 seconds say DING"),
            planned(1, &at("10:00:00"), "", "", &[("schedule", "DurationSeconds", "40")]),
            outcome(2, &at("10:00:03"), "Tool is running as a background task", "DONE"),
            p(3, "10:00:03", "Timer set for 40 seconds."),
            notice(4, &at("10:00:43"), "<SYSTEM_MESSAGE>the timer fired</SYSTEM_MESSAGE>"),
            p(5, "10:00:43", "DING"),
            asked(6, &at("10:05:00"), "thanks"),
        ]);
        let stamped = stamp(&lines, &s);
        let shown: Vec<(String, Option<String>, Option<String>)> =
            stamped.iter().map(|l| (id(l), if id(l).starts_with("call") { None } else { Some(words(l)) }, when(l))).collect();
        assert_eq!(
            shown,
            vec![
                ("u-1".into(), Some("in 40 seconds say DING".into()), st("10:00:00")),
                ("call_1".into(), None, None),
                ("a-1".into(), Some("Timer set for 40 seconds.".into()), st("10:00:03")),
                ("a-1.1".into(), Some("DING".into()), st("10:00:43")),
                ("u-2".into(), Some("thanks".into()), st("10:05:00")),
            ]
        );
        assert_eq!(j(&stamped[3])["history"], json!(true));
    }

    #[test]
    fn steps_that_followed_each_other_with_nothing_between_stay_one_message() {
        let s = steps(&[asked(0, &at("10:00:00"), "go"), p(1, "10:00:01", "First part."), p(2, "10:00:02", "Second part."), asked(3, &at("10:01:00"), "more"), p(4, "10:01:02", "Ok.")]);
        let stamped = stamp(&[user("u-1", "go"), text("a-1", "First part.\n\nSecond part."), user("u-2", "more"), text("a-2", "Ok.")], &s);
        assert_eq!(
            ids_whens(&stamped),
            vec![("u-1".into(), st("10:00:00")), ("a-1".into(), st("10:00:01")), ("u-2".into(), st("10:01:00")), ("a-2".into(), st("10:01:02"))]
        );
        assert_eq!(words(&stamped[1]), "First part.\n\nSecond part.");
    }

    #[test]
    fn a_message_that_cannot_be_cut_where_its_steps_meet_is_left_whole_with_the_time_it_began() {
        let s = steps(&[asked(0, &at("10:00:00"), "go"), p(1, "10:00:01", "Set."), notice(2, &at("10:00:40"), "fired"), p(3, "10:00:41", "Now  it  rings.")]);
        let stamped = stamp(&[user("u-1", "go"), text("a-1", "Set.\n\nNow it rings.")], &s);
        assert_eq!(ids_whens(&stamped), vec![("u-1".into(), st("10:00:00")), ("a-1".into(), st("10:00:01"))]);
        assert_eq!(words(&stamped[1]), "Set.\n\nNow it rings.");
    }

    #[test]
    fn words_that_are_not_where_they_should_be_get_no_time_and_the_next_thing_asked_puts_it_right() {
        let lines = vec![user("u-1", "something the transcript does not have"), text("a-1", "An answer nobody wrote down."), user("u-2", "second question"), text("a-2", "Second answer.")];
        let s = steps(&[asked(0, &at("10:00:00"), "first question"), p(1, "10:00:02", "First answer."), asked(2, &at("10:10:00"), "second question"), p(3, "10:10:03", "Second answer.")]);
        let stamped = stamp(&lines, &s);
        assert_eq!(whens(&stamped), vec![None, None, st("10:10:00"), st("10:10:03")]);
        assert_eq!(stamped[0], lines[0]);
        assert_eq!(stamped[1], lines[1]);
    }

    #[test]
    fn an_answer_is_never_looked_for_past_the_next_thing_asked() {
        let lines = vec![user("u-1", "first"), text("a-1", "Yes, that is right."), user("u-2", "lost"), text("a-2", "Yes, that is right.")];
        let s = steps(&[asked(0, &at("10:00:00"), "first"), p(1, "10:00:02", "Yes, that is right."), asked(2, &at("10:10:00"), "something else entirely"), p(3, "10:10:03", "Yes, that is right.")]);
        assert_eq!(whens(&stamp(&lines, &s)), vec![st("10:00:00"), st("10:00:02"), None, None]);
    }

    #[test]
    fn short_words_are_matched_whole_or_from_the_start_and_never_found_inside_others() {
        let s = steps(&[asked(0, &at("10:00:00"), "book it"), p(1, "10:00:02", "Booked."), asked(2, &at("10:20:00"), "ok"), p(3, "10:20:01", "Good.")]);
        assert_eq!(whens(&stamp(&[user("u-9", "ok"), text("a-9", "Good.")], &s)), vec![st("10:20:00"), st("10:20:01")]);
        let twice = steps(&[asked(0, &at("11:00:00"), "yes"), p(1, "11:00:01", "One."), asked(2, &at("11:30:00"), "yes"), p(3, "11:30:01", "Two.")]);
        assert_eq!(
            whens(&stamp(&[user("u-1", "yes"), text("a-1", "One."), user("u-2", "yes"), text("a-2", "Two.")], &twice)),
            vec![st("11:00:00"), st("11:00:01"), st("11:30:00"), st("11:30:01")]
        );
    }

    #[test]
    fn a_message_the_replay_left_out_is_passed_over_only_for_words_long_enough_to_tell_apart() {
        let s = steps(&[
            asked(0, &at("10:00:00"), "go"),
            p(1, "10:00:01", "A remark the replay does not have."),
            p(2, "10:00:05", "The long answer that the replay does have."),
            p(3, "10:00:09", "Fine."),
        ]);
        assert_eq!(whens(&stamp(&[user("u-1", "go"), text("a-1", "The long answer that the replay does have.")], &s)), vec![st("10:00:00"), st("10:00:05")]);
        assert_eq!(whens(&stamp(&[user("u-1", "go"), text("a-1", "Fine.")], &s)), vec![st("10:00:00"), None]);
        let mut many_lines = vec![asked(0, &at("11:00:00"), "go")];
        for i in 1..=6 {
            many_lines.push(p(i, &format!("11:00:0{i}"), &format!("Remark number {i} that the replay lacks.")));
        }
        many_lines.push(p(7, "11:00:09", "The long answer that the replay does have."));
        let many = steps(&many_lines);
        assert_eq!(whens(&stamp(&[user("u-1", "go"), text("a-1", "The long answer that the replay does have.")], &many)), vec![st("11:00:00"), None]);
        let fewer: Vec<AgyStep> = many.iter().filter(|s| s.index != 3).cloned().collect();
        assert_eq!(when(&stamp(&[user("u-1", "go"), text("a-1", "The long answer that the replay does have.")], &fewer)[1]), st("11:00:09"));
    }

    #[test]
    fn a_time_is_never_earlier_than_the_one_before_it() {
        let s = steps(&[asked(0, &at("10:00:30"), "go"), p(1, "10:00:10", "Done."), asked(2, &at("10:00:50"), "again")]);
        assert_eq!(
            whens(&stamp(&[user("u-1", "go"), text("a-1", "Done."), user("u-2", "again")], &s)),
            vec![st("10:00:30"), st("10:00:30"), st("10:00:50")]
        );
    }

    #[test]
    fn a_step_with_no_time_gives_none_and_a_line_that_has_one_keeps_it() {
        let s = steps(&[json!({ "step_index": 0, "type": "USER_INPUT", "content": "<USER_REQUEST>\ngo\n</USER_REQUEST>" }).to_string(), p(1, "10:00:10", "Done.")]);
        let already = serde_json::to_vec(&json!({
            "type": "assistant", "uuid": "a-1", "message": { "role": "assistant", "content": [{ "type": "text", "text": "Done." }] }, "timestamp": "2020-01-01T00:00:00.000Z",
        }))
        .unwrap();
        let stamped = stamp(&[user("u-1", "go"), already], &s);
        assert_eq!(whens(&stamped), vec![None, Some("2020-01-01T00:00:00.000Z".to_string())]);
    }

    #[test]
    fn with_nothing_on_disk_every_line_is_the_one_that_came() {
        let lines = vec![user("u-1", "go"), text("a-1", "Done."), b"not a line".to_vec(), b"{\"type\":\"result\"}".to_vec()];
        assert_eq!(stamp(&lines, &[]), lines);
        let stamped = stamp(&lines, &steps(&[asked(0, &at("10:00:00"), "go"), p(1, "10:00:01", "Done.")]));
        assert_eq!(stamped[2], lines[2]);
        assert_eq!(stamped[3], lines[3]);
    }
}
