//! What attached viewers have on screen that the scrollback does not hold, ported from `Host/ChatLive.cs`.
//!
//! Follows the pane's rules for a message being said: it starts at `content_block_start`, grows with
//! each delta, and is over when a kept line of its kind arrives. A turn that ends with one still open
//! keeps it first, so the scrollback is all a later viewer needs. Every caller holds the lock the
//! scrollback is appended under, which makes the two one state.

use chrono::{DateTime, Utc};
use serde_json::{Value, json};

use crate::chat_stream::text;

/// How an interrupted line is told, as the CLI says it and the pane reads it.
const INTERRUPTED: &str = "[Request interrupted by user";

#[derive(Clone, Debug)]
struct Draft {
    id: u64,
    kind: String,
    text: String,
}

#[derive(Clone, Debug)]
pub struct ChatLive {
    drafts: Vec<Draft>,
    says_work: bool,
    current: Option<u64>,
    working: Option<Vec<u8>>,
    made: u64,
    next_draft: u64,
}

impl ChatLive {
    /// `says_work`: the agent's translator says when work starts with nothing kept (a live `system init`); a CLI's own is not that.
    pub fn new(says_work: bool) -> Self {
        Self { drafts: Vec::new(), says_work, current: None, working: None, made: 0, next_draft: 0 }
    }

    /// Another conversation is served: nothing of the last one is being said.
    pub fn reset(&mut self) {
        self.drafts.clear();
        self.current = None;
        self.working = None;
    }

    /// A line only the viewers attached now are sent.
    pub fn said(&mut self, line: &[u8]) {
        let Ok(root) = serde_json::from_slice::<Value>(line) else {
            return;
        };
        if !root.is_object() || !text(&root, "parent_tool_use_id").is_empty() {
            return;
        }
        let kind = text(&root, "type");
        if kind == "system" && text(&root, "subtype") == "init" {
            if self.says_work {
                self.working = Some(line.to_vec());
            }
            return;
        }
        if kind != "stream_event" {
            return;
        }
        let Some(ev) = root.get("event").filter(|e| e.is_object()) else {
            return;
        };
        match text(ev, "type") {
            "message_start" => {
                self.drafts.clear();
                self.current = None;
            }
            "content_block_start" => {
                self.current = None;
                let block_kind = ev.get("content_block").map(|b| text(b, "type")).unwrap_or("");
                if block_kind == "text" || block_kind == "thinking" {
                    self.next_draft += 1;
                    let id = self.next_draft;
                    self.drafts.push(Draft { id, kind: block_kind.to_string(), text: String::new() });
                    self.current = Some(id);
                }
            }
            "content_block_delta" => {
                let (Some(current), Some(delta)) = (self.current, ev.get("delta")) else {
                    return;
                };
                let more = match text(delta, "type") {
                    "text_delta" => text(delta, "text"),
                    "thinking_delta" => text(delta, "thinking"),
                    _ => "",
                };
                if let Some(draft) = self.drafts.iter_mut().find(|d| d.id == current) {
                    draft.text.push_str(more);
                }
            }
            _ => {}
        }
    }

    /// The lines to keep for a line about to be kept, in order: what was still being said when it ends the turn, then the line.
    pub fn keep(&mut self, line: &[u8], now: DateTime<Utc>) -> Vec<Vec<u8>> {
        let mut kept = Vec::with_capacity(1);
        if let Ok(root) = serde_json::from_slice::<Value>(line) {
            let kind = if root.is_object() { text(&root, "type") } else { "" };
            let top = root.is_object() && text(&root, "parent_tool_use_id").is_empty();
            let content = root
                .get("message")
                .filter(|m| m.is_object())
                .and_then(|m| m.get("content"))
                .and_then(Value::as_array);
            if kind == "assistant" && top && let Some(content) = content {
                for block in content {
                    let block_kind = text(block, "type");
                    if (block_kind == "text" || block_kind == "thinking")
                        && let Some(at) = self.drafts.iter().position(|d| d.kind == block_kind)
                    {
                        self.drafts.remove(at);
                    }
                }
            } else if kind == "result"
                || (kind == "user" && top && words(&root).trim_start().starts_with(INTERRUPTED))
            {
                kept.extend(self.ending(now));
                if kind == "result" {
                    self.working = None;
                }
            }
        }
        kept.push(line.to_vec());
        kept
    }

    /// What was being said, as lines to keep, when nothing more of it will come: the turn or the session is over.
    pub fn ending(&mut self, now: DateTime<Utc>) -> Vec<Vec<u8>> {
        let at = now.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string();
        let drafts = std::mem::take(&mut self.drafts);
        let mut lines = Vec::with_capacity(drafts.len());
        for draft in drafts {
            self.made += 1;
            let block = if draft.kind == "text" {
                json!({ "type": "text", "text": draft.text })
            } else {
                json!({ "type": "thinking", "thinking": draft.text })
            };
            let line = json!({
                "type": "assistant",
                "uuid": format!("cut-{}", self.made),
                "partial": true,
                "message": { "role": "assistant", "content": [block] },
                "parent_tool_use_id": null,
                "timestamp": at,
            });
            lines.push(serde_json::to_vec(&line).unwrap_or_default());
        }
        self.current = None;
        lines
    }

    /// The live lines that bring a viewer attaching now to where the others are, after the scrollback.
    pub fn now(&self) -> Vec<Vec<u8>> {
        let mut lines = Vec::new();
        if let Some(working) = &self.working {
            lines.push(working.clone());
        }
        for draft in &self.drafts {
            lines.push(event(json!({ "type": "content_block_start", "content_block": { "type": draft.kind } })));
            if draft.text.is_empty() {
                continue;
            }
            let delta = if draft.kind == "text" {
                json!({ "type": "text_delta", "text": draft.text })
            } else {
                json!({ "type": "thinking_delta", "thinking": draft.text })
            };
            lines.push(event(json!({ "type": "content_block_delta", "delta": delta })));
        }
        if let Some(last) = self.drafts.last()
            && self.current != Some(last.id)
        {
            lines.push(event(json!({ "type": "content_block_start", "content_block": { "type": "other" } })));
        }
        lines
    }
}

fn event(ev: Value) -> Vec<u8> {
    serde_json::to_vec(&json!({ "type": "stream_event", "event": ev, "parent_tool_use_id": null })).unwrap_or_default()
}

/// What a user line says: its content when that is words, else its first text.
fn words(line: &Value) -> &str {
    let Some(content) = line.get("message").filter(|m| m.is_object()).and_then(|m| m.get("content")) else {
        return "";
    };
    match content {
        Value::String(s) => s,
        Value::Array(blocks) => blocks.iter().find(|b| text(b, "type") == "text").map_or("", |b| text(b, "text")),
        _ => "",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 3, 4, 10, 0, 5).unwrap()
    }

    fn b(json: &str) -> Vec<u8> {
        json.as_bytes().to_vec()
    }

    fn j(line: &[u8]) -> Value {
        serde_json::from_slice(line).unwrap()
    }

    fn start(kind: &str) -> Vec<u8> {
        b(&format!(
            "{{\"type\":\"stream_event\",\"event\":{{\"type\":\"content_block_start\",\"index\":0,\"content_block\":{{\"type\":\"{kind}\"}}}}}}"
        ))
    }

    fn delta(text: &str) -> Vec<u8> {
        serde_json::to_vec(&json!({ "type": "stream_event", "event": { "type": "content_block_delta", "delta": { "type": "text_delta", "text": text } } })).unwrap()
    }

    fn thinking(text: &str) -> Vec<u8> {
        serde_json::to_vec(&json!({ "type": "stream_event", "event": { "type": "content_block_delta", "delta": { "type": "thinking_delta", "thinking": text } } })).unwrap()
    }

    const MESSAGE_START: &str = r#"{"type":"stream_event","event":{"type":"message_start"}}"#;
    const INIT: &str = r#"{"type":"system","subtype":"init","session_id":"s1","model":"m"}"#;
    const RESULT: &str = r#"{"type":"result","subtype":"success","is_error":false}"#;

    fn said(kind: &str, text: &str) -> Vec<u8> {
        let block = if kind == "text" { json!({ "type": "text", "text": text }) } else { json!({ "type": "thinking", "thinking": text }) };
        serde_json::to_vec(&json!({ "type": "assistant", "message": { "role": "assistant", "content": [block] }, "parent_tool_use_id": null })).unwrap()
    }

    /// What the replayed lines come to, read as the pane reads them: each message begun, with all it was sent.
    fn shown(lines: &[Vec<u8>]) -> Vec<(String, String)> {
        let mut shown: Vec<(String, String)> = Vec::new();
        let mut growing = false;
        for line in lines.iter().map(|l| j(l)).filter(|l| l["type"] == "stream_event") {
            assert!(line["parent_tool_use_id"].is_null());
            let ev = &line["event"];
            if ev["type"] == "content_block_start" {
                let kind = ev["content_block"]["type"].as_str().unwrap();
                growing = kind == "text" || kind == "thinking";
                if growing {
                    shown.push((kind.to_string(), String::new()));
                }
            } else if growing {
                let delta = &ev["delta"];
                let more = if delta["type"] == "text_delta" { delta["text"].as_str().unwrap() } else { delta["thinking"].as_str().unwrap() };
                shown.last_mut().unwrap().1.push_str(more);
            }
        }
        shown
    }

    fn pairs(items: &[(&str, &str)]) -> Vec<(String, String)> {
        items.iter().map(|(k, t)| (k.to_string(), t.to_string())).collect()
    }

    #[test]
    fn a_viewer_that_attaches_is_told_what_is_being_said_whole_and_nothing_that_was_already_kept() {
        let mut live = ChatLive::new(false);
        assert!(live.now().is_empty());
        live.said(MESSAGE_START.as_bytes());
        live.said(&start("thinking"));
        live.said(&thinking("Let me "));
        live.said(&thinking("see."));
        assert_eq!(pairs(&[("thinking", "Let me see.")]), shown(&live.now()));
        assert_eq!(pairs(&[("thinking", "Let me see.")]), shown(&live.now()));

        live.said(&start("text"));
        live.said(&delta("The ans"));
        assert_eq!(pairs(&[("thinking", "Let me see."), ("text", "The ans")]), shown(&live.now()));
        assert_eq!(vec![said("thinking", "Let me see.")], live.keep(&said("thinking", "Let me see."), now()));
        live.said(&delta("wer."));
        assert_eq!(pairs(&[("text", "The answer.")]), shown(&live.now()));
        live.keep(&said("text", "The answer."), now());
        assert!(live.now().is_empty());
    }

    #[test]
    fn a_turn_that_ends_with_something_half_said_keeps_it_ahead_of_its_end() {
        let mut live = ChatLive::new(false);
        live.said(&start("thinking"));
        live.said(&thinking("Hm."));
        live.said(&start("text"));
        live.said(&delta("Half of an "));
        live.said(&start("text"));
        let kept = live.keep(RESULT.as_bytes(), now());
        assert_eq!(4, kept.len());
        assert_eq!(RESULT.as_bytes(), kept[3].as_slice());
        assert_eq!("", j(&kept[2])["message"]["content"][0]["text"]);
        let cut: Vec<Value> = kept.iter().take(2).map(|l| j(l)).collect();
        for l in &cut {
            assert_eq!(
                ("assistant", true, "2026-03-04T10:00:05.000Z", true),
                (l["type"].as_str().unwrap(), l["partial"].as_bool().unwrap(), l["timestamp"].as_str().unwrap(), l["parent_tool_use_id"].is_null())
            );
        }
        assert_eq!(
            ("thinking", "Hm."),
            (cut[0]["message"]["content"][0]["type"].as_str().unwrap(), cut[0]["message"]["content"][0]["thinking"].as_str().unwrap())
        );
        assert_eq!(
            ("text", "Half of an "),
            (cut[1]["message"]["content"][0]["type"].as_str().unwrap(), cut[1]["message"]["content"][0]["text"].as_str().unwrap())
        );
        assert_ne!(cut[0]["uuid"], cut[1]["uuid"]);
        assert!(live.now().is_empty());
        assert_eq!(vec![b(RESULT)], live.keep(RESULT.as_bytes(), now()));
    }

    #[test]
    fn only_the_end_of_a_turn_keeps_what_was_half_said() {
        let cases: &[(&str, bool)] = &[
            (r#"{"type":"user","message":{"role":"user","content":"[Request interrupted by user]"},"parent_tool_use_id":null}"#, true),
            (r#"{"type":"user","message":{"role":"user","content":[{"type":"text","text":"[Request interrupted by user for tool use]"}]}}"#, true),
            (r#"{"type":"user","message":{"role":"user","content":"carry on"}}"#, false),
            (r#"{"type":"user","message":{"role":"user","content":"[Request interrupted by user]"},"parent_tool_use_id":"toolu_1"}"#, false),
            (r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","content":"ok"}]}}"#, false),
            (r#"{"type":"system","subtype":"compact_boundary"}"#, false),
            ("not a line", false),
        ];
        for (line, ends) in cases {
            let mut live = ChatLive::new(false);
            live.said(&start("text"));
            live.said(&delta("So far"));
            let kept = live.keep(line.as_bytes(), now());
            assert_eq!(if *ends { 2 } else { 1 }, kept.len(), "{line}");
            assert_eq!(line.as_bytes(), kept.last().unwrap().as_slice());
            assert_eq!(if *ends { 0 } else { 1 }, shown(&live.now()).len(), "{line}");
        }
    }

    #[test]
    fn what_was_being_said_when_the_session_ends_is_kept_one_line_for_each_message_open() {
        let mut live = ChatLive::new(false);
        live.said(&start("text"));
        live.said(&delta("   "));
        live.said(&start("text"));
        live.said(&delta("Last words"));
        let cut = live.ending(now());
        let texts: Vec<String> = cut.iter().map(|l| j(l)["message"]["content"][0]["text"].as_str().unwrap().to_string()).collect();
        assert_eq!(vec!["   ", "Last words"], texts);
        assert!(live.ending(now()).is_empty());
        assert!(live.now().is_empty());
    }

    #[test]
    fn a_kept_line_ends_the_message_of_its_kind_that_began_first_and_no_other() {
        let mut live = ChatLive::new(false);
        live.said(&start("text"));
        live.said(&delta("first"));
        live.said(&start("thinking"));
        live.said(&thinking("a thought"));
        live.said(&start("text"));
        live.said(&delta("second"));
        live.keep(&said("text", "first"), now());
        assert_eq!(pairs(&[("thinking", "a thought"), ("text", "second")]), shown(&live.now()));
        live.keep(
            br#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"t1","name":"Read","input":{}}]},"parent_tool_use_id":null}"#,
            now(),
        );
        live.keep(
            br#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"from a subagent"}]},"parent_tool_use_id":"toolu_9"}"#,
            now(),
        );
        assert_eq!(pairs(&[("thinking", "a thought"), ("text", "second")]), shown(&live.now()));
    }

    #[test]
    fn a_new_message_from_the_model_ends_what_was_being_said() {
        let mut live = ChatLive::new(false);
        live.said(&start("text"));
        live.said(&delta("never kept"));
        live.said(MESSAGE_START.as_bytes());
        assert!(live.now().is_empty());
        live.said(&delta("stray"));
        assert!(live.now().is_empty());
    }

    #[test]
    fn a_call_being_written_after_a_message_does_not_get_that_messages_place() {
        let mut live = ChatLive::new(false);
        live.said(&start("text"));
        live.said(&delta("Reading the file."));
        live.said(&start("tool_use"));
        live.said(br#"{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"input_json_delta","partial_json":"{\"file"}}}"#);
        let told = live.now();
        assert_eq!(pairs(&[("text", "Reading the file.")]), shown(&told));
        assert_eq!("other", j(told.last().unwrap())["event"]["content_block"]["type"]);
        live.said(&delta("never part of the message"));
        assert_eq!(pairs(&[("text", "Reading the file.")]), shown(&live.now()));

        let mut growing = ChatLive::new(false);
        growing.said(&start("text"));
        growing.said(&delta("Still going"));
        assert_eq!(2, growing.now().len());
    }

    #[test]
    fn a_message_kept_while_another_grows_leaves_the_growing_one_last_and_current() {
        let mut live = ChatLive::new(false);
        live.said(&start("text"));
        live.said(&delta("one"));
        live.said(&start("thinking"));
        live.said(&thinking("two"));
        live.keep(&said("text", "one"), now());
        live.said(&thinking(" more"));
        let told = live.now();
        assert_eq!(pairs(&[("thinking", "two more")]), shown(&told));
        assert_eq!(2, told.len());
    }

    #[test]
    fn what_a_subagent_is_saying_is_not_a_message_of_the_conversation() {
        let mut live = ChatLive::new(false);
        live.said(br#"{"type":"stream_event","event":{"type":"content_block_start","content_block":{"type":"text"}},"parent_tool_use_id":"toolu_9"}"#);
        live.said(br#"{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"inside"}},"parent_tool_use_id":"toolu_9"}"#);
        assert!(live.now().is_empty());
    }

    #[test]
    fn an_agent_said_to_be_at_work_is_at_work_for_a_new_viewer_until_the_turn_ends() {
        let mut agent = ChatLive::new(true);
        agent.said(INIT.as_bytes());
        assert_eq!(vec![b(INIT)], agent.now());
        agent.said(&start("text"));
        assert_eq!(2, agent.now().len());
        agent.keep(br#"{"type":"user","message":{"role":"user","content":"[Request interrupted by user]"}}"#, now());
        assert_eq!(vec![b(INIT)], agent.now());
        agent.keep(RESULT.as_bytes(), now());
        assert!(agent.now().is_empty());

        let mut cli = ChatLive::new(false);
        cli.said(INIT.as_bytes());
        assert!(cli.now().is_empty());
    }

    #[test]
    fn another_conversation_starts_with_nothing_being_said() {
        let mut live = ChatLive::new(true);
        live.said(INIT.as_bytes());
        live.said(&start("text"));
        live.said(&delta("about the last one"));
        live.reset();
        assert!(live.now().is_empty());
        assert_eq!(vec![b(RESULT)], live.keep(RESULT.as_bytes(), now()));
    }

    #[test]
    fn cut_lines_go_on_counting_across_conversations() {
        let mut live = ChatLive::new(false);
        live.said(&start("text"));
        let first = live.ending(now());
        live.reset();
        live.said(&start("text"));
        let second = live.ending(now());
        assert_eq!(("cut-1", "cut-2"), (j(&first[0])["uuid"].as_str().unwrap(), j(&second[0])["uuid"].as_str().unwrap()));
    }
}
