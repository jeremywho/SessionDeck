#![allow(dead_code)]
//! `SessionDeck --sessions` lists the deck's hosts and `SessionDeck --send` types a message into one
//! (`SessionSendCli.cs`). The message goes over the host's own attach socket as a passive viewer, so nothing it has
//! drawn is replayed.

use std::io::Write;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;

use sd_daemon::mini_http::{escape, utc_text};
use sd_host::HostRecord;
use sd_host::chat_names;
use sd_host::chat_stream;
use sd_protocol::{HostRestartResult, WakeRequest};

use crate::cli_start::{Sources, attach_parent_console, read_gateway_record, write_error};

pub const LIST_USAGE: &str = "Usage: SessionDeck --sessions [--provider <name>] [--cwd <substring>] [--title <substring>] [--all]";
pub const SEND_USAGE: &str =
    "Usage: SessionDeck --send (--host <id> | --session <uuid> | --title <text>) (--message <text> | --message-file <path> | --message-stdin) [--no-enter]";
pub const RENAME_USAGE: &str =
    "Usage: SessionDeck --rename (--host <id> | --session <uuid> | --match <text>) (--title <name> | --name <name> | --to <name>)";

const SEND_TIMEOUT: Duration = Duration::from_secs(15);
const ENTER_DELAY: Duration = Duration::from_millis(350);
const RENAME_REQUEST_ID: &str = "cli-rename";
const MIN_RENAME_CHAT_REVISION: i32 = 5;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ListQuery {
    pub provider: String,
    pub cwd: String,
    pub title: String,
    pub include_exited: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SendRequest {
    pub host_id: String,
    pub session_id: String,
    pub title: String,
    pub message: String,
    pub press_enter: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RenameRequest {
    pub host_id: String,
    pub session_id: String,
    pub match_title: String,
    pub name: String,
}

/// Runs `--sessions` over the hosts the deck has recorded, exited ones included.
pub fn run_list(args: &[String], hosts: &dyn Fn() -> Vec<HostRecord>) -> i32 {
    attach_parent_console();
    run_list_with(args, hosts, &mut std::io::stdout(), &mut std::io::stderr())
}

pub fn run_list_with(args: &[String], hosts: &dyn Fn() -> Vec<HostRecord>, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    if args.iter().any(|a| a == "-h" || a == "--help") {
        let _ = writeln!(out, "{LIST_USAGE}");
        return 0;
    }
    let query = match parse_list(args) {
        Ok(q) => q,
        Err(e) => return write_error(err, &e),
    };
    let items: Vec<_> = filter_hosts(hosts(), &query)
        .iter()
        .map(|h| {
            json!({
                "hostId": h.id,
                "sessionId": h.session_id,
                "provider": h.provider,
                "title": h.title,
                "cwd": h.cwd,
                "kind": kind_of(h),
                "status": if h.has_exited() {
                    "exited"
                } else if h.hibernated {
                    "hibernated"
                } else {
                    h.agent_status.as_str()
                },
                "hibernated": h.hibernated,
                "model": h.model,
                "effort": h.effort,
                "chatRevision": h.chat_revision,
                "startedAt": utc_text(h.started_at),
            })
        })
        .collect();
    let _ = writeln!(out, "{}", serde_json::Value::Array(items));
    0
}

/// Runs `--send` over the hosts the deck has recorded.
pub fn run_send(args: &[String], hosts: &dyn Fn() -> Vec<HostRecord>) -> i32 {
    attach_parent_console();
    run_send_with(args, &Sources::default(), hosts, ENTER_DELAY, &mut std::io::stdout(), &mut std::io::stderr())
}

pub fn run_send_with(
    args: &[String],
    sources: &Sources,
    hosts: &dyn Fn() -> Vec<HostRecord>,
    enter_delay: Duration,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    if args.iter().any(|a| a == "-h" || a == "--help") {
        let _ = writeln!(out, "{SEND_USAGE}");
        return 0;
    }
    let request = match parse_send(args, sources) {
        Ok(r) => r,
        Err(e) => return write_error(err, &e),
    };
    let host = match resolve_target(&hosts(), &request) {
        Ok(h) => h,
        Err(e) => return write_error(err, &e),
    };
    if host.is_chat()
        && (host.chat_revision >= MIN_RENAME_CHAT_REVISION || host.hibernated)
        && let Some(new_name) = rename_asked(&request.message)
    {
        if new_name.is_empty() {
            return write_error(err, "Give the session a name: /rename <name>");
        }
        let renamed = if host.hibernated {
            rename_hibernated_host(&host, &new_name)
        } else {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| e.to_string())
                .and_then(|rt| rt.block_on(rename_host_async(&host, &new_name)))
        };
        let actual_name = match renamed {
            Ok(name) => name,
            Err(e) => return write_error(err, &format!("failed to rename host {}: {e}", host.id)),
        };
        let line = json!({
            "sent": true,
            "renamed": true,
            "hostId": host.id,
            "sessionId": host.session_id,
            "provider": host.provider,
            "title": actual_name,
            "kind": kind_of(&host),
        });
        let _ = writeln!(out, "{line}");
        return 0;
    }
    if host.hibernated {
        let woken = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| e.to_string())
            .and_then(|rt| rt.block_on(wake_host_via_gateway(&host.id, &request.message)));
        let res = match woken {
            Ok(r) => r,
            Err(e) => return write_error(err, &format!("failed to wake hibernated host {}: {e}", host.id)),
        };
        let line = json!({
            "sent": true,
            "woken": true,
            "hostId": res.new_host_id,
            "sessionId": host.session_id,
            "provider": host.provider,
            "title": host.title,
            "kind": kind_of(&host),
        });
        let _ = writeln!(out, "{line}");
        return 0;
    }
    let sent = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())
        .and_then(|rt| rt.block_on(send_to_host_async(&host, &request.message, request.press_enter, enter_delay)));
    if let Err(e) = sent {
        return write_error(err, &format!("failed to send to host {}: {e}", host.id));
    }
    let line = json!({ "sent": true, "hostId": host.id, "sessionId": host.session_id, "provider": host.provider, "title": host.title, "kind": kind_of(&host) });
    let _ = writeln!(out, "{line}");
    0
}

/// Runs `--rename` over the hosts the deck has recorded.
pub fn run_rename(args: &[String], hosts: &dyn Fn() -> Vec<HostRecord>) -> i32 {
    attach_parent_console();
    run_rename_with(args, hosts, &mut std::io::stdout(), &mut std::io::stderr())
}

pub fn run_rename_with(args: &[String], hosts: &dyn Fn() -> Vec<HostRecord>, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    if args.iter().any(|a| a == "-h" || a == "--help") {
        let _ = writeln!(out, "{RENAME_USAGE}");
        return 0;
    }
    let request = match parse_rename(args) {
        Ok(r) => r,
        Err(e) => return write_error(err, &e),
    };
    let lookup = SendRequest { host_id: request.host_id, session_id: request.session_id, title: request.match_title, ..Default::default() };
    let host = match resolve_target(&hosts(), &lookup) {
        Ok(h) => h,
        Err(e) => return write_error(err, &e),
    };
    if !host.is_chat() {
        return write_error(err, &format!("host {} is a terminal session; --rename is supported on chat sessions", host.id));
    }
    if host.chat_revision < MIN_RENAME_CHAT_REVISION && !host.hibernated {
        return write_error(err, &format!("host {} is on chat revision {} and does not support live rename", host.id, host.chat_revision));
    }
    let renamed = if host.hibernated {
        rename_hibernated_host(&host, &request.name)
    } else {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| e.to_string())
            .and_then(|rt| rt.block_on(rename_host_async(&host, &request.name)))
    };
    let actual_name = match renamed {
        Ok(name) => name,
        Err(e) => return write_error(err, &format!("failed to rename host {}: {e}", host.id)),
    };
    let line = json!({
        "renamed": true,
        "hostId": host.id,
        "sessionId": host.session_id,
        "provider": host.provider,
        "title": actual_name,
        "kind": kind_of(&host),
    });
    let _ = writeln!(out, "{line}");
    0
}

fn kind_of(h: &HostRecord) -> &str {
    if h.is_chat() { chat_stream::KIND } else { "terminal" }
}

pub fn parse_list(args: &[String]) -> Result<ListQuery, String> {
    let mut q = ListQuery::default();
    let mut i = 0;
    while i < args.len() {
        let flag = args[i].as_str();
        let mut next = || -> Result<String, String> {
            i += 1;
            args.get(i).cloned().ok_or_else(|| format!("missing value for {flag}"))
        };
        match flag {
            "--provider" | "-p" => q.provider = next()?,
            "--cwd" | "-d" => q.cwd = next()?,
            "--title" | "--name" | "-t" => q.title = next()?,
            "--all" => q.include_exited = true,
            "--json" => {}
            other => return Err(format!("unknown option: {other}")),
        }
        i += 1;
    }
    Ok(ListQuery { provider: q.provider.trim().into(), cwd: q.cwd.trim().into(), title: q.title.trim().into(), include_exited: q.include_exited })
}

pub fn parse_send(args: &[String], sources: &Sources) -> Result<SendRequest, String> {
    let (mut host_id, mut session_id, mut title, mut message) = (String::new(), String::new(), String::new(), String::new());
    let mut press_enter = true;
    let (mut targets, mut message_sources) = (0, 0);
    let mut i = 0;
    while i < args.len() {
        let flag = args[i].as_str();
        let mut next = || -> Result<String, String> {
            i += 1;
            args.get(i).cloned().ok_or_else(|| format!("missing value for {flag}"))
        };
        match flag {
            "--host" | "--id" => {
                host_id = next()?;
                targets += 1;
            }
            "--session" => {
                session_id = next()?;
                targets += 1;
            }
            "--title" | "--name" | "-t" => {
                title = next()?;
                targets += 1;
            }
            "--message" | "--prompt" | "-m" => {
                message = next()?;
                message_sources += 1;
            }
            "--message-file" | "--prompt-file" => {
                let path = next()?;
                message = (sources.read_file)(&path).map_err(|e| e.to_string())?;
                message_sources += 1;
            }
            "--message-stdin" | "--prompt-stdin" => {
                message = (sources.read_stdin)().map_err(|e| e.to_string())?;
                message_sources += 1;
            }
            "--no-enter" => press_enter = false,
            "--json" => {}
            other => return Err(format!("unknown option: {other}")),
        }
        i += 1;
    }
    if targets == 0 {
        return Err("specify one of --host, --session, or --title".into());
    }
    if targets > 1 {
        return Err("specify only one of --host, --session, or --title".into());
    }
    if message_sources == 0 {
        return Err("specify one of --message, --message-file, or --message-stdin".into());
    }
    if message_sources > 1 {
        return Err("specify only one of --message, --message-file, or --message-stdin".into());
    }
    let message = message.trim();
    if message.is_empty() {
        return Err("message cannot be empty".into());
    }
    Ok(SendRequest { host_id: host_id.trim().into(), session_id: session_id.trim().into(), title: title.trim().into(), message: message.into(), press_enter })
}

pub fn parse_rename(args: &[String]) -> Result<RenameRequest, String> {
    let (mut host_id, mut session_id, mut match_title, mut name) = (String::new(), String::new(), String::new(), String::new());
    let (mut targets, mut names) = (0, 0);
    let mut i = 0;
    while i < args.len() {
        let flag = args[i].as_str();
        let mut next = || -> Result<String, String> {
            i += 1;
            args.get(i).cloned().ok_or_else(|| format!("missing value for {flag}"))
        };
        match flag {
            "--host" | "--id" => {
                let v = next()?;
                if v.trim().is_empty() {
                    return Err(format!("{flag} cannot be empty"));
                }
                host_id = v;
                targets += 1;
            }
            "--session" => {
                let v = next()?;
                if v.trim().is_empty() {
                    return Err(format!("{flag} cannot be empty"));
                }
                session_id = v;
                targets += 1;
            }
            "--match" | "--from" => {
                let v = next()?;
                if v.trim().is_empty() {
                    return Err(format!("{flag} cannot be empty"));
                }
                match_title = v;
                targets += 1;
            }
            "--title" | "--name" | "--to" | "--new-title" | "-t" | "-n" => {
                name = next()?;
                names += 1;
            }
            "--json" => {}
            other if other.starts_with('-') => return Err(format!("unknown option: {other}")),
            positional => {
                name = positional.to_string();
                names += 1;
            }
        }
        i += 1;
    }
    if targets == 0 {
        return Err("specify one of --host, --session, or --match".into());
    }
    if targets > 1 {
        return Err("specify only one of --host, --session, or --match".into());
    }
    if names == 0 {
        return Err("specify a new name with --title, --name, or --to".into());
    }
    if names > 1 {
        return Err("specify only one new name".into());
    }
    let cleaned = chat_names::clean(&name);
    if cleaned.is_empty() {
        return Err("name cannot be empty".into());
    }
    Ok(RenameRequest { host_id: host_id.trim().into(), session_id: session_id.trim().into(), match_title: match_title.trim().into(), name: cleaned })
}

/// If `message` is a `/rename …` slash command (matching the chat pane), returns the cleaned name
/// (possibly empty for bare `/rename`); `None` for any other message.
pub fn rename_asked(message: &str) -> Option<String> {
    let trimmed = message.trim();
    let rest = trimmed.strip_prefix("/rename")?;
    if rest.is_empty() {
        return Some(String::new());
    }
    rest.starts_with(char::is_whitespace).then(|| chat_names::clean(rest))
}

fn contains_ci(haystack: &str, needle: &str) -> bool {
    haystack.to_lowercase().contains(&needle.to_lowercase())
}

/// Newest first.
pub fn filter_hosts(hosts: Vec<HostRecord>, query: &ListQuery) -> Vec<HostRecord> {
    let mut list: Vec<HostRecord> = hosts
        .into_iter()
        .filter(|h| query.include_exited || !h.has_exited())
        .filter(|h| query.provider.is_empty() || h.provider.eq_ignore_ascii_case(&query.provider))
        .filter(|h| query.cwd.is_empty() || contains_ci(&h.cwd, &query.cwd))
        .filter(|h| query.title.is_empty() || contains_ci(&h.title, &query.title))
        .collect();
    list.sort_by_key(|h| std::cmp::Reverse(h.started_at));
    list
}

/// One live host by id, session id, exact title, or a title only it contains; anything ambiguous is refused with the
/// candidates named.
pub fn resolve_target(hosts: &[HostRecord], request: &SendRequest) -> Result<HostRecord, String> {
    let live: Vec<&HostRecord> = hosts.iter().filter(|h| !h.has_exited()).collect();
    if !request.host_id.is_empty() {
        return live
            .iter()
            .find(|h| h.id.eq_ignore_ascii_case(&request.host_id))
            .map(|h| (*h).clone())
            .ok_or_else(|| format!("no live session with hostId '{}'", request.host_id));
    }
    if !request.session_id.is_empty() {
        let hits: Vec<&HostRecord> = live.iter().copied().filter(|h| h.session_id.eq_ignore_ascii_case(&request.session_id)).collect();
        return match hits.len() {
            1 => Ok(hits[0].clone()),
            0 => Err(format!("no live session with sessionId '{}'", request.session_id)),
            _ => Err(format!("multiple live hosts match sessionId '{}': {}", request.session_id, describe(&hits))),
        };
    }
    let exact: Vec<&HostRecord> = live.iter().copied().filter(|h| h.title.to_lowercase() == request.title.to_lowercase()).collect();
    match exact.len() {
        1 => return Ok(exact[0].clone()),
        n if n > 1 => return Err(format!("multiple live sessions have title '{}': {}", request.title, describe(&exact))),
        _ => {}
    }
    let partial: Vec<&HostRecord> = live.iter().copied().filter(|h| contains_ci(&h.title, &request.title)).collect();
    match partial.len() {
        1 => Ok(partial[0].clone()),
        0 => Err(format!("no live session matching title '{}'", request.title)),
        n => Err(format!("ambiguous title '{}' matches {n} sessions: {}", request.title, describe(&partial))),
    }
}

fn describe(hosts: &[&HostRecord]) -> String {
    hosts.iter().map(|h| format!("{} ({}: {})", h.id, h.provider, h.title)).collect::<Vec<_>>().join(", ")
}

/// A chat takes the message as one user line; a terminal takes it typed on one line, then Enter on its own.
pub fn build_payloads(is_chat: bool, message: &str, press_enter: bool) -> Vec<String> {
    if is_chat {
        return vec![json!({ "type": "input", "data": format!("{}\n", chat_stream::user_line(message)) }).to_string()];
    }
    let flattened = message.replace("\r\n", "\n").replace('\n', " ");
    let mut frames = vec![json!({ "type": "input", "data": flattened }).to_string()];
    if press_enter {
        frames.push(json!({ "type": "input", "data": "\r" }).to_string());
    }
    frames
}

pub fn attach_url(host: &HostRecord) -> String {
    format!("ws://127.0.0.1:{}/attach?token={}&after={}&passive=1", host.port, escape(&host.token), i64::MAX)
}

/// Sends the message within fifteen seconds; `enter_delay` separates each frame after the first.
pub async fn send_to_host_async(host: &HostRecord, message: &str, press_enter: bool, enter_delay: Duration) -> Result<(), String> {
    match tokio::time::timeout(SEND_TIMEOUT, send_frames(host, message, press_enter, enter_delay)).await {
        Ok(r) => r,
        Err(_) => Err("The operation was canceled.".into()),
    }
}

async fn send_frames(host: &HostRecord, message: &str, press_enter: bool, enter_delay: Duration) -> Result<(), String> {
    if host.port == 0 || host.token.is_empty() {
        return Err("host record has no reachable port or token".into());
    }
    let (mut ws, _) = tokio_tungstenite::connect_async(attach_url(host)).await.map_err(|e| e.to_string())?;
    for (i, payload) in build_payloads(host.is_chat(), message, press_enter).into_iter().enumerate() {
        if i > 0 && !enter_delay.is_zero() {
            tokio::time::sleep(enter_delay).await;
        }
        ws.send(Message::text(payload)).await.map_err(|e| e.to_string())?;
    }
    let _ = ws.close(Some(CloseFrame { code: CloseCode::Normal, reason: "sent".into() })).await;
    // Windows resets a socket closed with unread data, and the host loses what it had not read yet: wait for its close.
    while let Some(Ok(message)) = ws.next().await {
        if message.is_close() {
            break;
        }
    }
    Ok(())
}

/// Wakes a hibernated host through the local daemon and queues `prompt` on startup.
async fn wake_host_via_gateway(host_id: &str, prompt: &str) -> Result<HostRestartResult, String> {
    let gw = read_gateway_record().ok_or_else(|| "SessionDeck daemon is not running (no gateway.json)".to_string())?;
    let port = gw.admin_port();
    if port == 0 {
        return Err("SessionDeck daemon has no active admin port".into());
    }
    let client = reqwest::Client::builder().no_proxy().timeout(Duration::from_secs(90)).build().map_err(|e| e.to_string())?;
    let resp = client
        .post(format!("http://127.0.0.1:{port}/desktop/sessions/{host_id}/wake"))
        .header("X-Admin-Token", &gw.admin_token)
        .json(&WakeRequest { prompt: prompt.to_string() })
        .send()
        .await
        .map_err(|e| e.to_string())?;
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        let msg = serde_json::from_str::<Value>(&text)
            .ok()
            .and_then(|v| v.get("error").and_then(Value::as_str).map(str::to_string))
            .unwrap_or_else(|| format!("daemon returned {status}"));
        return Err(msg);
    }
    serde_json::from_str::<HostRestartResult>(&text).map_err(|e| format!("invalid wake response: {e}"))
}

/// Renames a hibernated chat host in place without waking its agent process.
fn rename_hibernated_host(host: &HostRecord, name: &str) -> Result<String, String> {
    sd_daemon::host_manager::rename_hibernated_host(host, name)
}

/// Sends a host `rename` control frame over the attach WebSocket and waits for the host's `renamed` answer.
pub async fn rename_host_async(host: &HostRecord, name: &str) -> Result<String, String> {
    match tokio::time::timeout(SEND_TIMEOUT, rename_frame_exchange(host, name)).await {
        Ok(r) => r,
        Err(_) => Err("The operation was canceled.".into()),
    }
}

async fn rename_frame_exchange(host: &HostRecord, name: &str) -> Result<String, String> {
    if host.port == 0 || host.token.is_empty() {
        return Err("host record has no reachable port or token".into());
    }
    let (mut ws, _) = tokio_tungstenite::connect_async(attach_url(host)).await.map_err(|e| e.to_string())?;
    let payload = json!({ "type": "rename", "request": RENAME_REQUEST_ID, "name": name }).to_string();
    ws.send(Message::text(payload)).await.map_err(|e| e.to_string())?;
    let mut result: Option<Result<String, String>> = None;
    while let Some(next) = ws.next().await {
        let msg = next.map_err(|e| e.to_string())?;
        match msg {
            Message::Text(text) => {
                let Ok(doc) = serde_json::from_str::<Value>(&text) else { continue };
                if doc.get("type").and_then(Value::as_str) != Some("renamed") {
                    continue;
                }
                if doc.get("request").and_then(Value::as_str) != Some(RENAME_REQUEST_ID) {
                    continue;
                }
                let ok = doc.get("ok").and_then(Value::as_bool).unwrap_or(false);
                result = Some(if ok {
                    let actual = doc.get("name").and_then(Value::as_str).unwrap_or("");
                    Ok(if actual.is_empty() { name.to_string() } else { actual.to_string() })
                } else {
                    let why = doc.get("error").and_then(Value::as_str).unwrap_or("");
                    Err(if why.is_empty() { "The session was not renamed.".into() } else { why.to_string() })
                });
                break;
            }
            Message::Close(_) => break,
            _ => {}
        }
    }
    let _ = ws.close(Some(CloseFrame { code: CloseCode::Normal, reason: "renamed".into() })).await;
    while let Some(Ok(message)) = ws.next().await {
        if message.is_close() {
            break;
        }
    }
    result.unwrap_or_else(|| Err("host closed connection before confirming rename".into()))
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use chrono::Utc;
    use serde_json::Value;
    use tokio::net::TcpListener;
    use tokio_tungstenite::WebSocketStream;
    use tokio_tungstenite::tungstenite::protocol::Role;

    use super::*;

    fn host(id: &str, title: &str, provider: &str, session_id: &str, cwd: &str, exited: bool, chat: bool) -> HostRecord {
        HostRecord {
            id: id.into(),
            title: title.into(),
            provider: provider.into(),
            session_id: session_id.into(),
            cwd: cwd.into(),
            kind: if chat { chat_stream::KIND.into() } else { String::new() },
            started_at: Utc::now(),
            exit_code: exited.then_some(0),
            exited_at: exited.then(Utc::now),
            ..Default::default()
        }
    }

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    fn no_io() -> std::io::Result<String> {
        Err(std::io::Error::other("not read"))
    }

    fn plain() -> Sources<'static> {
        Sources { read_stdin: &no_io, read_file: &|_| no_io(), current_dir: &String::new }
    }

    #[test]
    fn parse_send_supports_target_and_message_sources_and_rejects_invalid_combinations() {
        let r1 = parse_send(&args(&["--host", "abc123", "--message", "check status"]), &plain()).unwrap();
        assert_eq!((r1.host_id.as_str(), r1.session_id.as_str(), r1.title.as_str(), r1.message.as_str(), r1.press_enter), ("abc123", "", "", "check status", true));

        let file = |p: &str| if p == "msg.txt" { Ok("line1\nline2\n".to_string()) } else { Err(std::io::Error::other("missing")) };
        let s2 = Sources { read_stdin: &no_io, read_file: &file, current_dir: &String::new };
        let r2 = parse_send(&args(&["--title", "space sandbox", "--prompt-file", "msg.txt", "--no-enter"]), &s2).unwrap();
        assert_eq!((r2.host_id.as_str(), r2.session_id.as_str(), r2.title.as_str(), r2.message.as_str(), r2.press_enter), ("", "", "space sandbox", "line1\nline2", false));

        let stdin = || Ok("  keep going  ".to_string());
        let s3 = Sources { read_stdin: &stdin, read_file: &|_| no_io(), current_dir: &String::new };
        let r3 = parse_send(&args(&["--session", "5991d3a7-7c0b-42e5-8aca-d44424d92e6e", "--message-stdin"]), &s3).unwrap();
        assert_eq!((r3.session_id.as_str(), r3.message.as_str()), ("5991d3a7-7c0b-42e5-8aca-d44424d92e6e", "keep going"));

        let y = || Ok("y".to_string());
        let sy = Sources { read_stdin: &y, read_file: &|_| no_io(), current_dir: &String::new };
        assert!(parse_send(&args(&["--message", "hi"]), &plain()).unwrap_err().contains("specify one of --host"));
        assert!(parse_send(&args(&["--host", "a", "--title", "b", "--message", "hi"]), &plain()).unwrap_err().contains("only one of --host"));
        assert!(parse_send(&args(&["--host", "a"]), &plain()).unwrap_err().contains("specify one of --message"));
        assert!(parse_send(&args(&["--host", "a", "--message", "x", "--message-stdin"]), &sy).unwrap_err().contains("only one of --message"));
        assert!(parse_send(&args(&["--host", "a", "--message", "   "]), &plain()).unwrap_err().contains("cannot be empty"));
        assert!(parse_send(&args(&["--host", "a", "--bogus"]), &plain()).unwrap_err().contains("unknown option"));
        assert!(parse_send(&args(&["--host"]), &plain()).unwrap_err().contains("missing value for --host"));
    }

    #[test]
    fn resolve_target_matches_host_session_and_unambiguous_title_and_refuses_ambiguity() {
        let home = r"C:\Users\Jeremy";
        let hosts = vec![
            host("h1", "Space Sandbox", "Agy", "sid-1", home, false, true),
            host("h2", "Space Sandbox Docs", "Claude", "sid-2", home, false, true),
            host("h3", "Auth Refactor", "Codex", "sid-3", home, false, true),
            host("h4", "Space Sandbox", "Agy", "sid-4", home, true, true),
        ];
        let req = |h: &str, s: &str, t: &str| SendRequest { host_id: h.into(), session_id: s.into(), title: t.into(), message: "hi".into(), press_enter: true };

        assert_eq!(resolve_target(&hosts, &req("H2", "", "")).unwrap().id, "h2");
        assert_eq!(resolve_target(&hosts, &req("", "SID-3", "")).unwrap().id, "h3");
        assert_eq!(resolve_target(&hosts, &req("", "", "space sandbox")).unwrap().id, "h1");
        assert_eq!(resolve_target(&hosts, &req("", "", "refactor")).unwrap().id, "h3");

        let ambiguous = resolve_target(&hosts, &req("", "", "space")).unwrap_err();
        assert!(ambiguous.contains("ambiguous") && ambiguous.contains("h1") && ambiguous.contains("h2"), "{ambiguous}");
        assert_eq!(ambiguous, "ambiguous title 'space' matches 2 sessions: h1 (Agy: Space Sandbox), h2 (Claude: Space Sandbox Docs)");

        assert!(resolve_target(&hosts, &req("h4", "", "")).unwrap_err().contains("no live session"));
        assert_eq!(resolve_target(&hosts, &req("", "sid-4", "")).unwrap_err(), "no live session with sessionId 'sid-4'");
        assert_eq!(resolve_target(&hosts, &req("", "", "nothing")).unwrap_err(), "no live session matching title 'nothing'");

        let twins = vec![host("a", "Same", "Agy", "sid", home, false, true), host("b", "same", "Agy", "SID", home, false, true)];
        assert!(resolve_target(&twins, &req("", "sid", "")).unwrap_err().starts_with("multiple live hosts match sessionId 'sid': a (Agy: Same), b"));
        assert!(resolve_target(&twins, &req("", "", "SAME")).unwrap_err().starts_with("multiple live sessions have title 'SAME'"));
    }

    #[test]
    fn filter_hosts_applies_provider_cwd_title_and_exited_filters() {
        let hosts = vec![
            host("h1", "Alpha", "Agy", "", r"C:\Repos\App", false, true),
            host("h2", "Beta", "Claude", "", r"C:\Repos\App", false, true),
            host("h3", "Alpha", "Agy", "", r"C:\Users\Jeremy", true, true),
        ];
        let q = ListQuery { provider: "agy".into(), cwd: r"C:\repos".into(), title: "alp".into(), include_exited: false };
        assert_eq!(filter_hosts(hosts.clone(), &q).iter().map(|h| h.id.as_str()).collect::<Vec<_>>(), ["h1"]);
        let all = ListQuery { provider: "agy".into(), include_exited: true, ..Default::default() };
        assert_eq!(filter_hosts(hosts, &all).len(), 2);
    }

    #[test]
    fn hosts_are_listed_newest_first_with_their_kind_and_status() {
        let mut old = host("old", "Old", "Claude", "s-old", "C:/a", false, false);
        old.started_at = chrono::DateTime::from_timestamp(1_700_000_000, 0).unwrap();
        old.agent_status = "busy".into();
        let new = host("new", "New", "Agy", "s-new", "C:/b", true, true);
        let hosts = vec![old, new];
        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert_eq!(run_list_with(&args(&["--all"]), &|| hosts.clone(), &mut out, &mut err), 0);
        let list: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(list[0]["hostId"], "new");
        assert_eq!((list[0]["kind"].as_str(), list[0]["status"].as_str()), (Some("chat"), Some("exited")));
        assert_eq!(
            list[1],
            json!({ "hostId": "old", "sessionId": "s-old", "provider": "Claude", "title": "Old", "cwd": "C:/a", "kind": "terminal", "status": "busy", "hibernated": false, "model": "", "effort": "", "chatRevision": 0, "startedAt": "2023-11-14T22:13:20Z" })
        );
        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert_eq!(run_list_with(&[], &|| hosts.clone(), &mut out, &mut err), 0);
        assert_eq!(serde_json::from_slice::<Value>(&out).unwrap().as_array().unwrap().len(), 1);

        let mut asleep = host("nap", "Sleeping", "Agy", "s-nap", "C:/c", false, true);
        asleep.hibernated = true;
        asleep.agent_status = "hibernated".into();
        let with_asleep = vec![asleep.clone(), hosts[0].clone()];
        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert_eq!(run_list_with(&[], &|| with_asleep.clone(), &mut out, &mut err), 0);
        let listed: Value = serde_json::from_slice(&out).unwrap();
        let nap = listed.as_array().unwrap().iter().find(|v| v["hostId"] == "nap").expect("hibernated session is listed by default");
        assert_eq!((nap["status"].as_str(), nap["hibernated"].as_bool()), (Some("hibernated"), Some(true)));
        let sleep_req = SendRequest { host_id: String::new(), session_id: String::new(), title: "Sleep".into(), message: "hi".into(), press_enter: true };
        assert_eq!(resolve_target(&with_asleep, &sleep_req).unwrap().id, "nap");

        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert_eq!(run_list_with(&args(&["--nope"]), &|| hosts.clone(), &mut out, &mut err), 1);
        assert_eq!(String::from_utf8(err).unwrap().trim(), r#"{"error":"unknown option: --nope"}"#);
    }

    #[test]
    fn payloads_are_one_user_line_for_a_chat_and_typed_text_then_enter_for_a_terminal() {
        let chat = build_payloads(true, "a\nb", true);
        assert_eq!(chat.len(), 1);
        let frame: Value = serde_json::from_str(&chat[0]).unwrap();
        assert_eq!(frame["data"], format!("{}\n", chat_stream::user_line("a\nb")));
        assert_eq!(build_payloads(false, "x\r\ny\nz", true), [r#"{"type":"input","data":"x y z"}"#, r#"{"type":"input","data":"\r"}"#]);
        assert_eq!(build_payloads(false, "x", false), [r#"{"type":"input","data":"x"}"#]);
    }

    /// A stand-in host that takes one passive viewer, checks its query, and keeps what it sends until it closes.
    async fn ws_echo_host(expected_token: &'static str) -> (u16, tokio::task::JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let task = tokio::spawn(async move {
            let (mut tcp, _) = listener.accept().await.unwrap();
            let r = sd_daemon::mini_http::read_request(&mut tcp).await.unwrap();
            assert_eq!(r.path, "/attach");
            assert_eq!(r.query_value("token"), Some(expected_token));
            assert_eq!(r.query_value("passive"), Some("1"));
            assert_eq!(r.query_value("after"), Some("9223372036854775807"));
            sd_daemon::mini_http::write_upgrade(&mut tcp, r.websocket_key()).await.unwrap();
            let mut ws = WebSocketStream::from_partially_read(tcp, r.leftover, Role::Server, None).await;
            ws.send(Message::text(r#"{"type":"snapshot","data":"drawn before the viewer typed"}"#)).await.unwrap();
            tokio::time::sleep(Duration::from_millis(200)).await;
            let mut list = Vec::new();
            while let Some(Ok(m)) = ws.next().await {
                match m {
                    Message::Text(t) => list.push(t.to_string()),
                    Message::Close(_) => break,
                    _ => {}
                }
            }
            list
        });
        (port, task)
    }

    #[tokio::test]
    async fn send_to_host_delivers_a_chat_user_line_and_terminal_input_over_the_socket() {
        let (port, received) = ws_echo_host("tok+chat/=").await;
        let mut chat = host("h-chat", "Chat", "Agy", "", "", false, true);
        chat.port = port;
        chat.token = "tok+chat/=".into();
        send_to_host_async(&chat, "follow up\nline 2", true, Duration::ZERO).await.unwrap();
        let frames = received.await.unwrap();
        assert_eq!(frames.len(), 1);
        let frame: Value = serde_json::from_str(&frames[0]).unwrap();
        assert_eq!(frame["type"], "input");
        let data = frame["data"].as_str().unwrap();
        assert!(data.ends_with('\n'));
        let line: Value = serde_json::from_str(data.trim_end_matches('\n')).unwrap();
        assert_eq!(line["type"], "user");
        assert_eq!(line["message"]["content"], "follow up\nline 2");

        let (port, received) = ws_echo_host("tok-pty").await;
        let mut pty = host("h-pty", "Term", "Agy", "", "", false, false);
        pty.port = port;
        pty.token = "tok-pty".into();
        send_to_host_async(&pty, "line1\r\nline2", true, Duration::ZERO).await.unwrap();
        let frames = received.await.unwrap();
        assert_eq!(frames.len(), 2);
        assert_eq!(serde_json::from_str::<Value>(&frames[0]).unwrap()["data"], "line1 line2");
        assert_eq!(serde_json::from_str::<Value>(&frames[1]).unwrap()["data"], "\r");

        assert_eq!(send_to_host_async(&host("x", "", "", "", "", false, true), "m", true, Duration::ZERO).await.unwrap_err(), "host record has no reachable port or token");
    }

    #[test]
    fn run_send_reports_the_host_it_reached_or_why_it_could_not() {
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build().unwrap();
        let (port, received) = rt.block_on(ws_echo_host("t1"));
        let mut target = host("hx", "Target", "Claude", "sx", "", false, false);
        target.port = port;
        target.token = "t1".into();
        let hosts = Arc::new(Mutex::new(vec![target]));
        let h = hosts.clone();
        let list = move || h.lock().unwrap().clone();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert_eq!(run_send_with(&args(&["--title", "targ", "-m", "go"]), &plain(), &list, Duration::ZERO, &mut out, &mut err), 0, "{}", String::from_utf8_lossy(&err));
        assert_eq!(
            serde_json::from_slice::<Value>(&out).unwrap(),
            json!({ "sent": true, "hostId": "hx", "sessionId": "sx", "provider": "Claude", "title": "Target", "kind": "terminal" })
        );
        assert_eq!(rt.block_on(received).unwrap().len(), 2);

        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert_eq!(run_send_with(&args(&["--host", "hx", "-m", "go"]), &plain(), &list, Duration::ZERO, &mut out, &mut err), 1);
        assert!(String::from_utf8(err).unwrap().starts_with(r#"{"error":"failed to send to host hx: "#));

        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert_eq!(run_send_with(&args(&["--host", "zz", "-m", "go"]), &plain(), &list, Duration::ZERO, &mut out, &mut err), 1);
        assert_eq!(String::from_utf8(err).unwrap().trim(), r#"{"error":"no live session with hostId 'zz'"}"#);
    }

    #[test]
    fn parse_rename_and_rename_asked_cover_valid_and_invalid_forms() {
        let r1 = parse_rename(&args(&["--host", "abc", "--title", "  New\nName  "])).unwrap();
        assert_eq!((r1.host_id.as_str(), r1.name.as_str()), ("abc", "New Name"));

        let r2 = parse_rename(&args(&["--session", "sid-1", "--to", "Ship it"])).unwrap();
        assert_eq!((r2.session_id.as_str(), r2.name.as_str()), ("sid-1", "Ship it"));

        let r3 = parse_rename(&args(&["--match", "old", "Positional Name"])).unwrap();
        assert_eq!((r3.match_title.as_str(), r3.name.as_str()), ("old", "Positional Name"));

        assert!(parse_rename(&args(&["--title", "x"])).unwrap_err().contains("specify one of --host"));
        assert!(parse_rename(&args(&["--host", "a", "--session", "b", "--title", "x"])).unwrap_err().contains("only one of --host"));
        assert!(parse_rename(&args(&["--host", "a"])).unwrap_err().contains("specify a new name"));
        assert!(parse_rename(&args(&["--host", "a", "--title", "x", "--to", "y"])).unwrap_err().contains("only one new name"));
        assert!(parse_rename(&args(&["--host", "a", "--title", "   "])).unwrap_err().contains("cannot be empty"));
        assert!(parse_rename(&args(&["--host", "", "--title", "x"])).unwrap_err().contains("cannot be empty"));
        assert!(parse_rename(&args(&["--session", "   ", "--title", "x"])).unwrap_err().contains("cannot be empty"));
        assert!(parse_rename(&args(&["--match", " ", "--title", "x"])).unwrap_err().contains("cannot be empty"));
        assert!(parse_rename(&args(&["--host", "a", "--bogus", "x"])).unwrap_err().contains("unknown option"));

        assert_eq!(rename_asked("/rename ship the thing"), Some("ship the thing".into()));
        assert_eq!(rename_asked("  /rename   ship \n  the\tthing  "), Some("ship the thing".into()));
        assert_eq!(rename_asked("/rename"), Some(String::new()));
        assert_eq!(rename_asked("/rename   "), Some(String::new()));
        for other in ["/renamed it", "/renameship", "please /rename this", "/resume", "rename this", "/Rename x", ""] {
            assert_eq!(rename_asked(other), None, "{other}");
        }
    }

    async fn ws_rename_host(expected_token: &'static str, accept: bool, reply_name: &'static str, error: &'static str) -> (u16, tokio::task::JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let task = tokio::spawn(async move {
            let (mut tcp, _) = listener.accept().await.unwrap();
            let r = sd_daemon::mini_http::read_request(&mut tcp).await.unwrap();
            assert_eq!(r.query_value("token"), Some(expected_token));
            sd_daemon::mini_http::write_upgrade(&mut tcp, r.websocket_key()).await.unwrap();
            let mut ws = WebSocketStream::from_partially_read(tcp, r.leftover, Role::Server, None).await;
            ws.send(Message::text(r#"{"type":"snapshot","title":"Old"}"#)).await.unwrap();
            let mut list = Vec::new();
            while let Some(Ok(m)) = ws.next().await {
                match m {
                    Message::Text(t) => {
                        let txt = t.to_string();
                        list.push(txt.clone());
                        if let Ok(doc) = serde_json::from_str::<Value>(&txt)
                            && doc["type"] == "rename"
                        {
                            let req_id = doc["request"].as_str().unwrap_or("");
                            let answer = if accept {
                                json!({ "type": "renamed", "request": req_id, "ok": true, "name": reply_name })
                            } else {
                                json!({ "type": "renamed", "request": req_id, "ok": false, "error": error })
                            };
                            ws.send(Message::text(json!({ "type": "title", "title": reply_name }).to_string())).await.unwrap();
                            ws.send(Message::text(answer.to_string())).await.unwrap();
                        }
                    }
                    Message::Close(_) => {
                        let _ = ws.close(None).await;
                        break;
                    }
                    _ => {}
                }
            }
            list
        });
        (port, task)
    }

    #[test]
    fn run_rename_and_slash_rename_via_send_use_the_host_rename_frame() {
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build().unwrap();

        let (port, received) = rt.block_on(ws_rename_host("t-ren", true, "My Desired Name", ""));
        let mut target = host("h-agy", "Old Name", "Agy", "conv-1", "", false, true);
        target.port = port;
        target.token = "t-ren".into();
        target.chat_revision = 11;
        let hosts = vec![target.clone()];
        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert_eq!(run_rename_with(&args(&["--host", "h-agy", "--title", "My Desired Name"]), &|| hosts.clone(), &mut out, &mut err), 0, "{}", String::from_utf8_lossy(&err));
        assert_eq!(
            serde_json::from_slice::<Value>(&out).unwrap(),
            json!({ "renamed": true, "hostId": "h-agy", "sessionId": "conv-1", "provider": "Agy", "title": "My Desired Name", "kind": "chat" })
        );
        let frames = rt.block_on(received).unwrap();
        assert_eq!(serde_json::from_str::<Value>(&frames[0]).unwrap(), json!({ "type": "rename", "request": "cli-rename", "name": "My Desired Name" }));

        // Sending "/rename ..." via --send on a chat host routes to the rename frame instead of burning a turn.
        let (port2, received2) = rt.block_on(ws_rename_host("t-ren2", true, "Via Send", ""));
        let mut target2 = target.clone();
        target2.port = port2;
        target2.token = "t-ren2".into();
        let hosts2 = vec![target2];
        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert_eq!(run_send_with(&args(&["--host", "h-agy", "-m", "/rename   Via  Send"]), &plain(), &|| hosts2.clone(), Duration::ZERO, &mut out, &mut err), 0, "{}", String::from_utf8_lossy(&err));
        assert_eq!(
            serde_json::from_slice::<Value>(&out).unwrap(),
            json!({ "sent": true, "renamed": true, "hostId": "h-agy", "sessionId": "conv-1", "provider": "Agy", "title": "Via Send", "kind": "chat" })
        );
        let frames2 = rt.block_on(received2).unwrap();
        assert_eq!(serde_json::from_str::<Value>(&frames2[0]).unwrap()["type"], "rename");

        // Bare "/rename" via --send fails cleanly without calling the host.
        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert_eq!(run_send_with(&args(&["--host", "h-agy", "-m", "/rename"]), &plain(), &|| hosts2.clone(), Duration::ZERO, &mut out, &mut err), 1);
        assert!(String::from_utf8(err).unwrap().contains("Give the session a name"));

        // Host refusal propagates cleanly.
        let (port3, _r3) = rt.block_on(ws_rename_host("t-refuse", false, "", "There is no conversation to name yet."));
        let mut target3 = target.clone();
        target3.port = port3;
        target3.token = "t-refuse".into();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert_eq!(run_rename_with(&args(&["--host", "h-agy", "--to", "Too Soon"]), &|| vec![target3.clone()], &mut out, &mut err), 1);
        assert!(String::from_utf8(err).unwrap().contains("There is no conversation to name yet."));

        // Terminal host and old chat revision are refused cleanly.
        let term = host("h-term", "Term", "Agy", "", "", false, false);
        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert_eq!(run_rename_with(&args(&["--host", "h-term", "--to", "Nope"]), &|| vec![term.clone()], &mut out, &mut err), 1);
        assert!(String::from_utf8(err).unwrap().contains("terminal session"));

        let mut old = target;
        old.chat_revision = 4;
        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert_eq!(run_rename_with(&args(&["--host", "h-agy", "--to", "Nope"]), &|| vec![old.clone()], &mut out, &mut err), 1);
        assert!(String::from_utf8(err).unwrap().contains("chat revision 4"));
    }
}
