//! Discovers live Claude sessions from `~/.claude/sessions/<pid>.json` (and each wrapper's config
//! folder) and enriches each from the tail of its JSONL transcript (`SessionScanner.cs`).

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, RwLock};
use std::time::{Duration, Instant};

use chrono::{DateTime, TimeDelta, Utc};
use serde_json::Value;

use crate::native::{self, ProcessTable};
use crate::subagent_counter::SubagentCounter;
use crate::types::SessionInfo;

/// Claude writes each background task's output to `%TEMP%\claude\<project>\<session>\tasks\*.output`
/// and keeps appending while it runs; a file written recently means the task is alive.
pub const BACKGROUND_WINDOW: TimeDelta = TimeDelta::seconds(90);

const FALLBACK_RETRY: Duration = Duration::from_secs(30);

fn home() -> PathBuf {
    crate::paths::user_home().join(".claude")
}

/// The live-session registry folder.
pub fn sessions_directory() -> PathBuf {
    home().join("sessions")
}

fn projects_dir() -> PathBuf {
    home().join("projects")
}

/// Last known-good detail per session, and the transcript's mtime/size so an unchanged
/// transcript skips the re-read entirely.
#[derive(Clone, Debug, Default)]
pub struct Detail {
    pub model: String,
    pub effort: String,
    pub ctx: i64,
    pub out: i64,
    pub last_tool: String,
    pub title: String,
    pub api_error: bool,
    pub error_text: String,
    pub mtime: Option<std::time::SystemTime>,
    pub size: u64,
}

#[derive(Default)]
struct State {
    details: HashMap<String, Detail>,
    subagents: SubagentCounter,
}

static STATE: LazyLock<Mutex<State>> = LazyLock::new(|| Mutex::new(State::default()));
static PROCS: LazyLock<RwLock<Arc<ProcessTable>>> = LazyLock::new(|| RwLock::new(Arc::new(ProcessTable::new())));

/// Fallback-search results, misses included (retried on a cooldown): the fallback walks all of
/// `projects/`, and without this one missing transcript meant that walk on every scan.
static FALLBACK: LazyLock<Mutex<HashMap<String, (String, Instant)>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

type ConfigDirs = Arc<dyn Fn() -> Vec<String> + Send + Sync>;
static OTHER_CONFIG_DIRS: RwLock<Option<ConfigDirs>> = RwLock::new(None);

/// Test seam: config folders beside the CLI's own that sessions are recorded in. `None` restores
/// the wrappers' folders.
pub fn set_other_config_dirs(f: Option<ConfigDirs>) {
    *OTHER_CONFIG_DIRS.write().unwrap_or_else(|e| e.into_inner()) = f;
}

fn other_config_dirs() -> Vec<String> {
    match OTHER_CONFIG_DIRS.read().unwrap_or_else(|e| e.into_inner()).as_ref() {
        Some(f) => f(),
        None => crate::claude_profiles::wrapper_config_dirs(),
    }
}

/// One process snapshot per scan, shared by every session's shell count.
pub fn process_table() -> Arc<ProcessTable> {
    PROCS.read().unwrap_or_else(|e| e.into_inner()).clone()
}

fn projects_of(s: &SessionInfo) -> PathBuf {
    if s.config_dir.is_empty() { projects_dir() } else { Path::new(&s.config_dir).join("projects") }
}

/// `C:\Users\Jeremy` -> `C--Users-Jeremy`: every UTF-16 unit that is not an ASCII letter or digit
/// becomes `-`, as the CLI names its project folders.
pub fn slug(cwd: &str) -> String {
    let mut out = String::with_capacity(cwd.len());
    for c in cwd.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c);
        } else {
            for _ in 0..c.len_utf16() {
                out.push('-');
            }
        }
    }
    out
}

pub fn scan() -> Vec<SessionInfo> {
    let table = Arc::new(native::build_process_table());
    *PROCS.write().unwrap_or_else(|e| e.into_inner()) = table.clone();

    let mut roots: Vec<(PathBuf, String)> = vec![(sessions_directory(), String::new())];
    for dir in other_config_dirs() {
        roots.push((Path::new(&dir).join("sessions"), dir));
    }

    let mut list = Vec::new();
    let mut st = STATE.lock().unwrap_or_else(|e| e.into_inner());
    for (sessions, config_dir) in roots {
        let Ok(entries) = std::fs::read_dir(&sessions) else { continue };
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.extension().is_some_and(|x| x.eq_ignore_ascii_case("json")) {
                continue;
            }
            let Some(mut s) = try_read_session(&path) else { continue };
            if !is_alive(s.pid, &table) {
                continue;
            }
            s.config_dir = config_dir.clone();
            enrich(&mut st.details, &mut s);
            count_subagents(&mut st.subagents, &mut s);
            count_background_work(&mut s, &table);
            list.push(s);
        }
    }

    let now = Utc::now();
    list.sort_by_key(|s| s.idle_seconds(now));

    let live: HashSet<String> = list.iter().map(|s| s.session_id.clone()).collect();
    st.details.retain(|k, _| live.contains(k));
    FALLBACK.lock().unwrap_or_else(|e| e.into_inner()).retain(|k, _| live.contains(k));
    let dirs: HashSet<String> = list.iter().map(subagents_dir).collect();
    st.subagents.retain(&dirs);
    list
}

fn try_read_session(file: &Path) -> Option<SessionInfo> {
    let text = crate::atomic_file::read_shared_string(file).ok()?;
    let r: Value = serde_json::from_str(text.trim_start_matches('\u{feff}')).ok()?;
    let s = SessionInfo {
        pid: r.get("pid").and_then(Value::as_u64).and_then(|p| u32::try_from(p).ok()).unwrap_or(0),
        session_id: str_of(&r, "sessionId"),
        cwd: str_of(&r, "cwd"),
        name: str_of(&r, "name"),
        status: str_of(&r, "status"),
        version: str_of(&r, "version"),
        kind: str_of(&r, "kind"),
        started_at: from_unix_ms(&r, "startedAt"),
        updated_at: from_unix_ms(&r, "updatedAt"),
        status_updated_at: from_unix_ms(&r, "statusUpdatedAt"),
        ..Default::default()
    };
    (s.pid != 0 && !s.session_id.is_empty()).then_some(s)
}

/// The pid is alive and is a claude process. `starts_with`, not equality: the CLI's self-update
/// renames the running `claude.exe` to `claude.exe.old.<ts>`.
fn is_alive(pid: u32, table: &ProcessTable) -> bool {
    let name = match table.get(&pid) {
        Some((_, name)) => name.clone(),
        None => native::process_name(pid),
    };
    name.to_lowercase().starts_with("claude") && native::is_process_alive(pid)
}

fn file_stamp(path: &str) -> Option<(std::time::SystemTime, u64)> {
    if path.is_empty() {
        return None;
    }
    let meta = std::fs::metadata(path).ok()?;
    meta.is_file().then_some(())?;
    Some((meta.modified().ok()?, meta.len()))
}

fn enrich(details: &mut HashMap<String, Detail>, s: &mut SessionInfo) {
    let path = transcript_path(s);
    s.transcript_path = path.clone();
    let stamp = file_stamp(&path);
    let prev = details.get(&s.session_id).cloned();

    if let (Some((mtime, size)), Some(p)) = (stamp, prev.as_ref())
        && p.mtime == Some(mtime)
        && p.size == size
    {
        s.model = p.model.clone();
        s.effort = p.effort.clone();
        s.context_tokens = p.ctx;
        s.output_tokens = p.out;
        s.last_tool = p.last_tool.clone();
        s.title = p.title.clone();
        s.api_error = p.api_error;
        s.error_text = p.error_text.clone();
        return;
    }

    if stamp.is_some()
        && let Some(lines) = read_tail(&path, 256 * 1024)
    {
        let mut checked_latest = false;
        for ln in lines.iter().rev() {
            if ln.is_empty() {
                continue;
            }
            let is_assistant = ln.contains("\"type\":\"assistant\"");
            if is_assistant && !checked_latest {
                checked_latest = true;
                if ln.contains("\"isApiErrorMessage\":true") {
                    s.api_error = true;
                    s.error_text = parse_error_text(ln);
                }
            }
            if s.model.is_empty() && is_assistant {
                parse_assistant(ln, s);
            }
            if s.last_tool.is_empty() && ln.contains("\"tool_use\"") {
                s.last_tool = parse_last_tool(ln);
            }
            if s.title.is_empty() && (ln.contains("\"ai-title\"") || ln.contains("\"custom-title\"")) {
                s.title = parse_title(ln);
            }
            if checked_latest && !s.model.is_empty() && !s.last_tool.is_empty() && !s.title.is_empty() {
                break;
            }
        }
    }

    if let Some(p) = &prev {
        fill_gaps_from(s, p);
    }
    details.insert(
        s.session_id.clone(),
        Detail {
            model: s.model.clone(),
            effort: s.effort.clone(),
            ctx: s.context_tokens,
            out: s.output_tokens,
            last_tool: s.last_tool.clone(),
            title: s.title.clone(),
            api_error: s.api_error,
            error_text: s.error_text.clone(),
            mtime: stamp.map(|(m, _)| m),
            size: stamp.map(|(_, n)| n).unwrap_or(0),
        },
    );
}

/// Whether the session is brought back with `--resume` ([`can_resume`]), looked up by id and folder.
pub fn has_transcript(session_id: &str, cwd: &str, chat: bool, config_dir: &str) -> bool {
    can_resume(&transcript_path_for_config(session_id, cwd, config_dir), chat)
}

/// Resolves a Claude session's on-disk transcript path given its id, working folder, and optional profile config dir.
pub fn transcript_path_for_config(session_id: &str, cwd: &str, config_dir: &str) -> String {
    if session_id.is_empty() {
        return String::new();
    }
    let config_dir = if same_as_home(config_dir) { String::new() } else { config_dir.to_string() };
    let s = SessionInfo { session_id: session_id.into(), cwd: cwd.into(), config_dir, ..Default::default() };
    transcript_path(&s)
}

fn same_as_home(config_dir: &str) -> bool {
    config_dir.is_empty() || crate::claude_profiles::same_dir(config_dir, &home().to_string_lossy())
}

/// Whether to bring a session back with `--resume` rather than start it fresh under its id. A
/// terminal resumes only once something was said; a chat whenever its transcript exists, since on
/// pipes the CLI refuses a new session under an id that has one (measured, 2.1.323).
pub fn can_resume(transcript_path: &str, chat: bool) -> bool {
    if !chat {
        return has_conversation(transcript_path);
    }
    !transcript_path.is_empty() && Path::new(transcript_path).is_file()
}

/// Whether `claude --resume` would find a conversation here: only a user message counts, as a
/// fresh session writes metadata lines before anyone has typed.
pub fn has_conversation(transcript_path: &str) -> bool {
    if transcript_path.is_empty() {
        return false;
    }
    let Ok(f) = std::fs::File::open(transcript_path) else { return false };
    let mut reader = BufReader::new(f);
    let mut line = Vec::new();
    loop {
        line.clear();
        match reader.read_until(b'\n', &mut line) {
            Ok(0) | Err(_) => return false,
            Ok(_) => {
                if memfind(&line, b"\"type\":\"user\"") {
                    return true;
                }
            }
        }
    }
}

fn memfind(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

/// Where the session's transcript is, or where Claude will write it once something has been said.
/// Never walks the projects tree (this runs on a click); a transcript an earlier lookup found
/// elsewhere is still used.
pub fn transcript_path_for(session_id: &str, cwd: &str) -> String {
    transcript_path_for_in(session_id, cwd, &projects_dir())
}

pub fn transcript_path_for_in(session_id: &str, cwd: &str, projects: &Path) -> String {
    if session_id.is_empty() {
        return String::new();
    }
    let expected = projects.join(slug(cwd)).join(format!("{session_id}.jsonl"));
    if expected.is_file() {
        return expected.to_string_lossy().into_owned();
    }
    let earlier = FALLBACK.lock().unwrap_or_else(|e| e.into_inner()).get(session_id).map(|(p, _)| p.clone());
    match earlier {
        Some(p) if !p.is_empty() && Path::new(&p).is_file() => p,
        _ => expected.to_string_lossy().into_owned(),
    }
}

fn transcript_path(s: &SessionInfo) -> String {
    let projects = projects_of(s);
    let p = projects.join(slug(&s.cwd)).join(format!("{}.jsonl", s.session_id));
    if p.is_file() {
        return p.to_string_lossy().into_owned();
    }
    let prev = FALLBACK.lock().unwrap_or_else(|e| e.into_inner()).get(&s.session_id).cloned();
    if let Some((path, at)) = prev {
        if !path.is_empty() && Path::new(&path).is_file() {
            return path;
        }
        if at.elapsed() < FALLBACK_RETRY {
            return String::new();
        }
    }
    let found = find_file(&projects, &format!("{}.jsonl", s.session_id)).unwrap_or_default();
    FALLBACK.lock().unwrap_or_else(|e| e.into_inner()).insert(s.session_id.clone(), (found.clone(), Instant::now()));
    found
}

fn find_file(root: &Path, name: &str) -> Option<String> {
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else { continue };
            if kind.is_dir() {
                stack.push(entry.path());
            } else if entry.file_name().to_string_lossy().eq_ignore_ascii_case(name) {
                return Some(entry.path().to_string_lossy().into_owned());
            }
        }
    }
    None
}

fn subagents_dir(s: &SessionInfo) -> String {
    let base = if !s.transcript_path.is_empty() {
        Path::new(&s.transcript_path).parent().map(Path::to_path_buf).unwrap_or_default()
    } else {
        projects_of(s).join(slug(&s.cwd))
    };
    if base.as_os_str().is_empty() {
        return String::new();
    }
    base.join(&s.session_id).join("subagents").to_string_lossy().into_owned()
}

fn count_subagents(counter: &mut SubagentCounter, s: &mut SessionInfo) {
    let dir = subagents_dir(s);
    if dir.is_empty() {
        return;
    }
    let (total, active) = counter.count(&dir, Utc::now());
    s.subagents_total = total;
    s.subagents_active = active;
}

fn count_background_work(s: &mut SessionInfo, table: &ProcessTable) {
    let project = if !s.transcript_path.is_empty() {
        Path::new(&s.transcript_path)
            .parent()
            .and_then(Path::file_name)
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    } else {
        slug(&s.cwd)
    };
    if !project.is_empty() && !s.session_id.is_empty() {
        let dir = std::env::temp_dir().join("claude").join(project).join(&s.session_id).join("tasks");
        s.background_work = count_recent_outputs(&dir, Utc::now(), BACKGROUND_WINDOW);
    }
    if s.pid > 0 {
        s.background_shells = native::top_level_shells(s.pid, table);
    }
}

pub fn count_recent_outputs(dir: &Path, now: DateTime<Utc>, window: TimeDelta) -> i32 {
    let Ok(entries) = std::fs::read_dir(dir) else { return 0 };
    entries
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x.eq_ignore_ascii_case("output")))
        .filter_map(|e| e.metadata().ok()?.modified().ok())
        .filter(|m| now - DateTime::<Utc>::from(*m) <= window)
        .count() as i32
}

/// Sticky last-known-good: anything this pass came up empty on falls back to the previous pass.
/// It only fills empties, so a real drop (a smaller context after compaction) still shows.
pub fn fill_gaps_from(s: &mut SessionInfo, prev: &Detail) {
    if s.model.is_empty() {
        s.model = prev.model.clone();
    }
    if s.effort.is_empty() {
        s.effort = prev.effort.clone();
    }
    if s.context_tokens == 0 {
        s.context_tokens = prev.ctx;
    }
    if s.output_tokens == 0 {
        s.output_tokens = prev.out;
    }
    if s.last_tool.is_empty() {
        s.last_tool = prev.last_tool.clone();
    }
    if s.title.is_empty() {
        s.title = prev.title.clone();
    }
}

/// Model, effort and token usage off one assistant record. Effort sits at the record root, not
/// inside `message`: the level that actually ran on the turn.
pub fn parse_assistant(line: &str, s: &mut SessionInfo) {
    let Ok(d) = serde_json::from_str::<Value>(line) else { return };
    let Some(m) = d.get("message") else { return };
    let model = m.get("model").and_then(Value::as_str).unwrap_or("");
    if model == "<synthetic>" {
        return;
    }
    s.model = model.to_string();
    s.effort = str_of(&d, "effort");
    if let Some(u) = m.get("usage") {
        s.context_tokens = num(u, "input_tokens") + num(u, "cache_read_input_tokens") + num(u, "cache_creation_input_tokens");
        s.output_tokens = num(u, "output_tokens");
    }
}

fn num(v: &Value, name: &str) -> i64 {
    v.get(name).and_then(Value::as_i64).unwrap_or(0)
}

fn parse_error_text(line: &str) -> String {
    serde_json::from_str::<Value>(line)
        .ok()
        .and_then(|d| {
            d.pointer("/message/content")?
                .as_array()?
                .iter()
                .find(|b| b.get("type").and_then(Value::as_str) == Some("text") && b.get("text").is_some())
                .map(|b| b.get("text").and_then(Value::as_str).unwrap_or("").trim().to_string())
        })
        .unwrap_or_else(|| "API error".into())
}

fn parse_last_tool(line: &str) -> String {
    let Ok(d) = serde_json::from_str::<Value>(line) else { return String::new() };
    let Some(blocks) = d.pointer("/message/content").and_then(Value::as_array) else { return String::new() };
    let mut name = String::new();
    for b in blocks {
        if b.get("type").and_then(Value::as_str) == Some("tool_use")
            && let Some(n) = b.get("name").and_then(Value::as_str)
        {
            name = n.to_string();
        }
    }
    name
}

fn parse_title(line: &str) -> String {
    let Ok(Value::Object(d)) = serde_json::from_str::<Value>(line) else { return String::new() };
    d.iter()
        .find(|(k, v)| matches!(k.as_str(), "aiTitle" | "customTitle" | "title") && v.is_string())
        .and_then(|(_, v)| v.as_str())
        .unwrap_or("")
        .to_string()
}

/// The last `max_bytes` of a file as lines; the first may be a fragment from the seek and simply
/// fails to parse. Bytes, not text, so a seek into the middle of a character costs nothing.
pub fn read_tail(path: &str, max_bytes: u64) -> Option<Vec<String>> {
    let mut f = std::fs::File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    let start = len.saturating_sub(max_bytes);
    f.seek(SeekFrom::Start(start)).ok()?;
    let mut buf = Vec::new();
    f.read_to_end(&mut buf).ok()?;
    Some(buf.split(|b| *b == b'\n').map(|l| String::from_utf8_lossy(l).into_owned()).collect())
}

fn str_of(v: &Value, name: &str) -> String {
    v.get(name).and_then(Value::as_str).unwrap_or("").to_string()
}

fn from_unix_ms(v: &Value, name: &str) -> Option<DateTime<Utc>> {
    let ms = v.get(name).and_then(Value::as_i64).filter(|ms| *ms > 0)?;
    DateTime::<Utc>::from_timestamp_millis(ms)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(dir: &Path, content: &str) -> String {
        let p = dir.join(format!("sd-conv-{}.jsonl", uuid::Uuid::new_v4().simple()));
        std::fs::write(&p, content).unwrap();
        p.to_string_lossy().into_owned()
    }

    #[test]
    fn metadata_only_transcripts_do_not_count_as_a_conversation() {
        let dir = tempfile::tempdir().unwrap();
        let p = temp(dir.path(), "{\"type\":\"summary\",\"summary\":\"x\"}\n{\"type\":\"file-history-snapshot\"}\n");
        assert!(!has_conversation(&p));
    }

    #[test]
    fn a_user_message_makes_it_resumable() {
        let dir = tempfile::tempdir().unwrap();
        let p = temp(dir.path(), "{\"type\":\"summary\"}\n{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"hi\"}}\n");
        assert!(has_conversation(&p));
    }

    #[test]
    fn missing_or_blank_paths_are_not_resumable() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!has_conversation(""));
        assert!(!has_conversation(&dir.path().join("sd-conv-missing.jsonl").to_string_lossy()));
    }

    #[test]
    fn a_chat_is_resumed_whenever_its_transcript_exists_and_a_terminal_only_once_something_was_said() {
        let dir = tempfile::tempdir().unwrap();
        let command_only = temp(dir.path(), "{\"type\":\"queue-operation\",\"operation\":\"enqueue\",\"content\":\"/resume\"}\n{\"type\":\"queue-operation\",\"operation\":\"dequeue\"}\n{\"type\":\"attachment\"}\n{\"type\":\"system\",\"subtype\":\"local_command\",\"content\":\"/resume\"}\n");
        let said = temp(dir.path(), "{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"hi\"}}\n");
        let missing = dir.path().join("sd-conv-missing.jsonl").to_string_lossy().into_owned();
        assert!(can_resume(&command_only, true));
        assert!(!can_resume(&command_only, false));
        assert!(can_resume(&said, true));
        assert!(can_resume(&said, false));
        assert!(!can_resume(&missing, true));
        assert!(!can_resume(&missing, false));
        assert!(!can_resume("", true));
    }

    fn parse(line: &str) -> SessionInfo {
        let mut s = SessionInfo::default();
        parse_assistant(line, &mut s);
        s
    }

    #[test]
    fn reads_effort_from_the_record_root() {
        let s = parse(r#"{"type":"assistant","effort":"max","message":{"model":"claude-opus-5","usage":{"input_tokens":10}}}"#);
        assert_eq!(s.effort, "max");
        assert_eq!(s.model, "claude-opus-5");
        assert_eq!(s.context_tokens, 10);
    }

    #[test]
    fn accepts_every_observed_level() {
        for level in ["high", "max", "xhigh"] {
            let line = format!("{{\"type\":\"assistant\",\"effort\":\"{level}\",\"message\":{{\"model\":\"claude-fable-5\"}}}}");
            assert_eq!(parse(&line).effort, level);
        }
    }

    #[test]
    fn absent_effort_is_empty_not_a_failure() {
        let s = parse(r#"{"type":"assistant","message":{"model":"claude-opus-5","usage":{"output_tokens":7}}}"#);
        assert_eq!(s.effort, "");
        assert_eq!(s.model, "claude-opus-5");
        assert_eq!(s.output_tokens, 7);
    }

    #[test]
    fn ignores_effort_nested_under_message() {
        assert_eq!(parse(r#"{"type":"assistant","message":{"model":"claude-opus-5","effort":"high"}}"#).effort, "");
    }

    #[test]
    fn a_synthetic_record_contributes_nothing() {
        let s = parse(r#"{"type":"assistant","effort":"high","message":{"model":"<synthetic>"}}"#);
        assert_eq!((s.effort.as_str(), s.model.as_str()), ("", ""));
    }

    #[test]
    fn a_non_string_effort_reads_as_absent() {
        assert_eq!(parse(r#"{"type":"assistant","effort":3,"message":{"model":"claude-opus-5"}}"#).effort, "");
    }

    #[test]
    fn a_gap_keeps_the_last_known_effort_rather_than_blanking_the_row() {
        let mut s = SessionInfo { session_id: "x".into(), model: "claude-opus-5".into(), ..Default::default() };
        fill_gaps_from(&mut s, &Detail { effort: "max".into(), model: "claude-opus-5".into(), ..Default::default() });
        assert_eq!(s.effort, "max");
    }

    #[test]
    fn a_real_effort_is_never_overwritten_by_the_cached_one() {
        let mut s = SessionInfo { session_id: "x".into(), effort: "high".into(), ..Default::default() };
        fill_gaps_from(&mut s, &Detail { effort: "max".into(), ..Default::default() });
        assert_eq!(s.effort, "high");
    }

    #[test]
    fn only_task_outputs_written_inside_the_window_count() {
        let dir = tempfile::tempdir().unwrap();
        let now = Utc::now();
        std::fs::write(dir.path().join("live.output"), "x").unwrap();
        std::fs::write(dir.path().join("stale.output"), "x").unwrap();
        crate::subagent_counter::set_mtime(&dir.path().join("stale.output"), now - TimeDelta::minutes(10));
        std::fs::write(dir.path().join("notes.txt"), "x").unwrap();
        assert_eq!(count_recent_outputs(dir.path(), now, TimeDelta::seconds(90)), 1);
        assert_eq!(count_recent_outputs(&dir.path().join("missing"), now, TimeDelta::seconds(90)), 0);
    }

    #[test]
    fn a_new_sessions_transcript_is_expected_under_its_folders_slug_and_an_existing_one_is_found_there() {
        let dir = tempfile::tempdir().unwrap();
        let projects = dir.path().join("projects");
        let expected = projects.join("C--Work-my-repo").join("abc-123.jsonl");
        assert_eq!(transcript_path_for_in("abc-123", r"C:\Work\my repo", &projects), expected.to_string_lossy());
        std::fs::create_dir_all(expected.parent().unwrap()).unwrap();
        std::fs::write(&expected, "{}").unwrap();
        assert_eq!(transcript_path_for_in("abc-123", r"C:\Work\my repo", &projects), expected.to_string_lossy());
        assert_eq!(transcript_path_for_in("", r"C:\Work\my repo", &projects), "");

        std::fs::create_dir_all(projects.join("elsewhere")).unwrap();
        std::fs::write(projects.join("elsewhere").join("moved-9.jsonl"), "{}").unwrap();
        assert_eq!(
            transcript_path_for_in("moved-9", r"C:\Work\my repo", &projects),
            projects.join("C--Work-my-repo").join("moved-9.jsonl").to_string_lossy()
        );
    }

    #[test]
    fn a_slug_replaces_each_utf16_unit_that_is_not_an_ascii_letter_or_digit() {
        assert_eq!(slug(r"C:\Users\Jeremy"), "C--Users-Jeremy");
        assert_eq!(slug("C:\\caf\u{e9}"), "C--caf-");
        assert_eq!(slug("a\u{1F600}b"), "a--b");
    }

    #[test]
    fn a_wrappers_session_is_looked_for_in_the_wrappers_folder() {
        const ID: &str = "0b6f1c1e-5a53-4e0b-9a0a-3f2f8a6f1d11";
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("cfg").to_string_lossy().into_owned();
        let cwd = r"C:\Work\my repo";
        let project = Path::new(&config).join("projects").join("C--Work-my-repo");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(project.join(format!("{ID}.jsonl")), "{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"said\"}}\n").unwrap();

        assert!(has_transcript(ID, cwd, false, &config));
        assert!(has_transcript(ID, cwd, true, &config));
        assert!(!has_transcript(ID, cwd, false, ""));
        assert!(!has_transcript(ID, cwd, true, &crate::claude_profiles::default_config_dir()));
        assert!(!has_transcript("11111111-2222-4333-8444-555555555555", cwd, true, &config));
    }

    #[test]
    fn a_tail_that_starts_mid_character_still_reads() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("t.jsonl");
        let mut body = "é".repeat(10).into_bytes();
        body.extend_from_slice(b"\n{\"type\":\"assistant\",\"message\":{\"model\":\"m\"}}\n");
        std::fs::write(&p, &body).unwrap();
        let lines = read_tail(&p.to_string_lossy(), (body.len() - 3) as u64).unwrap();
        assert!(lines.iter().any(|l| l.contains("\"model\":\"m\"")));
    }
}
