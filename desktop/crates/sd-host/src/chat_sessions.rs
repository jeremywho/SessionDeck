//! The conversations a chat session can switch to, ported from `Host/ChatSessions.cs`.
//!
//! The CLI's own `/resume` is a picker drawn in a terminal and is refused on pipes, so the host lists
//! the transcripts beside its own and starts the CLI again on the one picked. Every conversation in
//! the folder is listed, whichever kind of session wrote it.

use std::collections::HashSet;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;

pub use crate::chat_frames::{
    SESSION_PLACEHOLDER, SessionEntry as Entry, commands_frame, is_session_id, list_frame, no_commands_frame,
    not_renamed_frame, one_line, refused_frame, renamed_frame,
};
use crate::chat_stream::{contains, is_true, parse_json, text};

const HEAD_BYTES: u64 = 256 * 1024;
const TAIL_BYTES: u64 = 128 * 1024;

/// The transcript of `id` in `project_dir`, or `None` when the id is not one or there is no such file there.
pub fn transcript_of(project_dir: &Path, id: &str) -> Option<PathBuf> {
    if project_dir.as_os_str().is_empty() || !is_session_id(id) {
        return None;
    }
    let path = project_dir.join(format!("{id}.jsonl"));
    path.is_file().then_some(path)
}

/// The command that starts the CLI on `session`: the spawner's resume form, with the chat's model last, where it wins.
pub fn command(template: &str, session: &str, model: &str) -> String {
    let resumed = template.replace(SESSION_PLACEHOLDER, session);
    let model = model.trim();
    if model.is_empty() { resumed } else { format!("{resumed} --model \"{model}\"") }
}

/// Conversations in the folder, newest first, without the one open here. A transcript nobody spoke in is left out.
/// `live` is matched without regard to case, as [`live_elsewhere`] fills it.
pub fn list(project_dir: &Path, current: &str, live: &HashSet<String>, max: usize) -> Vec<Entry> {
    let mut entries = Vec::new();
    if project_dir.as_os_str().is_empty() {
        return entries;
    }
    let Ok(dir) = std::fs::read_dir(project_dir) else {
        return entries;
    };
    let mut files: Vec<(String, PathBuf, SystemTime)> = dir
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .filter_map(|e| {
            let path = e.path();
            if !path.extension().is_some_and(|x| x.eq_ignore_ascii_case("jsonl")) {
                return None;
            }
            let id = path.file_stem()?.to_str()?.to_string();
            if !is_session_id(&id) {
                return None;
            }
            let written = e.metadata().and_then(|m| m.modified()).unwrap_or(UNIX_EPOCH);
            Some((id, path, written))
        })
        .collect();
    files.sort_by_key(|f| std::cmp::Reverse(f.2));
    for (id, path, written) in files {
        if id.eq_ignore_ascii_case(current) {
            continue;
        }
        let Some(title) = title(&path) else {
            continue;
        };
        let at = written.duration_since(UNIX_EPOCH).map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX));
        let is_live = live.contains(&id.to_lowercase());
        entries.push(Entry { id, title, at, live: is_live });
        if entries.len() >= max {
            break;
        }
    }
    entries
}

/// What to call a conversation: the name it was given, else the name the CLI gave it, else what was
/// first said in it ("" when that cannot be read). `None` when nothing was said. Only the two ends
/// of the file are read: a transcript can be hundreds of megabytes.
pub fn title(path: &Path) -> Option<String> {
    let (head, tail) = read_ends(path).ok()?;

    let mut named = String::new();
    let mut generated = String::new();
    for line in lines_of(tail.as_ref().unwrap_or(&head)) {
        if !contains(line, br#""custom-title""#) && !contains(line, br#""ai-title""#) {
            continue;
        }
        let Some(root) = parse_json(line) else {
            continue;
        };
        let custom = text(&root, "customTitle");
        let ai = text(&root, "aiTitle");
        if !custom.is_empty() {
            named = custom.to_string();
        } else if !ai.is_empty() {
            generated = ai.to_string();
        }
    }

    let user_marker = br#""type":"user""#;
    let spoken = contains(&head, user_marker);
    let first = lines_of(&head)
        .filter(|line| contains(line, user_marker))
        .filter_map(parse_json)
        .find_map(|root| said(&root));
    if first.is_none() && !spoken && named.is_empty() && generated.is_empty() {
        return None;
    }
    let chosen = if !named.is_empty() {
        named
    } else if !generated.is_empty() {
        generated
    } else {
        first.unwrap_or_default()
    };
    Some(one_line(&chosen))
}

/// The head of the file, and its tail when the file is longer than the head.
fn read_ends(path: &Path) -> std::io::Result<(Vec<u8>, Option<Vec<u8>>)> {
    let mut file = File::open(path)?;
    let length = file.metadata()?.len();
    let mut head = vec![0u8; HEAD_BYTES.min(length) as usize];
    file.read_exact(&mut head)?;
    if length <= head.len() as u64 {
        return Ok((head, None));
    }
    let tail_len = TAIL_BYTES.min(length);
    let mut tail = vec![0u8; tail_len as usize];
    file.seek(SeekFrom::Start(length - tail_len))?;
    file.read_exact(&mut tail)?;
    Ok((head, Some(tail)))
}

/// What a person typed in this line, or `None`: not a tool result, a note for the model or a subagent's exchange.
fn said(line: &Value) -> Option<String> {
    if text(line, "type") != "user" || is_true(line, "isMeta") || is_true(line, "isSidechain") {
        return None;
    }
    let content = line.get("message")?.get("content")?;
    let mut said = "";
    match content {
        Value::String(s) => said = s,
        Value::Array(blocks) => {
            for block in blocks.iter().filter(|b| b.is_object()) {
                match text(block, "type") {
                    "tool_result" => return None,
                    "text" if said.is_empty() => said = text(block, "text"),
                    _ => {}
                }
            }
        }
        _ => {}
    }
    let said = said.trim();
    (!said.is_empty() && !said.starts_with('<')).then(|| said.to_string())
}

/// Whole lines of a block cut from a file: the first and last may be fragments, which fail to parse and are skipped.
fn lines_of(block: &[u8]) -> impl Iterator<Item = &[u8]> {
    block.split(|&b| b == b'\n').filter(|line| !line.is_empty())
}

/// Conversations some other running CLI has open, from the CLI's own registry of its processes
/// (one file per process). Ids are lowercased, so the set matches without regard to case.
pub fn live_elsewhere(registry_dir: &Path, own_child_pid: u32) -> HashSet<String> {
    live_elsewhere_with(registry_dir, own_child_pid, process_alive)
}

pub fn live_elsewhere_with(registry_dir: &Path, own_child_pid: u32, alive: impl Fn(u32) -> bool) -> HashSet<String> {
    let mut live = HashSet::new();
    if registry_dir.as_os_str().is_empty() {
        return live;
    }
    let Ok(dir) = std::fs::read_dir(registry_dir) else {
        return live;
    };
    for entry in dir.flatten() {
        let path = entry.path();
        if !entry.file_type().is_ok_and(|t| t.is_file())
            || !path.extension().is_some_and(|x| x.eq_ignore_ascii_case("json"))
        {
            continue;
        }
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        let Ok(root) = serde_json::from_slice::<Value>(&bytes) else {
            continue;
        };
        let Some(pid) = root.get("pid").and_then(Value::as_i64).and_then(|p| i32::try_from(p).ok()) else {
            continue;
        };
        let session = text(&root, "sessionId");
        let Ok(pid) = u32::try_from(pid) else {
            continue;
        };
        if !session.is_empty() && pid != own_child_pid && alive(pid) {
            live.insert(session.to_lowercase());
        }
    }
    live
}

#[cfg(windows)]
fn process_alive(pid: u32) -> bool {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
    const STILL_ACTIVE: u32 = 259;
    // SAFETY: the handle is opened, queried, and closed here and never escapes this function.
    unsafe {
        let Ok(handle) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return false;
        };
        let mut code = 0u32;
        let ok = GetExitCodeProcess(handle, &mut code).is_ok();
        let _ = CloseHandle(handle);
        ok && code == STILL_ACTIVE
    }
}

#[cfg(not(windows))]
fn process_alive(pid: u32) -> bool {
    Path::new(&format!("/proc/{pid}")).exists()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{DateTime, Duration, TimeZone, Utc};
    use serde_json::json;

    const A: &str = "11111111-1111-4111-8111-111111111111";
    const B: &str = "22222222-2222-4222-8222-222222222222";
    const C: &str = "33333333-3333-4333-8333-333333333333";
    const D: &str = "44444444-4444-4444-8444-444444444444";
    const E: &str = "55555555-5555-4555-8555-555555555555";

    fn user(text: &str) -> String {
        json!({ "type": "user", "message": { "role": "user", "content": text } }).to_string()
    }

    fn reply(text: &str) -> String {
        json!({ "type": "assistant", "message": { "role": "assistant", "content": [{ "type": "text", "text": text }] } }).to_string()
    }

    fn t0() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 11, 12, 12, 0, 0).unwrap()
    }

    fn write(dir: &Path, name: &str, written: DateTime<Utc>, lines: &[String]) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, lines.join("\n") + "\n").unwrap();
        let file = File::options().write(true).open(&path).unwrap();
        file.set_modified(SystemTime::from(written)).unwrap();
        path
    }

    fn s(text: &str) -> String {
        text.to_string()
    }

    #[test]
    fn only_an_id_as_the_cli_writes_one_is_a_session_id() {
        for (id, valid) in [
            ("11111111-1111-4111-8111-111111111111", true),
            ("11111111-1111-4111-8111-11111111111", false),
            ("{11111111-1111-4111-8111-111111111111}", false),
            ("11111111111141118111111111111111", false),
            ("..\\..\\somewhere\\else-1111-4111-8111", false),
            ("11111111-1111-4111-8111-111111111111\" --dangerously", false),
            ("", false),
        ] {
            assert_eq!(valid, is_session_id(id), "{id}");
        }
    }

    #[test]
    fn a_transcript_is_found_only_by_a_session_id_and_only_in_the_folder() {
        let dir = tempfile::tempdir().unwrap();
        let path = write(dir.path(), &format!("{A}.jsonl"), t0(), &[user("hello")]);
        write(dir.path(), "notes.jsonl", t0(), &[user("not a session")]);
        assert_eq!(Some(path), transcript_of(dir.path(), A));
        assert_eq!(None, transcript_of(dir.path(), B));
        assert_eq!(None, transcript_of(dir.path(), "notes"));
        let escape = format!("..\\{}\\{A}", dir.path().file_name().unwrap().to_string_lossy());
        assert_eq!(None, transcript_of(dir.path(), &escape));
        assert_eq!(None, transcript_of(Path::new(""), A));
    }

    #[test]
    fn the_command_is_the_spawners_resume_form_with_the_id_in_place_and_the_chats_model_last() {
        let template = format!("\"C:\\Tools\\claude.exe\" -p --resume {SESSION_PLACEHOLDER} --dangerously-skip-permissions --model opus");
        assert_eq!(
            format!("\"C:\\Tools\\claude.exe\" -p --resume {B} --dangerously-skip-permissions --model opus --model \"claude-haiku-5-5\""),
            command(&template, B, "claude-haiku-5-5")
        );
        assert_eq!(
            format!("\"C:\\Tools\\claude.exe\" -p --resume {B} --dangerously-skip-permissions --model opus"),
            command(&template, B, "")
        );
        assert_eq!(
            format!("\"C:\\Tools\\claude.exe\" -p --resume {B} --dangerously-skip-permissions --model opus"),
            command(&template, B, "   ")
        );
        assert!(command(&template, B, " m ").ends_with(" --model \"m\""));
    }

    #[test]
    fn conversations_are_listed_newest_first_by_the_name_they_have_without_the_one_open_here() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        write(d, &format!("{A}.jsonl"), t0() + Duration::minutes(5), &[user("the one open here"), reply("ok")]);
        write(
            d,
            &format!("{B}.jsonl"),
            t0() + Duration::minutes(1),
            &[
                user("first words of b"),
                reply("ok"),
                s("{\"type\":\"ai-title\",\"aiTitle\":\"Made up by the CLI\"}"),
                s("{\"type\":\"custom-title\",\"customTitle\":\"Named by me\"}"),
                s("{\"type\":\"last-prompt\"}"),
            ],
        );
        write(
            d,
            &format!("{C}.jsonl"),
            t0() + Duration::minutes(3),
            &[user("first words of c"), reply("ok"), s("{\"type\":\"ai-title\",\"aiTitle\":\"Fix the   login\\n bug\"}")],
        );
        write(
            d,
            &format!("{D}.jsonl"),
            t0() + Duration::minutes(2),
            &[
                s("{\"type\":\"user\",\"isMeta\":true,\"message\":{\"role\":\"user\",\"content\":\"a note for the model\"}}"),
                s("{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"<command-name>/model</command-name>\"}}"),
                s("{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":[{\"type\":\"tool_result\",\"tool_use_id\":\"t\",\"content\":\"x\"}]}}"),
                s("{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":[{\"type\":\"text\",\"text\":\"  what a person\\n typed  \"}]}}"),
                reply("ok"),
            ],
        );
        write(
            d,
            &format!("{E}.jsonl"),
            t0() + Duration::minutes(9),
            &[
                s("{\"type\":\"queue-operation\",\"operation\":\"enqueue\",\"content\":\"/resume\"}"),
                s("{\"type\":\"system\",\"subtype\":\"local_command\"}"),
            ],
        );
        write(d, "notes.jsonl", t0() + Duration::minutes(8), &[user("not a session")]);
        std::fs::create_dir_all(d.join(C)).unwrap();
        std::fs::write(d.join(C).join("agent-1.jsonl"), user("a subagent's own transcript") + "\n").unwrap();

        let live: HashSet<String> = [D.to_string()].into_iter().collect();
        let listed = list(d, A, &live, 200);
        let got: Vec<(&str, &str, bool)> = listed.iter().map(|e| (e.id.as_str(), e.title.as_str(), e.live)).collect();
        assert_eq!(vec![(C, "Fix the login bug", false), (D, "what a person typed", true), (B, "Named by me", false)], got);
        assert_eq!((t0() + Duration::minutes(3)).timestamp_millis(), listed[0].at);
        let ids: Vec<String> = list(d, "", &HashSet::new(), 2).into_iter().map(|e| e.id).collect();
        assert_eq!(vec![A, C], ids);
        assert!(list(&d.join("nowhere"), A, &HashSet::new(), 200).is_empty());
        assert!(list(Path::new(""), A, &HashSet::new(), 200).is_empty());
        assert_eq!(3, list(d, &A.to_uppercase(), &HashSet::new(), 200).len());
    }

    #[test]
    fn a_long_transcript_is_named_from_its_two_ends_and_a_long_first_message_is_cut() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        let filler = reply(&"x".repeat(700 * 1024));
        let named = write(
            d,
            &format!("{A}.jsonl"),
            t0(),
            &[user("where it began"), filler.clone(), reply("ok"), s("{\"type\":\"ai-title\",\"aiTitle\":\"Named at the end\"}")],
        );
        assert_eq!(Some(s("Named at the end")), title(&named));
        let unnamed = write(d, &format!("{B}.jsonl"), t0(), &[user("where it began"), filler, reply("ok")]);
        assert_eq!(Some(s("where it began")), title(&unnamed));
        let wordy = write(d, &format!("{C}.jsonl"), t0(), &[user(&"w".repeat(500))]);
        assert_eq!(Some("w".repeat(140) + "…"), title(&wordy));
        let image = write(d, &format!("{D}.jsonl"), t0(), &[user(&"i".repeat(400 * 1024))]);
        assert_eq!(Some(String::new()), title(&image));
        assert_eq!(None, title(&write(d, &format!("{E}.jsonl"), t0(), &[s("{\"type\":\"system\",\"subtype\":\"local_command\"}")])));
        assert_eq!(None, title(&d.join("nowhere.jsonl")));
        let cut = write(d, "66666666-6666-4666-8666-666666666666.jsonl", t0(), &[s(r#"{"type":"user","message":{"role":"user","content":"cut \ud83d"}}"#)]);
        assert_eq!(Some(s("cut \u{fffd}")), title(&cut));
    }

    #[test]
    fn a_conversation_another_running_cli_has_open_is_marked_and_this_chats_own_cli_does_not_count() {
        let dir = tempfile::tempdir().unwrap();
        let registry = dir.path().join("sessions");
        std::fs::create_dir_all(&registry).unwrap();
        let entry = |pid: u32, session: &str| json!({ "pid": pid, "sessionId": session }).to_string();
        std::fs::write(registry.join("100.json"), entry(100, A)).unwrap();
        std::fs::write(registry.join("200.json"), entry(200, B)).unwrap();
        std::fs::write(registry.join("300.json"), entry(300, C)).unwrap();
        std::fs::write(registry.join("400.json"), "{ not json").unwrap();
        std::fs::write(registry.join("500.json"), json!({ "sessionId": D }).to_string()).unwrap();
        std::fs::write(registry.join("700.json"), json!({ "pid": 700, "sessionId": "ABCDEF00-1111-4111-8111-111111111111" }).to_string()).unwrap();
        let live = live_elsewhere_with(&registry, 100, |pid| pid != 300);
        let expected: HashSet<String> = [B.to_string(), "abcdef00-1111-4111-8111-111111111111".to_string()].into_iter().collect();
        assert_eq!(expected, live);
        assert!(live_elsewhere_with(&dir.path().join("nowhere"), 1, |_| true).is_empty());

        std::fs::remove_file(registry.join("700.json")).unwrap();
        std::fs::write(registry.join("600.json"), entry(std::process::id(), E)).unwrap();
        std::fs::write(registry.join("200.json"), entry(0x7FFF_FFF0, B)).unwrap();
        std::fs::remove_file(registry.join("300.json")).unwrap();
        let expected: HashSet<String> = [E.to_string()].into_iter().collect();
        assert_eq!(expected, live_elsewhere(&registry, 100));
    }

    #[test]
    fn the_list_and_a_refusal_are_frames_a_viewer_can_match_to_what_it_asked() {
        let listed: Value = serde_json::from_slice(&list_frame(
            "q7",
            A,
            &[Entry { id: B.to_string(), title: s("Named \"by\" me"), at: 1234, live: true }],
        ))
        .unwrap();
        assert_eq!(("sessions", "q7", A), (
            listed["type"].as_str().unwrap(),
            listed["request"].as_str().unwrap(),
            listed["current"].as_str().unwrap()
        ));
        let only = &listed["sessions"][0];
        assert_eq!((B, "Named \"by\" me", 1234, true), (
            only["id"].as_str().unwrap(),
            only["title"].as_str().unwrap(),
            only["at"].as_i64().unwrap(),
            only["live"].as_bool().unwrap()
        ));
        let refused: Value = serde_json::from_slice(&refused_frame("q8", "Stop the current turn first.")).unwrap();
        assert_eq!(("resumed", "q8", false, "Stop the current turn first."), (
            refused["type"].as_str().unwrap(),
            refused["request"].as_str().unwrap(),
            refused["ok"].as_bool().unwrap(),
            refused["error"].as_str().unwrap()
        ));
    }
}
