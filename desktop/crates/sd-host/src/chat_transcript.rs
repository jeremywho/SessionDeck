//! The CLI's own transcript read as conversation, newest first, ported from `Host/ChatTranscript.cs`.
//!
//! A transcript grows for as long as the session lives and can be very large, so it is read from the
//! end in pieces and never whole.

use std::collections::HashSet;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use serde_json::{Map, Value};

pub use crate::chat_frames::HistoryPage as Page;
use crate::chat_stream::{is_true, lenient, parse_json, without_image_data};

const CHUNK: usize = 256 * 1024;

/// The conversation lines that end before byte `before`, as many as fit in `max_bytes` and
/// `max_lines` and never fewer than one when one is there. Lines are oldest first, each carrying
/// `at`, its place in the file; `next` is where to ask before for the page ahead, or -1.
pub fn before(path: &Path, before: i64, max_bytes: usize, max_lines: usize) -> Page {
    if path.as_os_str().is_empty() {
        return Page::empty();
    }
    let Ok(mut file) = File::open(path) else {
        return Page::empty();
    };
    read_before(&mut file, before, max_bytes, max_lines).unwrap_or_else(|_| Page::empty())
}

fn read_before(file: &mut File, before: i64, max_bytes: usize, max_lines: usize) -> std::io::Result<Page> {
    let length = file_length(file)?;
    let end = before.min(length);
    let mut newest_first: Vec<Vec<u8>> = Vec::new();
    let mut used = 0usize;
    let mut next = -1i64;
    let mut tail: Vec<u8> = Vec::new();
    let mut position = end;
    while position > 0 {
        let from = (position - CHUNK as i64).max(0);
        let read = (position - from) as usize;
        let mut block = vec![0u8; read + tail.len()];
        file.seek(SeekFrom::Start(from as u64))?;
        file.read_exact(&mut block[..read])?;
        block[read..].copy_from_slice(&tail);
        position = from;

        let mut stop = block.len();
        if from + block.len() as i64 == end && end == length && stop > 0 && block[stop - 1] != b'\n' {
            match last_newline(&block[..stop]) {
                None => {
                    tail = block;
                    continue;
                }
                Some(cut) => stop = cut + 1,
            }
        }
        while stop > 0 {
            let line_end = if block[stop - 1] == b'\n' { stop - 1 } else { stop };
            let start = if line_end == 0 { 0 } else { last_newline(&block[..line_end]).map_or(0, |nl| nl + 1) };
            if start == 0 && from > 0 {
                break;
            }
            let at = from + start as i64;
            if let Some(kept) = line(&block[start..line_end], at) {
                if !newest_first.is_empty()
                    && (used.saturating_add(kept.len() + 1) > max_bytes || newest_first.len() >= max_lines)
                {
                    newest_first.reverse();
                    return Ok(Page { lines: newest_first, next });
                }
                used = used.saturating_add(kept.len() + 1);
                newest_first.push(kept);
                next = at;
            }
            stop = start;
        }
        block.truncate(stop);
        tail = block;
    }
    newest_first.reverse();
    Ok(Page { lines: newest_first, next: -1 })
}

/// Where the line with this uuid starts, or -1. A viewer whose oldest message came live knows its uuid and not its place.
pub fn find(path: &Path, uuid: &str) -> i64 {
    if path.as_os_str().is_empty()
        || uuid.is_empty()
        || uuid.len() > 64
        || !uuid.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
    {
        return -1;
    }
    let Ok(mut file) = File::open(path) else {
        return -1;
    };
    find_in(&mut file, uuid).unwrap_or(-1)
}

fn find_in(file: &mut File, uuid: &str) -> std::io::Result<i64> {
    let needle = format!("\"uuid\":\"{uuid}\"").into_bytes();
    let mut position = file_length(file)?;
    let mut overlap: Vec<u8> = Vec::new();
    while position > 0 {
        let from = (position - CHUNK as i64).max(0);
        let read = (position - from) as usize;
        let mut block = vec![0u8; read + overlap.len()];
        file.seek(SeekFrom::Start(from as u64))?;
        file.read_exact(&mut block[..read])?;
        block[read..].copy_from_slice(&overlap);
        let mut limit = block.len();
        while let Some(hit) = last_index_of(&block[..limit], &needle) {
            let start = line_start(file, from + hit as i64)?;
            if is_line_of(file, start, uuid)? {
                return Ok(start);
            }
            limit = hit;
        }
        overlap = block[..(needle.len() - 1).min(block.len())].to_vec();
        position = from;
    }
    Ok(-1)
}

/// Whether the line that starts at `at` is the message with this uuid: a place in one file means nothing in another.
pub fn holds(path: &Path, at: i64, uuid: &str) -> bool {
    if path.as_os_str().is_empty() || uuid.is_empty() || at < 0 {
        return false;
    }
    let Ok(mut file) = File::open(path) else {
        return false;
    };
    holds_in(&mut file, at, uuid).unwrap_or(false)
}

fn holds_in(file: &mut File, at: i64, uuid: &str) -> std::io::Result<bool> {
    if at >= file_length(file)? {
        return Ok(false);
    }
    if at > 0 {
        file.seek(SeekFrom::Start((at - 1) as u64))?;
        let mut byte = [0u8; 1];
        file.read_exact(&mut byte)?;
        if byte[0] != b'\n' {
            return Ok(false);
        }
    }
    is_line_of(file, at, uuid)
}

/// The page before the message a viewer names as its oldest: by place and uuid, by uuid alone, or
/// by place alone. A place counts only in the file where that message is at it; failing that the
/// message is looked for by its uuid in each file in turn.
pub fn before_message(paths: &[&Path], before: i64, uuid: &str, max_bytes: usize, max_lines: usize) -> Page {
    let mut seen = HashSet::new();
    let files: Vec<&Path> = paths
        .iter()
        .copied()
        .filter(|p| !p.as_os_str().is_empty())
        .filter(|p| seen.insert(p.to_string_lossy().to_lowercase()))
        .collect();
    let Some(first) = files.first() else {
        return Page::empty();
    };
    if uuid.is_empty() {
        return self::before(first, if before < 0 { i64::MAX } else { before }, max_bytes, max_lines);
    }
    if before >= 0
        && let Some(file) = files.iter().find(|f| holds(f, before, uuid))
    {
        return self::before(file, before, max_bytes, max_lines);
    }
    for file in &files {
        let at = find(file, uuid);
        if at >= 0 {
            return self::before(file, at, max_bytes, max_lines);
        }
    }
    Page::empty()
}

fn line_start(file: &mut File, within: i64) -> std::io::Result<i64> {
    let mut buf = [0u8; 4096];
    let mut position = within;
    while position > 0 {
        let from = (position - buf.len() as i64).max(0);
        let n = (position - from) as usize;
        file.seek(SeekFrom::Start(from as u64))?;
        file.read_exact(&mut buf[..n])?;
        if let Some(nl) = last_newline(&buf[..n]) {
            return Ok(from + nl as i64 + 1);
        }
        position = from;
    }
    Ok(0)
}

/// The uuid can also sit inside another line (a message quoting one): only the line whose own uuid it is counts.
fn is_line_of(file: &mut File, start: i64, uuid: &str) -> std::io::Result<bool> {
    file.seek(SeekFrom::Start(start as u64))?;
    let mut line_bytes = Vec::new();
    let mut buf = vec![0u8; 65536];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        match buf[..n].iter().position(|&b| b == b'\n') {
            Some(nl) => {
                line_bytes.extend_from_slice(&buf[..nl]);
                break;
            }
            None => line_bytes.extend_from_slice(&buf[..n]),
        }
    }
    let Some(root) = parse_json(&line_bytes) else {
        return Ok(false);
    };
    Ok(root.get("uuid").and_then(Value::as_str).is_some_and(|own| equals_ignore_case(own, uuid)))
}

/// One transcript line in the shape the live stream uses, or `None` when it is not part of the
/// conversation a person sees: bookkeeping, a subagent's own exchange, text meant for the model.
pub(crate) fn line(transcript_line: &[u8], at: i64) -> Option<Vec<u8>> {
    let mut end = transcript_line.len();
    while end > 0 && matches!(transcript_line[end - 1], b'\r' | b' ') {
        end -= 1;
    }
    let trimmed = &transcript_line[..end];
    if trimmed.len() < 2 {
        return None;
    }
    let root = lenient(trimmed, |b| serde_json::Deserializer::from_slice(b).into_iter::<Value>().next()?.ok())?;
    let kind = root.get("type").and_then(Value::as_str)?;
    if kind != "user" && kind != "assistant" {
        return None;
    }
    if is_true(&root, "isSidechain") || is_true(&root, "isMeta") {
        return None;
    }
    let message = root.get("message").filter(|m| m.is_object())?;
    let mut out = Map::new();
    out.insert("type".into(), kind.into());
    out.insert("history".into(), true.into());
    if at >= 0 {
        out.insert("at".into(), at.into());
    }
    if let Some(uuid) = root.get("uuid").and_then(Value::as_str).filter(|u| !u.is_empty()) {
        out.insert("uuid".into(), uuid.into());
    }
    if is_true(&root, "isCompactSummary") {
        out.insert("compactSummary".into(), true.into());
    }
    if let Some(when) = root.get("timestamp").and_then(Value::as_str).filter(|t| !t.is_empty()) {
        out.insert("timestamp".into(), when.into());
    }
    out.insert("message".into(), message.clone());
    let bytes = serde_json::to_vec(&Value::Object(out)).ok()?;
    Some(without_image_data(&bytes))
}

fn file_length(file: &File) -> std::io::Result<i64> {
    Ok(i64::try_from(file.metadata()?.len()).unwrap_or(i64::MAX))
}

fn last_newline(block: &[u8]) -> Option<usize> {
    block.iter().rposition(|&b| b == b'\n')
}

fn last_index_of(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    (0..=haystack.len() - needle.len()).rev().find(|&i| &haystack[i..i + needle.len()] == needle)
}

fn equals_ignore_case(a: &str, b: &str) -> bool {
    a.chars().flat_map(char::to_uppercase).eq(b.chars().flat_map(char::to_uppercase))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn json(line: &[u8]) -> Value {
        serde_json::from_slice(line).unwrap()
    }

    fn said(line: &[u8]) -> String {
        json(line)["message"]["content"].as_str().unwrap().to_string()
    }

    fn user(i: i32, pad: &str) -> String {
        format!(
            "{{\"type\":\"user\",\"uuid\":\"msg-{i}\",\"parentUuid\":\"msg-{}\",\"message\":{{\"role\":\"user\",\"content\":\"message {i}{pad}\"}}}}",
            i - 1
        )
    }

    fn write(dir: &Path, name: &str, lines: &[String], newline: &str, end_newline: bool) -> PathBuf {
        let path = dir.join(name);
        let mut body = lines.join(newline);
        if end_newline {
            body.push_str(newline);
        }
        std::fs::write(&path, body).unwrap();
        path
    }

    fn saids(page: &Page) -> Vec<String> {
        page.lines.iter().map(|l| said(l)).collect()
    }

    #[test]
    fn paging_back_from_the_end_visits_every_message_once_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let mut lines = Vec::new();
        for i in 1..=120 {
            lines.push(user(i, ""));
            if i % 7 == 0 {
                lines.push("{\"type\":\"queue-operation\",\"operation\":\"enqueue\"}".to_string());
            }
            if i % 11 == 0 {
                lines.push(format!(
                    "{{\"type\":\"assistant\",\"uuid\":\"side-{i}\",\"isSidechain\":true,\"message\":{{\"role\":\"assistant\",\"content\":[]}}}}"
                ));
            }
        }
        let path = write(dir.path(), "t.jsonl", &lines, "\n", true);

        let mut seen: Vec<String> = Vec::new();
        let mut at_before = i64::MAX;
        let mut pages = 0;
        loop {
            let page = before(&path, at_before, 4096, 25);
            pages += 1;
            assert!((1..=25).contains(&page.lines.len()));
            assert!(page.lines.iter().map(|l| l.len() + 1).sum::<usize>() <= 4096);
            let places: Vec<i64> = page.lines.iter().map(|l| json(l)["at"].as_i64().unwrap()).collect();
            let mut sorted = places.clone();
            sorted.sort_unstable();
            assert_eq!(sorted, places);
            let mut older = saids(&page);
            older.append(&mut seen);
            seen = older;
            if page.next < 0 {
                break;
            }
            assert_eq!(places[0], page.next);
            at_before = page.next;
            assert!(pages < 100, "paging does not end");
        }
        let expected: Vec<String> = (1..=120).map(|i| format!("message {i}")).collect();
        assert_eq!(expected, seen);
        assert!(pages > 4);

        let bytes = std::fs::read(&path).unwrap();
        for l in before(&path, i64::MAX, 1 << 20, 3).lines {
            let at = json(&l)["at"].as_i64().unwrap() as usize;
            let prefix = format!("{{\"type\":\"user\",\"uuid\":\"{}\"", json(&l)["uuid"].as_str().unwrap());
            assert!(bytes[at..].starts_with(prefix.as_bytes()));
        }
    }

    #[test]
    fn lines_longer_than_a_read_and_windows_line_endings_are_read_whole() {
        let dir = tempfile::tempdir().unwrap();
        let big = "x".repeat(700 * 1024);
        let path = write(dir.path(), "big.jsonl", &[user(1, ""), user(2, &big), user(3, ""), user(4, " é ü 日本")], "\r\n", true);

        let all = before(&path, i64::MAX, 8 << 20, 100);
        assert_eq!(
            vec!["message 1".to_string(), format!("message 2{big}"), "message 3".to_string(), "message 4 é ü 日本".to_string()],
            saids(&all)
        );
        assert_eq!(-1, all.next);

        let newest = before(&path, i64::MAX, 1000, 100);
        assert_eq!(vec!["message 3", "message 4 é ü 日本"], saids(&newest));
        let middle = before(&path, newest.next, 1000, 100);
        assert_eq!(vec![format!("message 2{big}")], saids(&middle));
        let oldest = before(&path, middle.next, 1000, 100);
        assert_eq!(vec!["message 1"], saids(&oldest));
        assert_eq!(-1, oldest.next);
    }

    #[test]
    fn a_line_still_being_written_is_left_for_later_and_a_missing_or_empty_file_is_no_conversation() {
        let dir = tempfile::tempdir().unwrap();
        let half = "{\"type\":\"user\",\"uuid\":\"msg-3\",\"message\":{\"role\":\"user\",\"content\":\"half wri".to_string();
        let path = write(dir.path(), "live.jsonl", &[user(1, ""), user(2, ""), half], "\n", false);
        assert_eq!(vec!["message 1", "message 2"], saids(&before(&path, i64::MAX, 1 << 20, 100)));

        assert!(before(&dir.path().join("nowhere.jsonl"), i64::MAX, 1 << 20, 100).lines.is_empty());
        assert!(before(Path::new(""), i64::MAX, 1 << 20, 100).lines.is_empty());
        assert!(before(&write(dir.path(), "empty.jsonl", &[], "\n", false), i64::MAX, 1 << 20, 100).lines.is_empty());
        assert!(before(&path, 0, 1 << 20, 100).lines.is_empty());
        assert!(before(&path, -5, 1 << 20, 100).lines.is_empty());
        assert_eq!(2, before(&path, 1i64 << 40, 1 << 20, 100).lines.len());

        let single = write(dir.path(), "single.jsonl", &["{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"half".to_string()], "\n", false);
        assert!(before(&single, i64::MAX, 1 << 20, 100).lines.is_empty());
    }

    #[test]
    fn a_message_is_found_by_its_own_uuid_wherever_it_sits_and_not_by_a_mention_of_it() {
        let dir = tempfile::tempdir().unwrap();
        let filler = "f".repeat(9000);
        let mut lines: Vec<String> = (1..=90).map(|i| user(i, &filler)).collect();
        lines.push(
            "{\"type\":\"user\",\"uuid\":\"msg-91\",\"parentUuid\":\"msg-40\",\"message\":{\"role\":\"user\",\"content\":\"see \\\"uuid\\\":\\\"msg-40\\\" above\"}}"
                .to_string(),
        );
        lines.push("{\"type\":\"attachment\",\"uuid\":\"att-1\",\"quoted\":{\"uuid\":\"msg-40\"}}".to_string());
        let path = write(dir.path(), "find.jsonl", &lines, "\n", true);
        let bytes = std::fs::read(&path).unwrap();

        for i in [1, 2, 28, 40, 57, 90] {
            let at = find(&path, &format!("msg-{i}"));
            assert!(at >= 0, "msg-{i}");
            let at = at as usize;
            assert!(bytes[at..].starts_with(format!("{{\"type\":\"user\",\"uuid\":\"msg-{i}\"").as_bytes()));
            if i > 1 {
                assert_eq!(b'\n', bytes[at - 1]);
            }
        }
        let before40 = before(&path, find(&path, "msg-40"), 1 << 20, 2);
        assert_eq!(vec![format!("message 38{filler}"), format!("message 39{filler}")], saids(&before40));

        assert_eq!(-1, find(&path, "msg-999"));
        assert_eq!(-1, find(&path, ""));
        assert_eq!(-1, find(&path, "msg-4\"} not a uuid"));
        assert_eq!(-1, find(&dir.path().join("nowhere.jsonl"), "msg-1"));
    }

    #[test]
    fn a_place_counts_only_in_the_file_where_that_message_is_at_it() {
        let dir = tempfile::tempdir().unwrap();
        let first = write(dir.path(), "first.jsonl", &(1..=6).map(|i| user(i, "")).collect::<Vec<_>>(), "\n", true);
        let second = write(dir.path(), "second.jsonl", &(101..=106).map(|i| user(i, "")).collect::<Vec<_>>(), "\n", true);
        let at4 = find(&first, "msg-4");
        assert!(holds(&first, at4, "msg-4"));
        assert!(holds(&first, at4, "MSG-4"));
        assert!(!holds(&second, at4, "msg-4"));
        assert!(!holds(&first, at4 + 1, "msg-4"));
        assert!(!holds(&first, at4, "msg-5"));
        assert!(!holds(&first, 1i64 << 40, "msg-4"));
        assert!(!holds(&dir.path().join("nowhere.jsonl"), at4, "msg-4"));

        let files = [second.as_path(), first.as_path()];
        assert_eq!(vec!["message 1", "message 2", "message 3"], saids(&before_message(&files, at4, "msg-4", 1 << 20, 100)));
        assert_eq!(vec!["message 101", "message 102"], saids(&before_message(&files, at4 + 7, "msg-103", 1 << 20, 100)));
        assert_eq!(vec!["message 1"], saids(&before_message(&files, -1, "msg-2", 1 << 20, 100)));
        assert!(before_message(&files, at4, "msg-999", 1 << 20, 100).lines.is_empty());
        assert_eq!(3, before_message(&[Path::new(""), first.as_path(), second.as_path()], at4, "", 1 << 20, 100).lines.len());
        assert!(before_message(&[Path::new("")], at4, "", 1 << 20, 100).lines.is_empty());
        assert_eq!(6, before_message(&[first.as_path()], -1, "", 1 << 20, 100).lines.len());
    }

    #[test]
    fn the_scrollback_is_spared_what_no_viewer_reads() {
        let whole = "w".repeat(60_000);
        let edit = format!(
            "{{\"type\":\"user\",\"message\":{{\"role\":\"user\",\"content\":[{{\"type\":\"tool_result\",\"tool_use_id\":\"t1\",\"content\":\"The file was updated.\"}}]}},\"parent_tool_use_id\":null,\"tool_use_result\":{{\"originalFile\":\"{whole}\"}},\"tool_result_meta\":[{{\"id\":\"t1\"}}],\"uuid\":\"u1\"}}"
        );
        let kept_bytes = crate::chat_stream::for_ring(edit.as_bytes());
        let kept = json(&kept_bytes);
        assert!(kept.get("tool_use_result").is_none());
        assert!(kept.get("tool_result_meta").is_none());
        assert_eq!("The file was updated.", kept["message"]["content"][0]["content"]);
        assert_eq!("u1", kept["uuid"]);
        assert!(kept_bytes.len() < 400);
        let keys: Vec<&String> = kept.as_object().unwrap().keys().collect();
        assert_eq!(vec!["type", "message", "parent_tool_use_id", "uuid"], keys);

        let read = "r".repeat(8000);
        let result = format!(
            "{{\"type\":\"user\",\"message\":{{\"role\":\"user\",\"content\":[{{\"type\":\"tool_result\",\"tool_use_id\":\"t2\",\"content\":\"{read}\"}}]}},\"parent_tool_use_id\":PARENT}}"
        );
        let sub = json(&crate::chat_stream::for_ring(result.replace("PARENT", "\"toolu_agent\"").as_bytes()));
        let cut = sub["message"]["content"][0]["content"].as_str().unwrap();
        assert_eq!(1501, cut.chars().count());
        assert!(cut.ends_with('…'));
        let main = result.replace("PARENT", "null");
        assert_eq!(main.as_bytes(), crate::chat_stream::for_ring(main.as_bytes()).as_slice());

        let blocks = json(&crate::chat_stream::for_ring(
            format!("{{\"type\":\"user\",\"message\":{{\"role\":\"user\",\"content\":[{{\"type\":\"tool_result\",\"tool_use_id\":\"t3\",\"content\":[{{\"type\":\"text\",\"text\":\"{read}\"}}]}}]}},\"parent_tool_use_id\":\"toolu_agent\"}}").as_bytes(),
        ));
        assert_eq!(1501, blocks["message"]["content"][0]["content"].as_str().unwrap().chars().count());
        let wrote = json(&crate::chat_stream::for_ring(
            format!("{{\"type\":\"assistant\",\"message\":{{\"role\":\"assistant\",\"content\":[{{\"type\":\"tool_use\",\"id\":\"t4\",\"name\":\"Write\",\"input\":{{\"file_path\":\"a.txt\",\"content\":\"{read}\"}}}}]}},\"parent_tool_use_id\":\"toolu_agent\"}}").as_bytes(),
        ));
        let input = &wrote["message"]["content"][0]["input"];
        assert_eq!(("a.txt", 1501), (input["file_path"].as_str().unwrap(), input["content"].as_str().unwrap().chars().count()));

        let image = json(&crate::chat_stream::for_ring(
            format!("{{\"type\":\"user\",\"isReplay\":true,\"message\":{{\"role\":\"user\",\"content\":[{{\"type\":\"image\",\"source\":{{\"type\":\"base64\",\"media_type\":\"image/png\",\"data\":\"{}\"}}}}]}}}}", "A".repeat(5000)).as_bytes(),
        ));
        assert_eq!(5000, image["message"]["content"][0]["source"]["omitted"].as_i64().unwrap());
        let plain = br#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"about tool_use_result"}]},"parent_tool_use_id":null}"#;
        assert_eq!(plain.as_slice(), crate::chat_stream::for_ring(plain).as_slice());
        let broken = b"{\"tool_use_result\" not json";
        assert_eq!(broken.as_slice(), crate::chat_stream::for_ring(broken).as_slice());
    }

    #[test]
    fn a_message_cut_through_a_surrogate_pair_is_still_paged_and_found() {
        let dir = tempfile::tempdir().unwrap();
        let cut = r#"{"type":"user","uuid":"msg-2","message":{"role":"user","content":"cut \ud83d"}}"#.to_string();
        let path = write(dir.path(), "cut.jsonl", &[user(1, ""), cut, user(3, "")], "\n", true);
        assert_eq!(vec!["message 1", "cut \u{fffd}", "message 3"], saids(&before(&path, i64::MAX, 1 << 20, 100)));
        let at = find(&path, "msg-2");
        assert!(at > 0);
        assert!(holds(&path, at, "msg-2"));
        assert_eq!(vec!["message 1"], saids(&before(&path, at, 1 << 20, 100)));
    }

    #[test]
    fn a_transcript_line_keeps_what_a_viewer_reads_in_the_streams_shape() {
        let kept = line(
            br#"{"parentUuid":"p","type":"assistant","uuid":"a1","timestamp":"2026-01-01T00:00:00Z","isCompactSummary":true,"message":{"role":"assistant","content":[]}}   "#,
            42,
        )
        .unwrap();
        let keys: Vec<String> = json(&kept).as_object().unwrap().keys().cloned().collect();
        assert_eq!(vec!["type", "history", "at", "uuid", "compactSummary", "timestamp", "message"], keys);
        assert_eq!(42, json(&kept)["at"].as_i64().unwrap());
        assert!(line(b"{}", 0).is_none());
        assert!(line(b"x", 0).is_none());
        assert!(line(br#"{"type":"user","message":"text"}"#, 0).is_none());
        assert!(line(br#"{"type":"user","isMeta":true,"message":{}}"#, 0).is_none());
    }
}
