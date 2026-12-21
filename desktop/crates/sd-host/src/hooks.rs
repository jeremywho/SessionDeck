//! Per-launch hook wiring and hook-event interpretation (`Host/Hooks.cs`).
//!
//! Neither CLI's user config is touched: Claude takes a settings file on its command line, Codex
//! takes inline `-c` overrides, Agy reads a `hooks.json` from an `--add-dir` folder. Every event
//! is pointed back at this host.

use std::collections::HashMap;

use serde_json::{Map, Value, json};

pub const COMMAND_PLACEHOLDER: &str = "{SD_HOOK_CMD}";
pub const CLAUDE_SETTINGS_PLACEHOLDER: &str = "{SD_CLAUDE_SETTINGS}";
pub const AGY_HOOKS_DIR_PLACEHOLDER: &str = "{SD_AGY_HOOKS_DIR}";

/// Agy's hooks block its agent loop and PreInvocation fires per model call, so the forwarder is
/// curl rather than this exe, and no tool events are wired.
const AGY_EVENTS: [&str; 3] = ["SessionStart", "PreInvocation", "Stop"];

const CLAUDE_EVENTS: [&str; 7] = [
    "SessionStart",
    "UserPromptSubmit",
    "PreToolUse",
    "PostToolUse",
    "Notification",
    "Stop",
    "SessionEnd",
];

/// No tool events for Codex: its hooks run synchronously (an `async` handler never fires,
/// measured on 0.155.1), and the rollout scanner already reports Codex's last tool.
const CODEX_EVENTS: [&str; 6] = [
    "SessionStart",
    "UserPromptSubmit",
    "PermissionRequest",
    "Stop",
    "Interrupt",
    "SessionEnd",
];

pub fn hook_command(exe: &str, port: u16, token: &str) -> String {
    format!("{} --hook {port} {token}", exe.replace('\\', "/"))
}

/// Claude: a settings JSON that registers every event as an async hook, the exe single-quoted.
/// The exe ends at the last ` --hook `, so a path with spaces stays whole.
pub fn claude_settings_json(hook_command: &str) -> String {
    let split = hook_command
        .rfind(" --hook ")
        .or_else(|| hook_command.find(' '))
        .map(|at| hook_command.split_at(at));
    let cmd = match split {
        Some((exe, rest)) => format!("'{exe}'{rest}"),
        None => format!("'{hook_command}'"),
    };
    let mut events = Map::new();
    for ev in CLAUDE_EVENTS {
        events.insert(
            ev.to_string(),
            json!([{ "hooks": [{ "type": "command", "command": cmd, "async": true, "timeout": 10 }] }]),
        );
    }
    let mut root = Map::new();
    root.insert("hooks".to_string(), Value::Object(events));
    pretty(&Value::Object(root))
}

/// Codex: one `-c` override per event, each a TOML array literal, single-quoted at the PowerShell
/// level so the double quotes inside reach codex untouched.
pub fn codex_args(hook_command: &str) -> String {
    let mut s = String::from("--dangerously-bypass-hook-trust");
    for ev in CODEX_EVENTS {
        let timeout = if ev == "Interrupt" || ev == "SessionEnd" { 3 } else { 10 };
        s.push_str(&format!(
            " -c 'hooks.{ev}=[{{hooks=[{{type=\"command\",command=\"{hook_command}\",timeout={timeout}}}]}}]'"
        ));
    }
    s
}

/// Agy: the `hooks.json` for a per-host folder. Agy's payload carries no event name, so each
/// command names its event in the path. No quotes or backslashes anywhere: agy's parser rejects them.
pub fn agy_hooks_json(port: u16, token: &str) -> String {
    let mut events = Map::new();
    for ev in AGY_EVENTS {
        events.insert(
            ev.to_string(),
            json!([{ "command": agy_hook_command(port, token, ev), "timeout": 5 }]),
        );
    }
    let mut root = Map::new();
    root.insert("sessiondeck".to_string(), Value::Object(events));
    pretty(&Value::Object(root))
}

pub fn agy_hook_command(port: u16, token: &str, event_name: &str) -> String {
    format!(
        "%SystemRoot%/System32/curl.exe -s -m 2 -X POST --data-binary @- http://127.0.0.1:{port}/hook/{event_name}?token={token}"
    )
}

fn pretty(value: &Value) -> String {
    serde_json::to_string_pretty(value).unwrap_or_default()
}

/// The status an event implies. `pending` says the turn armed something that will wake the
/// session by itself (see [`defers`]): its end is then "scheduled", not idle. "waiting" means the
/// session needs a person; Claude's idle notification, sent a minute after any turn ends, carries
/// no such meaning and changes nothing.
pub fn status_for(event_name: &str, root: &Value, pending: bool) -> Option<&'static str> {
    match event_name {
        "SessionStart" => (start_source(root) != "compact").then_some("idle"),
        "UserPromptSubmit" | "PreInvocation" | "PostToolUse" => Some("busy"),
        "PreToolUse" => Some(if asks_user(tool_name(root)) { "waiting" } else { "busy" }),
        "PermissionRequest" => Some("waiting"),
        "Notification" => notification_status(root),
        "Stop" => Some(if pending { "scheduled" } else { "idle" }),
        "Interrupt" => Some("idle"),
        "SessionEnd" => Some("ended"),
        _ => None,
    }
}

/// Claude runs the same hooks inside subagents, stamping those events with the agent's id. A
/// subagent's tool call says nothing about the session's own turn.
pub fn from_subagent(root: &Value) -> bool {
    root.get("agent_id")
        .and_then(Value::as_str)
        .is_some_and(|id| !id.is_empty())
}

/// How many agy.exe lie between the hook's sender and `pane_child_pid` (the pane's child counts
/// when it is agy itself), or -1 when the sender is not under the pane at all. The pane's own agy
/// is one hop; an agent the conversation fanned out to has its parent agy above it as well.
pub fn agy_hops(table: &HashMap<u32, (u32, String)>, sender_pid: u32, pane_child_pid: u32) -> i32 {
    let mut agys = 0;
    let mut p = sender_pid;
    for _ in 0..24 {
        if p == 0 {
            break;
        }
        let Some((parent, name)) = table.get(&p) else {
            return -1;
        };
        if name.eq_ignore_ascii_case("agy.exe") {
            agys += 1;
        }
        if p == pane_child_pid {
            return agys;
        }
        p = *parent;
    }
    -1
}

pub fn from_child_agy(agy_hops: i32) -> bool {
    agy_hops >= 2
}

/// Why a SessionStart fired: startup, resume, clear, or compact.
pub fn start_source(root: &Value) -> &str {
    str_field(root, "source")
}

pub fn tool_name(root: &Value) -> &str {
    str_field(root, "tool_name")
}

pub fn asks_user(tool: &str) -> bool {
    tool == "AskUserQuestion"
}

/// A tool whose effect outlives the turn, is certain to wake the session later, and which nothing
/// outside the hooks can see. A monitor or background shell is not here: the app sees those run
/// and end as shells under the session's own process.
pub fn defers(root: &Value) -> bool {
    match tool_name(root) {
        "CronCreate" => true,
        "ScheduleWakeup" => !stops_loop(root),
        _ => false,
    }
}

/// A ScheduleWakeup with `stop: true` ends the loop; nothing will wake the session after it.
pub fn stops_loop(root: &Value) -> bool {
    tool_name(root) == "ScheduleWakeup"
        && root
            .get("tool_input")
            .filter(|i| i.is_object())
            .and_then(|i| i.get("stop"))
            == Some(&Value::Bool(true))
}

fn str_field<'a>(root: &'a Value, name: &str) -> &'a str {
    root.get(name).and_then(Value::as_str).unwrap_or("")
}

fn contains_ignore_case(haystack: &str, needle: &str) -> bool {
    haystack.to_ascii_lowercase().contains(needle)
}

fn notification_status(root: &Value) -> Option<&'static str> {
    if let Some(kind) = root.get("notification_type").and_then(Value::as_str) {
        let asks = contains_ignore_case(kind, "permission") || contains_ignore_case(kind, "elicit");
        return asks.then_some("waiting");
    }
    let message = root.get("message").and_then(Value::as_str)?;
    contains_ignore_case(message, "permission").then_some("waiting")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn j(s: &str) -> Value {
        serde_json::from_str(s).unwrap()
    }

    #[test]
    fn a_subagents_hook_events_are_told_apart_by_their_agent_id() {
        assert!(from_subagent(&j(
            r#"{"hook_event_name": "PreToolUse", "tool_name": "Bash", "agent_id": "aa2958c3833db8871", "agent_type": "general-purpose"}"#
        )));
        assert!(!from_subagent(&j(r#"{"hook_event_name": "PreToolUse", "tool_name": "Bash"}"#)));
        assert!(!from_subagent(&j(
            r#"{"hook_event_name": "PreToolUse", "tool_name": "Bash", "agent_type": "my-agent"}"#
        )));
        assert!(!from_subagent(&j(r#"{"agent_id": ""}"#)));
        assert!(!from_subagent(&j(r#"{"agent_id": 7}"#)));
    }

    #[test]
    fn a_turn_that_armed_a_wakeup_ends_scheduled_not_idle() {
        assert_eq!(status_for("Stop", &j("{}"), true), Some("scheduled"));
        assert_eq!(status_for("Stop", &j("{}"), false), Some("idle"));
    }

    #[test]
    fn only_tools_that_wake_the_session_later_defer() {
        for (tool, input, expected) in [
            ("ScheduleWakeup", "{}", true),
            ("ScheduleWakeup", r#"{"delaySeconds": 600, "noop": true}"#, true),
            ("ScheduleWakeup", r#"{"stop": true}"#, false),
            ("ScheduleWakeup", r#"{"stop": false, "delaySeconds": 60}"#, true),
            ("CronCreate", "{}", true),
            ("Monitor", "{}", false),
            ("Bash", r#"{"run_in_background": true}"#, false),
            ("Bash", r#"{"run_in_background": false}"#, false),
            ("Bash", "{}", false),
            ("Read", "{}", false),
        ] {
            let root = j(&format!(r#"{{"tool_name": "{tool}", "tool_input": {input}}}"#));
            assert_eq!(defers(&root), expected, "{tool} {input}");
        }
    }

    #[test]
    fn stopping_a_loop_releases_the_turn_and_a_monitor_never_held_it() {
        assert!(stops_loop(&j(r#"{"tool_name": "ScheduleWakeup", "tool_input": {"stop": true}}"#)));
        assert!(!stops_loop(&j(
            r#"{"tool_name": "ScheduleWakeup", "tool_input": {"delaySeconds": 60}}"#
        )));
        assert!(!stops_loop(&j(r#"{"tool_name": "Monitor", "tool_input": {"stop": true}}"#)));
        assert!(!stops_loop(&j(r#"{"tool_name": "ScheduleWakeup", "tool_input": {"stop": "true"}}"#)));
        assert_eq!(status_for("Stop", &j("{}"), false), Some("idle"));
    }

    #[test]
    fn a_compaction_session_start_changes_nothing() {
        assert_eq!(status_for("SessionStart", &j(r#"{"source": "compact"}"#), false), None);
        assert_eq!(status_for("SessionStart", &j(r#"{"source": "startup"}"#), false), Some("idle"));
    }

    #[test]
    fn claudes_idle_notification_changes_nothing() {
        assert_eq!(
            status_for(
                "Notification",
                &j(r#"{"notification_type": "idle_prompt", "message": "Claude is waiting for your input"}"#),
                false
            ),
            None
        );
    }

    #[test]
    fn prompts_for_a_person_are_waiting() {
        for json in [
            r#"{"notification_type": "permission_prompt"}"#,
            r#"{"notification_type": "elicitation_dialog"}"#,
            r#"{"message": "Claude needs your permission to use Bash"}"#,
            r#"{"message": "Claude needs your PERMISSION to use Bash"}"#,
        ] {
            assert_eq!(status_for("Notification", &j(json), false), Some("waiting"), "{json}");
        }
        assert_eq!(
            status_for("Notification", &j(r#"{"notification_type": "idle", "message": "permission"}"#), false),
            None
        );
    }

    #[test]
    fn asking_the_user_a_question_is_waiting_at_once() {
        assert_eq!(status_for("PreToolUse", &j(r#"{"tool_name": "AskUserQuestion"}"#), false), Some("waiting"));
        assert_eq!(status_for("PreToolUse", &j(r#"{"tool_name": "Bash"}"#), false), Some("busy"));
    }

    #[test]
    fn every_event_maps_to_its_status() {
        let empty = j("{}");
        assert_eq!(status_for("UserPromptSubmit", &empty, false), Some("busy"));
        assert_eq!(status_for("PostToolUse", &empty, false), Some("busy"));
        assert_eq!(status_for("PermissionRequest", &empty, false), Some("waiting"));
        assert_eq!(status_for("Interrupt", &empty, true), Some("idle"));
        assert_eq!(status_for("SessionEnd", &empty, false), Some("ended"));
        assert_eq!(status_for("Unknown", &empty, false), None);
        assert_eq!(status_for("", &empty, false), None);
    }

    #[test]
    fn the_hooks_file_wires_the_three_events_through_curl_and_names_each_in_the_query() {
        let json = agy_hooks_json(47631, "ABCDEF");
        let doc = j(&json);
        let named = &doc["sessiondeck"];
        for ev in ["SessionStart", "PreInvocation", "Stop"] {
            let handler = &named[ev][0];
            let command = handler["command"].as_str().unwrap();
            assert!(command.contains("curl.exe"));
            assert!(command.contains(&format!("http://127.0.0.1:47631/hook/{ev}?token=ABCDEF")));
            assert_eq!(handler["timeout"].as_i64(), Some(5));
        }
        assert!(named.get("PreToolUse").is_none());
        assert!(!json.contains('\\'));
        let keys: Vec<_> = named.as_object().unwrap().keys().map(String::as_str).collect();
        assert_eq!(keys, AGY_EVENTS);
    }

    #[test]
    fn a_model_call_means_working_and_a_stop_means_the_turn_ended() {
        assert_eq!(status_for("PreInvocation", &j(r#"{"invocationNum": 0}"#), false), Some("busy"));
        assert_eq!(
            status_for("Stop", &j(r#"{"terminationReason": "NO_TOOL_CALL", "fullyIdle": true}"#), false),
            Some("idle")
        );
        assert_eq!(status_for("SessionStart", &j(r#"{"conversationId": "x"}"#), false), Some("idle"));
    }

    fn tree() -> HashMap<u32, (u32, String)> {
        [
            (50, 1, "pwsh.exe"),
            (51, 50, "agy.exe"),
            (52, 51, "cmd.exe"),
            (53, 52, "curl.exe"),
            (60, 51, "pwsh.exe"),
            (61, 60, "agy.exe"),
            (62, 61, "cmd.exe"),
            (63, 62, "curl.exe"),
            (70, 61, "bash.exe"),
            (71, 70, "agy.exe"),
            (72, 71, "curl.exe"),
            (90, 1, "agy.exe"),
            (91, 90, "curl.exe"),
        ]
        .into_iter()
        .map(|(pid, parent, name)| (pid, (parent, name.to_string())))
        .collect()
    }

    #[test]
    fn the_panes_own_agy_is_one_hop_and_a_fanned_out_agent_is_two_or_more() {
        let t = tree();
        assert_eq!(agy_hops(&t, 53, 50), 1);
        assert!(!from_child_agy(agy_hops(&t, 53, 50)));
        assert_eq!(agy_hops(&t, 63, 50), 2);
        assert!(from_child_agy(agy_hops(&t, 63, 50)));
        assert_eq!(agy_hops(&t, 72, 50), 3);
        assert!(from_child_agy(agy_hops(&t, 72, 50)));
    }

    #[test]
    fn a_pane_whose_child_is_agy_itself_counts_the_same_way() {
        let t: HashMap<u32, (u32, String)> = [
            (40, 1, "agy.exe"),
            (41, 40, "cmd.exe"),
            (42, 41, "curl.exe"),
            (43, 40, "pwsh.exe"),
            (44, 43, "AGY.EXE"),
            (45, 44, "cmd.exe"),
            (46, 45, "curl.exe"),
        ]
        .into_iter()
        .map(|(pid, parent, name)| (pid, (parent, name.to_string())))
        .collect();
        assert_eq!(agy_hops(&t, 42, 40), 1);
        assert!(!from_child_agy(agy_hops(&t, 42, 40)));
        assert_eq!(agy_hops(&t, 46, 40), 2);
        assert!(from_child_agy(agy_hops(&t, 46, 40)));
    }

    #[test]
    fn a_sender_outside_the_pane_or_unknown_is_taken_at_its_word() {
        let t = tree();
        assert_eq!(agy_hops(&t, 91, 50), -1);
        assert!(!from_child_agy(agy_hops(&t, 91, 50)));
        assert_eq!(agy_hops(&t, 12345, 50), -1);
        assert!(!from_child_agy(-1));
        assert!(!from_child_agy(0));
        assert_eq!(agy_hops(&t, 0, 50), -1);
    }

    #[test]
    fn a_parent_cycle_gives_up_after_twenty_four_hops() {
        let t: HashMap<u32, (u32, String)> = [(5, (6, "agy.exe".to_string())), (6, (5, "agy.exe".to_string()))]
            .into_iter()
            .collect();
        assert_eq!(agy_hops(&t, 5, 99), -1);
    }

    #[test]
    fn the_hook_command_uses_forward_slashes() {
        assert_eq!(
            hook_command(r"C:\Program Files\SessionDeck\SessionDeck.exe", 4711, "tok"),
            "C:/Program Files/SessionDeck/SessionDeck.exe --hook 4711 tok"
        );
    }

    #[test]
    fn codex_gets_one_override_per_event_with_short_timeouts_on_the_way_out() {
        let args = codex_args("C:/sd/SessionDeck.exe --hook 4711 tok");
        let expected = String::from("--dangerously-bypass-hook-trust")
            + " -c 'hooks.SessionStart=[{hooks=[{type=\"command\",command=\"C:/sd/SessionDeck.exe --hook 4711 tok\",timeout=10}]}]'"
            + " -c 'hooks.UserPromptSubmit=[{hooks=[{type=\"command\",command=\"C:/sd/SessionDeck.exe --hook 4711 tok\",timeout=10}]}]'"
            + " -c 'hooks.PermissionRequest=[{hooks=[{type=\"command\",command=\"C:/sd/SessionDeck.exe --hook 4711 tok\",timeout=10}]}]'"
            + " -c 'hooks.Stop=[{hooks=[{type=\"command\",command=\"C:/sd/SessionDeck.exe --hook 4711 tok\",timeout=10}]}]'"
            + " -c 'hooks.Interrupt=[{hooks=[{type=\"command\",command=\"C:/sd/SessionDeck.exe --hook 4711 tok\",timeout=3}]}]'"
            + " -c 'hooks.SessionEnd=[{hooks=[{type=\"command\",command=\"C:/sd/SessionDeck.exe --hook 4711 tok\",timeout=3}]}]'";
        assert_eq!(args, expected);
    }

    #[test]
    fn claude_settings_register_every_event_as_an_async_hook_with_the_exe_quoted() {
        let json = claude_settings_json("C:/Program Files/sd/SessionDeck.exe --hook 4711 tok");
        let doc = j(&json);
        let hooks = doc["hooks"].as_object().unwrap();
        assert_eq!(hooks.keys().map(String::as_str).collect::<Vec<_>>(), CLAUDE_EVENTS);
        for ev in CLAUDE_EVENTS {
            let handler = &hooks[ev][0]["hooks"][0];
            assert_eq!(handler["type"], "command");
            assert_eq!(handler["command"], "'C:/Program Files/sd/SessionDeck.exe' --hook 4711 tok");
            assert_eq!(handler["async"], true);
            assert_eq!(handler["timeout"], 10);
        }
        let quoted = j(&claude_settings_json("C:/sd/SessionDeck.exe --hook 1 t"));
        assert_eq!(quoted["hooks"]["Stop"][0]["hooks"][0]["command"], "'C:/sd/SessionDeck.exe' --hook 1 t");
        let bare = j(&claude_settings_json("sd.exe"));
        assert_eq!(bare["hooks"]["Stop"][0]["hooks"][0]["command"], "'sd.exe'");
    }

    #[test]
    fn the_placeholders_match_the_launch_templates() {
        assert_eq!(COMMAND_PLACEHOLDER, "{SD_HOOK_CMD}");
        assert_eq!(CLAUDE_SETTINGS_PLACEHOLDER, "{SD_CLAUDE_SETTINGS}");
        assert_eq!(AGY_HOOKS_DIR_PLACEHOLDER, "{SD_AGY_HOOKS_DIR}");
    }
}
