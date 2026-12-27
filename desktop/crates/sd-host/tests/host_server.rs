//! Runs real hosts (`host_program::serve_with`) in this process against throwaway shells and
//! scripts that speak each CLI's line protocol; nothing here touches the deck's own hosts.
//! Ported from `Tests/HostAttachTests.cs` and `Tests/ChatHostTests.cs`.

#![cfg(windows)]

use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::TcpStream as StdTcpStream;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, mpsc};
use std::time::{Duration, Instant, SystemTime};

use futures_util::{SinkExt, StreamExt};
use sd_host::chat_names::{ChatNameStore, FileChatNames};
use sd_host::chat_stream;
use sd_host::host_program::{Ready, ServeOptions, serve_with};
use sd_host::tcp_peer;
use sd_host::{HostRecord, HostSpec};
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

const CHAT: &str = "chat";
const ID: &str = "chattest0001";

/// One host at a time: each starts children, and the "runs its CLI once" check counts this process's children.
static SERIAL: Mutex<()> = Mutex::new(());

fn pwsh() -> String {
    let seven = r"C:\Program Files\PowerShell\7\pwsh.exe";
    if Path::new(seven).is_file() { seven.to_string() } else { "powershell.exe".to_string() }
}

fn cli(script: &Path) -> String {
    format!("\"{}\" -NoLogo -NoProfile -File \"{}\"", pwsh(), script.display())
}

fn ty(line: &Value) -> &str {
    line["type"].as_str().unwrap_or("")
}

fn said(line: &Value) -> String {
    let content = &line["message"]["content"];
    match content.as_str() {
        Some(text) => text.to_string(),
        None => content[0]["text"].as_str().unwrap_or("").to_string(),
    }
}

/// Terminal output with escape sequences and whitespace taken out: ConPTY draws runs of spaces as cursor moves.
fn plain(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let mut out = String::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            match chars.next() {
                Some('[') => {
                    for c in chars.by_ref() {
                        if ('\x40'..='\x7e').contains(&c) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    while let Some(c) = chars.next() {
                        if c == '\x07' || (c == '\x1b' && chars.next_if_eq(&'\\').is_some()) {
                            break;
                        }
                    }
                }
                _ => {}
            }
        } else if !c.is_whitespace() {
            out.push(c);
        }
    }
    out
}

struct Host {
    dir: tempfile::TempDir,
    ready: Ready,
    done: mpsc::Receiver<i32>,
    code: Option<i32>,
    _serial: MutexGuard<'static, ()>,
}

impl Host {
    fn dir() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("hosts")).unwrap();
        dir
    }

    fn spec(dir: &tempfile::TempDir, command_line: String) -> HostSpec {
        HostSpec {
            id: ID.to_string(),
            command_line,
            cwd: dir.path().to_string_lossy().into_owned(),
            hosts_dir: dir.path().join("hosts").to_string_lossy().into_owned(),
            ring_bytes: 256 * 1024,
            ..HostSpec::default()
        }
    }

    fn start(dir: tempfile::TempDir, spec: HostSpec) -> Host {
        Self::start_with(dir, spec, ServeOptions::default())
    }

    fn start_with(dir: tempfile::TempDir, spec: HostSpec, mut options: ServeOptions) -> Host {
        let serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
        let (ready_tx, ready_rx) = mpsc::channel();
        options.on_ready = Some(Box::new(move |r: &Ready| {
            let _ = ready_tx.send(r.clone());
        }));
        let (done_tx, done) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = done_tx.send(serve_with(spec, options));
        });
        let ready = ready_rx.recv_timeout(Duration::from_secs(20)).expect("the host never said it was ready");
        Host { dir, ready, done, code: None, _serial: serial }
    }

    fn path(&self) -> &Path {
        self.dir.path()
    }

    fn raw_record(&self) -> String {
        std::fs::read_to_string(&self.ready.record_path).unwrap()
    }

    fn record(&self) -> HostRecord {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(r) = std::fs::read_to_string(&self.ready.record_path).ok().and_then(|j| serde_json::from_str(&j).ok()) {
                return r;
            }
            assert!(Instant::now() < deadline, "the host record could not be read");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn record_when(&self, ready: impl Fn(&HostRecord) -> bool) -> HostRecord {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let r = self.record();
            if ready(&r) {
                return r;
            }
            assert!(Instant::now() < deadline, "the record never got there; last status {} in {:?}", r.agent_status, r);
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn attach(&self, after: i64) -> Viewer {
        Viewer::attach(&self.ready, after, false)
    }

    /// The host's own return, once `serve_with` has finished.
    fn ended(&mut self, within: Duration) -> Option<i32> {
        if self.code.is_none() {
            self.code = self.done.recv_timeout(within).ok();
        }
        self.code
    }

    fn post(&self, target: &str, body: &str) -> String {
        let mut tcp = StdTcpStream::connect(("127.0.0.1", self.ready.port)).unwrap();
        tcp.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
        write!(tcp, "POST {target} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", body.len())
            .unwrap();
        let mut answer = String::new();
        let _ = tcp.read_to_string(&mut answer);
        answer.lines().next().unwrap_or("").to_string()
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        // A test that failed part-way leaves its host running: end it, so the next test starts alone.
        if self.code.is_none() && self.done.try_recv().is_err() {
            if let Ok(mut v) = std::panic::catch_unwind(|| Viewer::attach(&self.ready, 0, false)) {
                let _ = v.try_send_frame(r#"{"type":"kill"}"#);
            }
            let _ = self.done.recv_timeout(Duration::from_secs(15));
        }
    }
}

/// A viewer as the deck page is one: scrollback bytes split into lines, live lines kept apart.
struct Viewer {
    rt: tokio::runtime::Runtime,
    ws: WebSocketStream<MaybeTlsStream<TcpStream>>,
    partial: Vec<u8>,
    taken: usize,
    snapshot: Value,
    snapshots: Vec<Value>,
    lines: Vec<Value>,
    raw_lines: Vec<String>,
    output: Vec<u8>,
    live: Vec<Value>,
    titles: Vec<String>,
    catalog: Option<Value>,
    settings: Vec<Value>,
    history: VecDeque<Value>,
    answers: VecDeque<Value>,
    frames: Vec<Value>,
    exit: Option<i64>,
}

impl Viewer {
    fn attach(ready: &Ready, after: i64, passive: bool) -> Viewer {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let url = format!(
            "ws://127.0.0.1:{}/attach?token={}&after={after}{}",
            ready.port,
            ready.token,
            if passive { "&passive=1" } else { "" }
        );
        let (ws, _) = rt
            .block_on(async { tokio::time::timeout(Duration::from_secs(10), tokio_tungstenite::connect_async(url)).await })
            .expect("attach timed out")
            .expect("attach failed");
        let mut v = Viewer {
            rt,
            ws,
            partial: Vec::new(),
            taken: 0,
            snapshot: Value::Null,
            snapshots: Vec::new(),
            lines: Vec::new(),
            raw_lines: Vec::new(),
            output: Vec::new(),
            live: Vec::new(),
            titles: Vec::new(),
            catalog: None,
            settings: Vec::new(),
            history: VecDeque::new(),
            answers: VecDeque::new(),
            frames: Vec::new(),
            exit: None,
        };
        v.read();
        assert_eq!(ty(&v.snapshot), "snapshot");
        v
    }

    fn read(&mut self) {
        let ws = &mut self.ws;
        let next = self.rt.block_on(async { tokio::time::timeout(Duration::from_secs(20), ws.next()).await });
        let message = next.expect("no frame within 20 s").expect("the host closed the socket").expect("the socket failed");
        match message {
            Message::Text(t) => {
                let frame: Value = serde_json::from_str(t.as_str()).unwrap();
                match ty(&frame) {
                    "snapshot" => {
                        self.snapshot = frame.clone();
                        self.snapshots.push(frame);
                    }
                    "sessions" | "resumed" | "renamed" | "commands" => self.answers.push_back(frame),
                    "live" => self.live.push(frame["line"].clone()),
                    "title" => self.titles.push(frame["title"].as_str().unwrap_or("").to_string()),
                    "catalog" => self.catalog = Some(frame),
                    "settings" => self.settings.push(frame),
                    "history" => self.history.push_back(frame),
                    "exit" => self.exit = frame["code"].as_i64(),
                    _ => self.frames.push(frame),
                }
            }
            Message::Binary(b) => {
                self.output.extend_from_slice(&b);
                if self.snapshot["kind"] == CHAT {
                    for &byte in b.iter() {
                        if byte != b'\n' {
                            self.partial.push(byte);
                            continue;
                        }
                        let raw = String::from_utf8(std::mem::take(&mut self.partial)).unwrap();
                        self.lines.push(serde_json::from_str(&raw).unwrap());
                        self.raw_lines.push(raw);
                    }
                }
            }
            Message::Close(_) => panic!("the host closed the socket"),
            _ => {}
        }
    }

    fn pump(&mut self, done: impl Fn(&Viewer) -> bool) {
        while !done(self) {
            self.read();
        }
    }

    /// The lines that arrived since the last call, read until one of them satisfies `done`.
    fn until(&mut self, done: impl Fn(&Value) -> bool) -> Vec<Value> {
        while !self.lines[self.taken..].iter().any(&done) {
            self.read();
        }
        let fresh = self.lines[self.taken..].to_vec();
        self.taken = self.lines.len();
        fresh
    }

    fn next_answer(&mut self) -> Value {
        while self.answers.is_empty() {
            self.read();
        }
        self.answers.pop_front().unwrap()
    }

    fn next_history(&mut self) -> Value {
        while self.history.is_empty() {
            self.read();
        }
        self.history.pop_front().unwrap()
    }

    fn next_frame(&mut self, kind: &str) -> Value {
        loop {
            if let Some(at) = self.frames.iter().position(|f| ty(f) == kind) {
                return self.frames.remove(at);
            }
            self.read();
        }
    }

    fn exited(&mut self) -> i64 {
        while self.exit.is_none() {
            self.read();
        }
        self.exit.unwrap()
    }

    fn try_send_frame(&mut self, json: &str) -> Result<(), String> {
        let message = Message::text(json.to_string());
        self.rt.block_on(self.ws.send(message)).map_err(|e| e.to_string())
    }

    /// A frame of the viewer's own, not typed input: a request the host answers.
    fn send_frame(&mut self, json: &str) {
        self.try_send_frame(json).unwrap();
    }

    fn send(&mut self, lines: &str) {
        self.send_frame(&json!({ "type": "input", "data": format!("{lines}\n") }).to_string());
    }

    fn settings_of(&self) -> (String, String, String) {
        let last = self.settings.last().expect("no settings frame");
        let s = |k: &str| last[k].as_str().unwrap_or("").to_string();
        (s("mode"), s("model"), s("effort"))
    }

    fn being_said(&self) -> String {
        let mut said = String::new();
        for ev in self.live.iter().filter(|l| ty(l) == "stream_event").map(|l| &l["event"]) {
            match ev["type"].as_str() {
                Some("content_block_start" | "message_start") => said.clear(),
                Some("content_block_delta") => said.push_str(ev["delta"]["text"].as_str().unwrap_or("")),
                _ => {}
            }
        }
        said
    }
}

// ---- terminals ----

#[test]
fn a_terminal_hosts_its_child_and_tells_a_viewer_what_it_drew_and_how_it_ended() {
    let dir = Host::dir();
    let spec = HostSpec {
        session_id: "x".into(),
        provider: "Shell".into(),
        title: "probe".into(),
        cols: 120,
        rows: 30,
        ring_bytes: 65536,
        ..Host::spec(&dir, r#"cmd.exe /d /c "ping -n 2 127.0.0.1 >nul & echo hello-host""#.to_string())
    };
    let mut host = Host::start(dir, spec);

    let raw = host.raw_record();
    for field in ["\"Id\": \"chattest0001\"", "\"Protocol\": 4", "\"Kind\": \"\"", "\"RoutingEnv\": \"\"", "\"Title\": \"probe\"", "\"ChatRevision\": 0"] {
        assert!(raw.contains(field), "{field} in {raw}");
    }
    assert!(!raw.contains("HookEvents"), "{raw}");
    let record = host.record();
    assert_eq!((record.port, record.token.as_str()), (host.ready.port, host.ready.token.as_str()));
    assert_eq!((record.host_pid, record.exit_code), (std::process::id(), None));
    assert!(record.child_pid > 0 && record.host_start_ticks > 0);
    assert_eq!(record.token.len(), 32);

    let mut viewer = host.attach(0);
    assert_eq!((viewer.snapshot["cols"].as_i64(), viewer.snapshot["rows"].as_i64()), (Some(120), Some(30)));
    assert_eq!((viewer.snapshot["kind"].as_str(), viewer.snapshot["chat"].as_i64()), (Some(""), Some(0)));
    assert_eq!(viewer.exited(), 0);
    assert!(plain(&viewer.output).contains("hello-host"), "{}", plain(&viewer.output));
    assert_eq!(host.ended(Duration::from_secs(15)), Some(0));
    let record = host.record();
    assert_eq!(record.exit_code, Some(0));
    assert!(record.exited_at.is_some());
}

#[test]
fn a_viewer_learns_the_pty_size_on_attach_and_on_every_resize_and_its_input_reaches_the_child() {
    let dir = Host::dir();
    let spec = HostSpec {
        session_id: "x".into(),
        provider: "Shell".into(),
        cols: 120,
        rows: 30,
        ring_bytes: 65536,
        ..Host::spec(&dir, "cmd.exe /d /q /k".to_string())
    };
    let mut host = Host::start(dir, spec);
    assert_eq!(host.record().protocol, 4);
    let mut viewer = host.attach(0);
    assert_eq!((viewer.snapshot["cols"].as_i64(), viewer.snapshot["rows"].as_i64()), (Some(120), Some(30)));

    viewer.send_frame(r#"{"type":"resize","cols":100,"rows":25}"#);
    let size = viewer.next_frame("size");
    assert_eq!((size["cols"].as_i64(), size["rows"].as_i64()), (Some(100), Some(25)));

    viewer.send_frame(&json!({ "type": "input", "data": "echo typed-in-host\r\ntitle probe-title\r\n" }).to_string());
    viewer.pump(|v| plain(&v.output).contains("typed-in-host") && v.titles.iter().any(|t| t.contains("probe-title")));
    let record = host.record_when(|r| r.title.contains("probe-title"));
    assert!(record.title.contains("probe-title"));

    // One that attaches later is told the size now, and gets the scrollback whole.
    let late = host.attach(0);
    assert_eq!((late.snapshot["cols"].as_i64(), late.snapshot["rows"].as_i64()), (Some(100), Some(25)));
    assert!(late.snapshot["title"].as_str().unwrap().contains("probe-title"));

    viewer.send_frame(r#"{"type":"kill"}"#);
    assert_eq!(viewer.exited(), 1);
    assert_eq!(host.ended(Duration::from_secs(15)), Some(0), "host did not exit after kill");
    assert_eq!(host.record().exit_code, Some(1));
}

#[test]
fn hooks_move_the_status_and_a_hook_with_the_wrong_token_is_refused() {
    let dir = Host::dir();
    let spec = HostSpec {
        session_id: "planned".into(),
        provider: "Claude".into(),
        ..Host::spec(&dir, "cmd.exe /d /q /k rem {SD_HOOK_CMD} --settings {SD_CLAUDE_SETTINGS}".to_string())
    };
    let options = ServeOptions {
        exe_path: Some(r"C:\fake bin\SessionDeck.exe".to_string()),
        routing_env: Some(Box::new(|name: &str| (name == "ANTHROPIC_BASE_URL").then(|| "http://127.0.0.1:8317".to_string()))),
        ..ServeOptions::default()
    };
    let mut host = Host::start_with(dir, spec, options);
    let record = host.record();
    assert_eq!(record.routing_env.as_deref(), Some("ANTHROPIC_BASE_URL=http://127.0.0.1:8317"));
    assert_eq!(record.host_bin, r"C:\fake bin");
    assert_eq!(record.command_line, "cmd.exe /d /q /k rem {SD_HOOK_CMD} --settings {SD_CLAUDE_SETTINGS}");
    assert_eq!(record.agent_status, "");
    let settings = host.path().join("hook-settings").join(format!("{ID}.claude.json"));
    let written = std::fs::read_to_string(&settings).unwrap();
    assert!(written.contains(&format!("'C:/fake bin/SessionDeck.exe' --hook {} {}", host.ready.port, host.ready.token)), "{written}");

    let mut viewer = host.attach(0);
    let token = host.ready.token.clone();
    assert_eq!(host.post("/hook?token=WRONG", r#"{"hook_event_name":"Stop"}"#), "HTTP/1.1 403 Forbidden");
    assert_eq!(host.post("/elsewhere?token=WRONG", "{}"), "HTTP/1.1 403 Forbidden");

    let hook = |host: &Host, target: &str, body: Value| {
        assert_eq!(host.post(&format!("{target}?token={token}"), &body.to_string()), "HTTP/1.1 204 No Content");
    };
    hook(&host, "/hook", json!({ "hook_event_name": "UserPromptSubmit", "session_id": "s-1", "transcript_path": "C:/t/s-1.jsonl" }));
    let record = host.record_when(|r| r.agent_status == "busy");
    assert_eq!((record.session_id.as_str(), record.transcript_path.as_str(), record.last_event.as_str()), ("s-1", "C:/t/s-1.jsonl", "UserPromptSubmit"));
    let told = viewer.next_frame("hook");
    assert_eq!((told["event"].as_str(), told["status"].as_str()), (Some("UserPromptSubmit"), Some("busy")));

    hook(&host, "/hook", json!({ "hook_event_name": "PermissionRequest" }));
    assert_eq!(host.record_when(|r| r.agent_status == "waiting").last_event, "PermissionRequest");
    hook(&host, "/hook", json!({ "hook_event_name": "Stop" }));
    host.record_when(|r| r.agent_status == "idle");

    // A tool that will wake the session by itself: the turn's end is scheduled, not idle.
    hook(&host, "/hook", json!({ "hook_event_name": "PreToolUse", "tool_name": "CronCreate" }));
    let record = host.record_when(|r| r.agent_status == "busy");
    assert_eq!((record.last_tool.as_str(), record.pending), ("CronCreate", true));
    hook(&host, "/hook", json!({ "hook_event_name": "PostToolUse", "tool_name": "Read" }));
    hook(&host, "/hook", json!({ "hook_event_name": "Stop" }));
    let record = host.record_when(|r| r.agent_status == "scheduled");
    assert_eq!((record.last_event.as_str(), record.last_tool.as_str()), ("Stop", "CronCreate"));

    // A subagent's events say nothing of the session's own turn.
    hook(&host, "/hook", json!({ "hook_event_name": "UserPromptSubmit", "agent_id": "sub-1", "session_id": "elsewhere" }));
    // The event named in the path, as agy's forwarder names it.
    hook(&host, "/hook/PreInvocation", json!({ "conversationId": "c-1", "modelName": "some-model" }));
    let record = host.record_when(|r| r.agent_status == "busy");
    assert_eq!((record.session_id.as_str(), record.model.as_str(), record.last_event.as_str()), ("c-1", "some-model", "PreInvocation"));
    assert!(record.child_conversations.is_empty());

    viewer.send_frame(r#"{"type":"kill"}"#);
    viewer.exited();
    assert_eq!(host.ended(Duration::from_secs(15)), Some(0));
    assert!(!settings.exists(), "the hook settings outlived the host");
}

#[test]
fn an_agy_terminal_gets_a_hooks_folder_of_its_own_and_starts_idle() {
    let dir = Host::dir();
    let spec = HostSpec {
        session_id: "x".into(),
        provider: "Agy".into(),
        ..Host::spec(&dir, "cmd.exe /d /q /k rem --add-dir \"{SD_AGY_HOOKS_DIR}\"".to_string())
    };
    let mut host = Host::start(dir, spec);
    let record = host.record();
    assert_eq!(record.agent_status, "idle");
    assert_eq!(record.status_at, Some(record.started_at));
    let folder = host.path().join("hook-settings").join(format!("{ID}.agy"));
    let hooks = std::fs::read_to_string(folder.join(".agents").join("hooks.json")).unwrap();
    assert!(hooks.contains(&format!("/hook/Stop?token={}", host.ready.token)), "{hooks}");
    let mut viewer = host.attach(0);
    viewer.send_frame(r#"{"type":"kill"}"#);
    viewer.exited();
    assert_eq!(host.ended(Duration::from_secs(15)), Some(0));
    assert!(!folder.exists(), "the agy hooks folder outlived the host");
}

// ---- chats: a stand-in for the Claude CLI ----

// Each message gets a turn: the session line, the message echoed, a token delta, a reply, the result.
// "ask" stops at a permission request, "mcp" at a request only the host can answer, "quit" ends the process.
// It answers the host's initialize and get_settings, and takes an effort change.
const FAKE_CLI: &str = r##"
[Console]::InputEncoding = [Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false)
$out = [Console]::Out
$session = if ($args.Count -gt 0) { $args[0] } else { 'live-session' }
if ($session -like 'dead*') { $out.WriteLine('{"type":"result","subtype":"error_during_execution","is_error":true,"errors":["No conversation found"]}'); [Console]::Error.WriteLine("No conversation found with session ID: $session"); exit 1 }
$out.WriteLine('a line that is not part of the protocol')
$effort = 'high'
$mode = 'default'
while ($null -ne ($line = [Console]::In.ReadLine())) {
    $m = $line | ConvertFrom-Json
    if ($m.type -eq 'user') {
        $text = $m.message.content
        $content = $text
        if ($text -isnot [string]) { $text = 'an image' }
        $out.WriteLine('{"type":"system","subtype":"init","session_id":"' + $session + '","model":"fake-model","permissionMode":"' + $mode + '"}')
        if ($text -like 'h*') { $out.WriteLine('{"type":"system","subtype":"session_title_changed","title":"named by the cli"}') }
        $out.WriteLine((@{ type = 'user'; isReplay = $true; message = @{ role = 'user'; content = $content } } | ConvertTo-Json -Compress -Depth 8))
        if ($text -eq 'quit') { [Console]::Error.WriteLine('fake cli: told to quit'); exit 3 }
        if ($text -eq 'ask') { $out.WriteLine('{"type":"control_request","request_id":"r1","request":{"subtype":"can_use_tool","tool_name":"Write","input":{},"tool_use_id":"t1"}}'); continue }
        if ($text -eq 'mcp') { $out.WriteLine('{"type":"control_request","request_id":"m1","request":{"subtype":"mcp_message"}}'); continue }
        if ($text -eq 'stall') {
            $out.WriteLine('{"type":"stream_event","event":{"type":"message_start"}}')
            $out.WriteLine('{"type":"stream_event","event":{"type":"content_block_start","index":0,"content_block":{"type":"text"}}}')
            $out.WriteLine('{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"half "}}}')
            $out.WriteLine('{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"said"}}}')
            continue
        }
        $out.WriteLine('{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"echo"}}}')
        $said = if ($text -eq 'who') { "i am $session" } elseif ($text -eq 'args') { "args: $($args -join ' ')" } else { "echo: $text" }
        $out.WriteLine((@{ type = 'assistant'; message = @{ role = 'assistant'; content = @(@{ type = 'text'; text = $said }) } } | ConvertTo-Json -Compress -Depth 6))
        $out.WriteLine('{"type":"result","subtype":"success","is_error":false}')
    }
    elseif ($m.type -eq 'control_request') {
        $id = $m.request_id
        if ($m.request.subtype -eq 'initialize') { $out.WriteLine('{"type":"control_response","response":{"subtype":"success","request_id":"' + $id + '","response":{"current_permission_mode":"default","models":[{"value":"fake","resolvedModel":"fake-model","displayName":"Fake","description":"","supportedEffortLevels":["low","high"]}],"commands":[{"name":"compact","description":"Summarize","argumentHint":""}]}}}') }
        elseif ($m.request.subtype -eq 'get_settings') { $out.WriteLine('{"type":"control_response","response":{"subtype":"success","request_id":"' + $id + '","response":{"applied":{"model":"fake-model","effort":"' + $effort + '"}}}}') }
        elseif ($m.request.subtype -eq 'set_permission_mode') { $mode = $m.request.mode; $out.WriteLine('{"type":"control_response","response":{"subtype":"success","request_id":"' + $id + '","response":{"mode":"' + $mode + '"}}}') }
        elseif ($m.request.subtype -eq 'apply_flag_settings') { $effort = $m.request.settings.effortLevel; $out.WriteLine('{"type":"control_response","response":{"subtype":"success","request_id":"' + $id + '"}}') }
        elseif ($m.request.subtype -eq 'interrupt') {
            $out.WriteLine('{"type":"control_response","response":{"subtype":"success","request_id":"' + $id + '"}}')
            $out.WriteLine('{"type":"user","message":{"role":"user","content":[{"type":"text","text":"[Request interrupted by user]"}]}}')
            $out.WriteLine('{"type":"result","subtype":"error_during_execution","is_error":true}')
        }
        elseif ($m.request.subtype -eq 'rename_session') {
            if ($m.request.title -eq 'taken') { $out.WriteLine('{"type":"control_response","response":{"subtype":"error","request_id":"' + $id + '","error":"that name is taken"}}') }
            else {
                $out.WriteLine((@{ type = 'system'; subtype = 'session_title_changed'; title = "$($m.request.title) [$($m.request.source) $($m.request.session_id)]" } | ConvertTo-Json -Compress))
                $out.WriteLine('{"type":"control_response","response":{"subtype":"success","request_id":"' + $id + '"}}')
            }
        }
        elseif ($m.request.subtype -eq 'set_cwd') { $out.WriteLine('{"type":"control_response","response":{"subtype":"success","request_id":"' + $id + '","response":{"cwd":"C:\\resolved"}}}') }
        elseif ($m.request.subtype -eq 'side_question') { $out.WriteLine('{"type":"control_response","response":{"subtype":"success","request_id":"' + $id + '","response":{"response":"forty-two","refusal_fallback":{"content":"careful"}}}}') }
        elseif ($m.request.subtype -eq 'reload_plugins') { $out.WriteLine('{"type":"control_response","response":{"subtype":"success","request_id":"' + $id + '","response":{"commands":[{"name":"compact","description":"Summarize it all","argumentHint":""},{"name":"fresh","description":"New","argumentHint":""}]}}}') }
        else { $out.WriteLine('{"type":"control_response","response":{"subtype":"error","request_id":"' + $id + '","error":"not here: ' + $m.request.subtype + '"}}') }
    }
    elseif ($m.type -eq 'control_response') {
        $out.WriteLine($line)
        $out.WriteLine((@{ type = 'assistant'; message = @{ role = 'assistant'; content = @(@{ type = 'text'; text = "answered $($m.response.request_id): $($m.response.subtype)" }) } } | ConvertTo-Json -Compress -Depth 6))
        $out.WriteLine('{"type":"result","subtype":"success","is_error":false}')
    }
}
"##;

const OPEN: &str = "aaaaaaaa-1111-4111-8111-111111111111";
const BEES: &str = "bbbbbbbb-2222-4222-8222-222222222222";
const DEAD: &str = "deadbeef-3333-4333-8333-333333333333";

fn script(dir: &tempfile::TempDir, name: &str, body: &str) -> PathBuf {
    let path = dir.path().join(name);
    std::fs::write(&path, body).unwrap();
    path
}

fn claude_chat(dir: &tempfile::TempDir, command_line: String) -> HostSpec {
    HostSpec { session_id: "live-session".into(), provider: "Claude".into(), kind: CHAT.into(), ..Host::spec(dir, command_line) }
}

#[test]
fn a_chat_host_carries_a_conversation_between_a_viewer_and_the_cli() {
    let dir = Host::dir();
    let fake = script(&dir, "fake-cli.ps1", FAKE_CLI);
    let transcript = dir.path().join("transcript.jsonl");
    let long = r#"{"type":"user","uuid":"u-old","message":{"role":"user","content":"OLD"}}"#.replace("OLD", &"o".repeat(300 * 1024));
    std::fs::write(
        &transcript,
        [
            long.as_str(),
            r#"{"type":"user","uuid":"u-0","message":{"role":"user","content":"said long before"}}"#,
            r#"{"type":"user","uuid":"u-1","message":{"role":"user","content":"said before the restart"}}"#,
            r#"{"type":"assistant","uuid":"u-2","message":{"role":"assistant","content":[{"type":"text","text":"answered before the restart"}]}}"#,
            "",
        ]
        .join("\r\n"),
    )
    .unwrap();
    let transcript = transcript.to_string_lossy().into_owned();
    let spec = HostSpec {
        session_id: "planned-session".into(),
        history_path: transcript.clone(),
        // As a restart hands a session on: it was planning, at medium effort.
        restore_mode: "plan".into(),
        restore_effort: "medium".into(),
        ..claude_chat(&dir, cli(&fake))
    };
    let mut host = Host::start(dir, spec);

    let record = host.record();
    assert_eq!(
        (record.kind.as_str(), record.agent_status.as_str(), record.transcript_path.as_str(), record.session_id.as_str()),
        (CHAT, "idle", transcript.as_str(), "planned-session")
    );
    assert!(record.is_chat());
    assert_eq!(record.chat_revision, 11);

    let mut viewer = host.attach(0);
    assert_eq!(viewer.snapshot["kind"], CHAT);
    assert_eq!((viewer.snapshot["chat"].as_i64(), viewer.snapshot["session"].as_str()), (Some(11), Some("planned-session")));
    assert_eq!(viewer.snapshot["earlier"], true);
    let first = viewer.until(|l| ty(l) == "host");
    assert_eq!(first.iter().map(ty).collect::<Vec<_>>(), ["user", "user", "assistant", "host"]);
    assert_eq!(first[1]["history"], true);
    assert_eq!(first[1]["message"]["content"], "said before the restart");
    assert_eq!(first[3]["text"], "a line that is not part of the protocol");

    // The session comes back planning at medium effort: the host put both back before any viewer asked.
    viewer.pump(|v| v.catalog.is_some() && v.settings.iter().any(|f| f["effort"] == "medium" && f["mode"] == "plan"));
    let catalog = viewer.catalog.clone().unwrap();
    assert_eq!(catalog["models"][0]["value"], "fake");
    assert_eq!(catalog["commands"][0]["name"], "compact");
    assert_eq!(viewer.settings_of(), ("plan".into(), "fake-model".into(), "medium".into()));
    assert!(viewer.live.iter().all(|l| ty(l) == "control_response"), "{:?}", viewer.live);
    viewer.live.clear();
    let record = host.record_when(|r| r.effort == "medium");
    assert_eq!((record.permission_mode.as_str(), record.effort.as_str()), ("plan", "medium"));

    // Earlier conversation is paged from the transcript: before a place in the file, or before a message known only by its uuid.
    let second = first[1]["at"].as_i64().unwrap();
    viewer.send_frame(&format!(r#"{{"type":"history","request":"q1","before":{second},"uuid":"u-1"}}"#));
    let page = viewer.next_history();
    assert_eq!(page["request"], "q1");
    let contents: Vec<&str> = page["lines"].as_array().unwrap().iter().map(|l| l["message"]["content"].as_str().unwrap()).collect();
    assert_eq!(contents, ["said long before"]);
    // The page stops short of the long message before it, and says where to go on from.
    assert_eq!(page["next"].as_i64(), first[0]["at"].as_i64());
    viewer.send_frame(r#"{"type":"history","request":"q2","uuid":"u-2"}"#);
    let page = viewer.next_history();
    let uuids: Vec<&str> = page["lines"].as_array().unwrap().iter().map(|l| l["uuid"].as_str().unwrap()).collect();
    assert_eq!(uuids, ["u-0", "u-1"]);
    viewer.send_frame(r#"{"type":"history","request":"q3","uuid":"no-such-message"}"#);
    let page = viewer.next_history();
    assert_eq!((page["request"].as_str(), page["lines"].as_array().unwrap().len()), (Some("q3"), 0));

    viewer.send(&chat_stream::user_line("héllo wörld"));
    let turn = viewer.until(|l| ty(l) == "result");
    assert_eq!(turn.iter().map(ty).collect::<Vec<_>>(), ["user", "assistant", "result"]);
    assert_eq!(turn[0]["message"]["content"], "héllo wörld");
    assert_eq!(said(&turn[1]), "echo: héllo wörld");
    assert_eq!(viewer.live.iter().map(ty).collect::<Vec<_>>(), ["system", "system", "stream_event"]);
    let record = host.record();
    assert_eq!(
        (record.agent_status.as_str(), record.session_id.as_str(), record.model.as_str(), record.title.as_str(), record.last_event.as_str()),
        ("idle", "live-session", "fake-model", "named by the cli", "Stop")
    );
    assert_eq!(viewer.titles, ["named by the cli"]);

    viewer.send(&format!("this is not json\n{}", chat_stream::user_line("ask")));
    let asked = viewer.until(|l| ty(l) == "control_request");
    assert_eq!(asked.iter().map(ty).collect::<Vec<_>>(), ["user", "control_request"]);
    assert_eq!(asked[0]["message"]["content"], "ask");
    let record = host.record_when(|r| r.agent_status == "waiting");
    assert_eq!((record.last_tool.as_str(), record.last_event.as_str()), ("Write", "PermissionRequest"));

    viewer.send(r#"{"type":"control_response","response":{"subtype":"success","request_id":"r1","response":{"behavior":"allow","updatedInput":{}}}}"#);
    let allowed = viewer.until(|l| ty(l) == "result");
    assert_eq!(allowed.iter().map(ty).collect::<Vec<_>>(), ["control_response", "assistant", "result"]);
    assert_eq!(said(&allowed[1]), "answered r1: success");
    host.record_when(|r| r.agent_status == "idle");

    viewer.send(&chat_stream::user_line("mcp"));
    let declined = viewer.until(|l| ty(l) == "result");
    let answers: Vec<String> = declined.iter().filter(|l| ty(l) == "assistant").map(said).collect();
    assert_eq!(answers, ["answered m1: error"]);

    {
        let mut late = host.attach(0);
        late.pump(|v| v.lines.iter().filter(|l| ty(l) == "result").count() == 3);
        let replay = late.until(|l| ty(l) == "result");
        assert_eq!(viewer.raw_lines, late.raw_lines);
        assert!(!replay.iter().any(|l| ty(l) == "stream_event" || ty(l) == "system"));
        // What the CLI offers and what is in force reach a viewer that was not there when the CLI said so.
        late.pump(|v| v.catalog.is_some() && !v.settings.is_empty());
        assert_eq!(late.catalog.as_ref().unwrap()["models"][0]["value"], "fake");
        assert_eq!(late.settings_of(), ("plan".into(), "fake-model".into(), "medium".into()));
        assert!(late.live.is_empty());
    }

    // A viewer changes the effort: the CLI's bare "done" is followed by the host asking what is in force and telling every viewer.
    viewer.send(r#"{"type":"control_request","request_id":"sd-set-1","request":{"subtype":"apply_flag_settings","settings":{"effortLevel":"low"}}}"#);
    viewer.pump(|v| v.settings.iter().any(|f| f["effort"] == "low"));
    assert_eq!(viewer.settings_of(), ("plan".into(), "fake-model".into(), "low".into()));
    assert_eq!(host.record_when(|r| r.effort == "low").effort, "low");
    assert_eq!(viewer.live.last().unwrap()["response"]["request_id"], "sd-set-1");

    // A pasted image goes to the CLI whole and into the scrollback without its bytes.
    let image = "Q".repeat(20000);
    viewer.send(
        &r#"{"type":"user","message":{"role":"user","content":[{"type":"text","text":"look"},{"type":"image","source":{"type":"base64","media_type":"image/png","data":"DATA"}}]},"parent_tool_use_id":null,"session_id":""}"#
            .replace("DATA", &image),
    );
    let pasted = viewer.until(|l| ty(l) == "result");
    let source = &pasted[0]["message"]["content"][1]["source"];
    assert_eq!((source["data"].as_str(), source["omitted"].as_i64()), (Some(""), Some(20000)));
    assert_eq!(said(&pasted[1]), "echo: an image");

    viewer.send(&chat_stream::user_line("quit"));
    let last = viewer.until(|l| ty(l) == "host");
    let end = last.last().unwrap();
    assert_eq!((end["subtype"].as_str(), end["text"].as_str()), (Some("stderr"), Some("fake cli: told to quit")));
    assert_eq!(viewer.exited(), 3);
    assert_eq!(host.ended(Duration::from_secs(15)), Some(0), "host did not exit after its child did");
    assert_eq!(host.record().exit_code, Some(3));
}

#[test]
fn every_viewer_shows_the_same_whenever_it_attached() {
    let dir = Host::dir();
    let fake = script(&dir, "fake-claude.ps1", FAKE_CLI);
    let spec = claude_chat(&dir, format!("{} live-session", cli(&fake)));
    let mut host = Host::start(dir, spec);
    let record = host.record_when(|r| r.child_pid > 0);
    let mut watching = host.attach(0);
    assert_eq!(watching.snapshot["chat"].as_i64(), Some(record.chat_revision as i64));
    watching.send(&chat_stream::user_line("stall"));
    watching.pump(|v| v.live.iter().filter(|l| ty(l) == "stream_event").count() >= 4);
    assert_eq!(watching.being_said(), "half said");

    // One that attaches while the reply is being said is told all of it so far, once, after the scrollback.
    let mut late = host.attach(0);
    late.send_frame(r#"{"type":"sessions","request":"s1"}"#);
    late.next_answer();
    let kinds: Vec<&str> = late.live.iter().map(|l| l["event"]["type"].as_str().unwrap_or("")).collect();
    assert_eq!(kinds, ["content_block_start", "content_block_delta"]);
    assert_eq!(late.being_said(), "half said");
    assert_eq!(watching.raw_lines, late.raw_lines);

    // The turn is interrupted with the reply never finished: it is kept as far as it got, ahead of the end.
    watching.send(r#"{"type":"control_request","request_id":"i1","request":{"subtype":"interrupt"}}"#);
    let all = watching.until(|l| ty(l) == "result");
    let end = &all[all.len() - 3..];
    assert_eq!(end.iter().map(ty).collect::<Vec<_>>(), ["assistant", "user", "result"]);
    assert_eq!((said(&end[0]).as_str(), end[0]["partial"].as_bool()), ("half said", Some(true)));
    late.until(|l| ty(l) == "result");
    let mut after = host.attach(0);
    after.until(|l| ty(l) == "result");
    after.send_frame(r#"{"type":"sessions","request":"s2"}"#);
    after.next_answer();
    assert_eq!(watching.raw_lines, late.raw_lines);
    assert_eq!(watching.raw_lines, after.raw_lines);
    assert!(after.live.is_empty());

    watching.send_frame(r#"{"type":"kill"}"#);
    watching.exited();
    assert_eq!(host.ended(Duration::from_secs(15)), Some(0), "host did not exit after it was told to end");
}

#[test]
fn what_was_being_said_when_a_session_is_ended_is_kept() {
    let dir = Host::dir();
    let fake = script(&dir, "fake-claude.ps1", FAKE_CLI);
    let spec = claude_chat(&dir, format!("{} live-session", cli(&fake)));
    let mut host = Host::start(dir, spec);
    host.record_when(|r| r.child_pid > 0);
    let mut viewer = host.attach(0);
    viewer.send(&chat_stream::user_line("stall"));
    viewer.pump(|v| v.live.iter().filter(|l| ty(l) == "stream_event").count() >= 4);
    viewer.send_frame(r#"{"type":"kill"}"#);
    viewer.exited();
    let cut = viewer.lines.iter().rev().find(|l| ty(l) == "assistant").unwrap();
    assert_eq!((said(cut).as_str(), cut["partial"].as_bool()), ("half said", Some(true)));
    assert_eq!(host.ended(Duration::from_secs(15)), Some(0), "host did not exit after it was told to end");
    assert!(host.record().exit_code.is_some());
}

#[test]
fn a_rename_is_asked_of_the_cli_by_its_own_request_and_is_never_a_message() {
    let dir = Host::dir();
    let fake = script(&dir, "fake-cli.ps1", FAKE_CLI);
    let transcript = dir.path().join("transcript.jsonl");
    std::fs::write(&transcript, "{\"type\":\"user\",\"uuid\":\"u-1\",\"message\":{\"role\":\"user\",\"content\":\"said before\"}}\n").unwrap();
    let spec = HostSpec {
        session_id: "planned-session".into(),
        history_path: transcript.to_string_lossy().into_owned(),
        ..claude_chat(&dir, cli(&fake))
    };
    let mut host = Host::start(dir, spec);
    let mut viewer = host.attach(0);
    viewer.until(|l| ty(l) == "host");
    viewer.pump(|v| v.catalog.is_some());
    let lines = viewer.lines.len();

    viewer.send_frame("{\"type\":\"rename\",\"request\":\"n1\",\"name\":\"  ship\\n  the thing  \"}");
    let done = viewer.next_answer();
    // The name told back is the one the CLI gave, which the stand-in marks with who it was asked as and for which session.
    const NAMED: &str = "ship the thing [host planned-session]";
    assert_eq!(
        (ty(&done), done["request"].as_str(), done["ok"].as_bool(), done["name"].as_str()),
        ("renamed", Some("n1"), Some(true), Some(NAMED))
    );
    assert_eq!(viewer.titles.last().map(String::as_str), Some(NAMED));
    assert_eq!(host.record_when(|r| r.title == NAMED).agent_status, "idle");

    viewer.send_frame(r#"{"type":"rename","request":"n2","name":"taken"}"#);
    let refused = viewer.next_answer();
    assert_eq!(
        (ty(&refused), refused["request"].as_str(), refused["ok"].as_bool(), refused["error"].as_str()),
        ("renamed", Some("n2"), Some(false), Some("that name is taken"))
    );
    viewer.send_frame("{\"type\":\"rename\",\"request\":\"n3\",\"name\":\" \\n \"}");
    let blank = viewer.next_answer();
    assert_eq!(
        (blank["request"].as_str(), blank["ok"].as_bool(), blank["error"].as_str()),
        (Some("n3"), Some(false), Some("Give the session a name: /rename <name>"))
    );
    assert_eq!(host.record().title, NAMED);

    // Nothing was typed to the CLI and nothing joined the conversation: the next message is the first turn.
    assert_eq!(viewer.lines.len(), lines);
    assert!(!viewer.live.iter().any(|l| ty(l) == "control_response"
        && l["response"]["request_id"].as_str().unwrap_or("").starts_with(chat_stream::RENAME_PREFIX)));
    viewer.send(&chat_stream::user_line("after the rename"));
    let turn = viewer.until(|l| ty(l) == "result");
    assert_eq!(turn.iter().map(ty).collect::<Vec<_>>(), ["user", "assistant", "result"]);
    assert_eq!((said(&turn[0]), said(&turn[1])), ("after the rename".into(), "echo: after the rename".into()));

    viewer.send_frame(r#"{"type":"kill"}"#);
    viewer.exited();
    assert_eq!(host.ended(Duration::from_secs(15)), Some(0), "host did not exit after it was told to end");
}

#[test]
fn a_claude_chat_answers_the_host_s_own_requests_to_the_viewer_that_asked() {
    let dir = Host::dir();
    let fake = script(&dir, "fake-cli.ps1", FAKE_CLI);
    let spec = claude_chat(&dir, cli(&fake));
    let mut host = Host::start(dir, spec);
    let mut viewer = host.attach(0);
    let mut other = host.attach(0);
    viewer.until(|l| ty(l) == "host");
    viewer.pump(|v| v.catalog.is_some());

    // /cd: the CLI's own folder, which the record follows.
    viewer.send_frame(r#"{"type":"set_cwd","request":"c1","path":"elsewhere"}"#);
    let moved = viewer.next_frame("cwd_changed");
    assert_eq!((moved["request"].as_str(), moved["ok"].as_bool(), moved["cwd"].as_str()), (Some("c1"), Some(true), Some(r"C:\resolved")));
    assert_eq!(host.record_when(|r| r.cwd == r"C:\resolved").cwd, r"C:\resolved");
    viewer.send_frame(r#"{"type":"set_cwd","request":"c2","path":""}"#);
    assert_eq!(viewer.next_frame("cwd_changed")["error"], "Usage: /cd <directory>");

    // /btw: a side question, its refusal note ahead of the answer.
    viewer.send_frame(r#"{"type":"btw","request":"b1","question":"why?","history":[{"question":"q","response":"r"}]}"#);
    let answer = viewer.next_frame("btw_answer");
    assert_eq!((answer["ok"].as_bool(), answer["question"].as_str(), answer["response"].as_str()), (Some(true), Some("why?"), Some("⚠ careful\n\nforty-two")));

    // Skills read again: the difference worked out, and every viewer gets the new catalog.
    viewer.send_frame(r#"{"type":"commands","request":"k1"}"#);
    let commands = viewer.next_answer();
    assert_eq!((commands["ok"].as_bool(), commands["count"].as_i64()), (Some(true), Some(2)));
    assert_eq!(commands["added"], json!(["fresh"]));
    assert_eq!(commands["removed"], json!([]));
    assert_eq!(commands["changed"], json!(["compact"]));
    other.pump(|v| v.catalog.as_ref().is_some_and(|c| c["commands"].as_array().is_some_and(|a| a.len() == 2)));

    // An MCP status the CLI cannot give, refused with its reason; an action it does not know, refused by the host.
    viewer.send_frame(r#"{"type":"mcp","request":"m1"}"#);
    let mcp = viewer.next_frame("mcp");
    assert_eq!((mcp["request"].as_str(), mcp["ok"].as_bool(), mcp["error"].as_str()), (Some("m1"), Some(false), Some("not here: mcp_status")));
    viewer.send_frame(r#"{"type":"mcp","request":"m2","action":"explode"}"#);
    assert_eq!(viewer.next_frame("mcp")["error"], "Unsupported MCP action: explode");

    // Rewinding needs a message, and forking is not a Claude chat's.
    viewer.send_frame(r#"{"type":"rewind","request":"w1","dryRun":true}"#);
    let rewound = viewer.next_frame("rewound");
    assert_eq!((rewound["dryRun"].as_bool(), rewound["error"].as_str()), (Some(true), Some("No message id to rewind to.")));
    viewer.send_frame(r#"{"type":"fork","request":"f1"}"#);
    assert_eq!(viewer.next_frame("forked")["error"], "Claude chats do not support in-session forking yet.");
    viewer.send_frame(r#"{"type":"task_action","request":"t1","action":"nonsense"}"#);
    assert_eq!(viewer.next_frame("task_result")["error"], "Invalid task action.");
    viewer.send_frame(r#"{"type":"task_action","request":"t2","action":"stop","taskId":"bg-1"}"#);
    let stopped = viewer.next_frame("task_result");
    assert_eq!((stopped["ok"].as_bool(), stopped["taskId"].as_str(), stopped["error"].as_str()), (Some(false), Some("bg-1"), Some("not here: stop_task")));
    assert!(!other.frames.iter().any(|f| ty(f) == "task_result" || ty(f) == "cwd_changed"));

    viewer.send_frame(r#"{"type":"kill"}"#);
    viewer.exited();
    assert_eq!(host.ended(Duration::from_secs(15)), Some(0));
    assert_eq!(other.exited(), viewer.exit.unwrap());
}

#[test]
fn a_claude_chat_host_runs_its_cli_once() {
    let dir = Host::dir();
    let fake = script(&dir, "fake-cli.ps1", FAKE_CLI);
    let transcript = dir.path().join("transcript.jsonl");
    std::fs::write(&transcript, "{\"type\":\"user\",\"uuid\":\"u-1\",\"message\":{\"role\":\"user\",\"content\":\"said before\"}}\n").unwrap();
    let spec = HostSpec {
        session_id: "planned-session".into(),
        history_path: transcript.to_string_lossy().into_owned(),
        ..claude_chat(&dir, cli(&fake))
    };
    let mut host = Host::start(dir, spec);
    let record = host.record();
    let mut viewer = host.attach(0);
    viewer.until(|l| ty(l) == "host");

    // Everything the host started, but the console windows Windows gives a console program.
    let me = std::process::id();
    let started: Vec<u32> = tcp_peer::build_process_table()
        .into_iter()
        .filter(|(_, (parent, name))| *parent == me && !name.to_ascii_lowercase().starts_with("conhost"))
        .map(|(pid, _)| pid)
        .collect();
    assert_eq!(started, [record.child_pid]);

    viewer.send_frame(r#"{"type":"kill"}"#);
    viewer.exited();
    assert_eq!(host.ended(Duration::from_secs(15)), Some(0), "host did not exit after it was told to end");
}

fn moving_names_the_model_unless_the_launcher_does(launcher_names_the_model: bool, added: &str) {
    let dir = Host::dir();
    let fake = script(&dir, "fake-cli.ps1", FAKE_CLI);
    let open = dir.path().join(format!("{OPEN}.jsonl"));
    let bees = dir.path().join(format!("{BEES}.jsonl"));
    std::fs::write(&open, "{\"type\":\"user\",\"uuid\":\"a-1\",\"message\":{\"role\":\"user\",\"content\":\"said in the open one\"}}\n").unwrap();
    std::fs::write(&bees, "{\"type\":\"user\",\"uuid\":\"b-1\",\"message\":{\"role\":\"user\",\"content\":\"tell me about bees\"}}\n").unwrap();
    let command = cli(&fake);
    let spec = HostSpec {
        session_id: OPEN.into(),
        history_path: open.to_string_lossy().into_owned(),
        chat_resume_command: format!("{command} {}", sd_host::chat_frames::SESSION_PLACEHOLDER),
        chat_model_fixed: launcher_names_the_model,
        ..claude_chat(&dir, format!("{command} {OPEN}"))
    };
    let mut host = Host::start(dir, spec);
    let mut viewer = host.attach(0);
    viewer.until(|l| ty(l) == "host");
    viewer.send(&chat_stream::user_line("hello"));
    viewer.until(|l| ty(l) == "result");
    host.record_when(|r| r.model == "fake-model" && r.agent_status == "idle");

    viewer.send_frame(&format!(r#"{{"type":"resume","request":"r1","session":"{BEES}"}}"#));
    viewer.pump(|v| v.snapshots.len() > 1);
    host.record_when(|r| r.session_id == BEES);
    viewer.send(&chat_stream::user_line("args"));
    let told = viewer.until(|l| ty(l) == "assistant");
    let last = told.iter().rev().find(|l| ty(l) == "assistant").unwrap();
    assert_eq!(said(last), format!("args: {BEES}{added}"));

    viewer.send_frame(r#"{"type":"kill"}"#);
    viewer.exited();
    assert_eq!(host.ended(Duration::from_secs(15)), Some(0), "host did not exit after it was told to end");
}

#[test]
fn moving_to_another_conversation_names_the_model() {
    moving_names_the_model_unless_the_launcher_does(false, " --model fake-model");
}

#[test]
fn moving_to_another_conversation_leaves_the_model_to_a_launcher_that_names_it() {
    moving_names_the_model_unless_the_launcher_does(true, "");
}

fn transcript_at(dir: &Path, id: &str, written: SystemTime, lines: &[&str]) -> PathBuf {
    let path = dir.join(format!("{id}.jsonl"));
    std::fs::write(&path, lines.iter().map(|l| format!("{l}\r\n")).collect::<String>()).unwrap();
    std::fs::File::options().write(true).open(&path).unwrap().set_modified(written).unwrap();
    path
}

#[test]
fn a_chat_moves_to_another_conversation_in_its_folder_and_a_pick_that_fails_brings_the_last_one_back() {
    let dir = Host::dir();
    let fake = script(&dir, "fake-cli.ps1", FAKE_CLI);
    let t0 = SystemTime::now() - Duration::from_secs(3600);
    let minutes = |m: u64| t0 + Duration::from_secs(60 * m);
    let open = transcript_at(dir.path(), OPEN, minutes(3), &[r#"{"type":"user","uuid":"a-1","message":{"role":"user","content":"said in the open one"}}"#]);
    let bees = transcript_at(
        dir.path(),
        BEES,
        minutes(2),
        &[
            r#"{"type":"user","uuid":"b-1","message":{"role":"user","content":"tell me about bees"}}"#,
            r#"{"type":"assistant","uuid":"b-2","message":{"role":"assistant","content":[{"type":"text","text":"they hum"}]}}"#,
            r#"{"type":"custom-title","customTitle":"Bees"}"#,
        ],
    );
    transcript_at(dir.path(), DEAD, minutes(1), &[r#"{"type":"user","uuid":"d-1","message":{"role":"user","content":"this one will not come up"}}"#]);
    let command = cli(&fake);
    let spec = HostSpec {
        session_id: OPEN.into(),
        history_path: open.to_string_lossy().into_owned(),
        chat_resume_command: format!("{command} {}", sd_host::chat_frames::SESSION_PLACEHOLDER),
        restore_mode: "plan".into(),
        ..claude_chat(&dir, format!("{command} {OPEN}"))
    };
    let mut host = Host::start(dir, spec);
    let record = host.record();
    let first_child = record.child_pid;
    let mut viewer = host.attach(0);
    assert_eq!(
        (viewer.snapshot["epoch"].as_i64(), viewer.snapshot["cut"].as_bool(), viewer.snapshot["session"].as_str()),
        (Some(0), Some(false), Some(OPEN))
    );
    let before = viewer.until(|l| ty(l) == "host");
    assert_eq!(said(&before[0]), "said in the open one");
    viewer.send(r#"{"type":"control_request","request_id":"sd-set-1","request":{"subtype":"apply_flag_settings","settings":{"effortLevel":"low"}}}"#);
    viewer.pump(|v| v.settings.iter().any(|f| f["effort"] == "low" && f["mode"] == "plan"));
    host.record_when(|r| r.effort == "low" && r.model == "fake-model");

    // What there is to move to: every conversation in the folder but the one open here, newest first, by name.
    viewer.send_frame(r#"{"type":"sessions","request":"s1"}"#);
    let list = viewer.next_answer();
    assert_eq!((ty(&list), list["request"].as_str(), list["current"].as_str()), ("sessions", Some("s1"), Some(OPEN)));
    let listed: Vec<(&str, &str)> =
        list["sessions"].as_array().unwrap().iter().map(|e| (e["id"].as_str().unwrap(), e["title"].as_str().unwrap())).collect();
    assert_eq!(listed, [(BEES, "Bees"), (DEAD, "this one will not come up")]);

    // Asked for something that is not a conversation here, or is the one already open: told so, and nothing changes.
    for (session, why) in [(r"..\elsewhere", "not in this folder"), ("cccccccc-4444-4444-8444-444444444444", "not in this folder"), (OPEN, "the one open here")] {
        viewer.send_frame(&json!({ "type": "resume", "request": "r-no", "session": session }).to_string());
        let refused = viewer.next_answer();
        assert_eq!((ty(&refused), refused["ok"].as_bool()), ("resumed", Some(false)));
        assert!(refused["error"].as_str().unwrap().contains(why), "{refused}");
    }
    assert_eq!(host.record().child_pid, first_child);

    // Moved, once the CLI has spoken on the conversation picked: every viewer is told to start over.
    viewer.send_frame(&json!({ "type": "resume", "request": "r1", "session": BEES }).to_string());
    viewer.pump(|v| v.snapshots.len() == 2);
    let moved = viewer.snapshot.clone();
    assert_eq!(
        (moved["epoch"].as_i64(), moved["cut"].as_bool(), moved["session"].as_str(), moved["title"].as_str()),
        (Some(1), Some(false), Some(BEES), Some("Bees"))
    );
    assert_eq!(moved["start"], moved["end"]);
    assert!(moved["start"].as_i64().unwrap() > 0);
    let after = viewer.until(|l| ty(l) == "assistant");
    assert_eq!(after.iter().map(said).collect::<Vec<_>>(), ["tell me about bees", "they hum"]);
    assert!(after.iter().all(|l| l["history"] == true));
    let record = host.record_when(|r| r.session_id == BEES && r.effort == "low" && r.permission_mode == "plan");
    assert_eq!(
        (record.transcript_path.as_str(), record.title.as_str(), record.agent_status.as_str()),
        (bees.to_str().unwrap(), "Bees", "idle")
    );
    assert_ne!(record.child_pid, first_child);
    // Started on the conversation picked, on the model the chat was on, and back in the mode and effort it was in.
    assert!(record.command_line.ends_with(&format!("{BEES} --model \"fake-model\"")), "{}", record.command_line);
    viewer.send(&chat_stream::user_line("who"));
    assert_eq!(said(&viewer.until(|l| ty(l) == "result")[1]), format!("i am {BEES}"));

    // A viewer that attaches now sees only this conversation, from a whole line, and can page it.
    {
        let mut late = host.attach(0);
        assert_eq!(
            (late.snapshot["epoch"].as_i64(), late.snapshot["cut"].as_bool(), late.snapshot["session"].as_str()),
            (Some(1), Some(false), Some(BEES))
        );
        let replay = late.until(|l| ty(l) == "result");
        assert_eq!(said(&replay[0]), "tell me about bees");
        assert!(!replay.iter().any(|l| ty(l) == "user" && said(l) == "said in the open one"));
        late.send_frame(r#"{"type":"history","request":"h1","uuid":"b-2"}"#);
        let page = late.next_history();
        let uuids: Vec<&str> = page["lines"].as_array().unwrap().iter().map(|l| l["uuid"].as_str().unwrap()).collect();
        assert_eq!(uuids, ["b-1"]);
    }

    // A pick whose CLI never says a word: no viewer is told to start over, the conversation before it is started again,
    // and what the CLI said for itself is both the answer to the request and a line in the conversation.
    let second_child = record.child_pid;
    viewer.send_frame(&json!({ "type": "resume", "request": "r2", "session": DEAD }).to_string());
    let failed = viewer.next_answer();
    assert_eq!((ty(&failed), failed["ok"].as_bool()), ("resumed", Some(false)));
    let error = failed["error"].as_str().unwrap().to_string();
    assert!(error.starts_with(&format!("Could not resume that conversation: No conversation found with session ID: {DEAD}")), "{error}");
    let back = viewer.until(|l| ty(l) == "host" && l["subtype"] == "stderr");
    assert_eq!(back.last().unwrap()["text"].as_str(), Some(error.as_str()));
    // Nothing of the conversation that did not come up reached this one: not its transcript, not the error it ended on.
    assert_eq!(back.iter().map(ty).collect::<Vec<_>>(), ["host"]);
    assert_eq!(viewer.snapshots.len(), 2);
    let record = host.record_when(|r| r.child_pid != second_child && r.permission_mode == "plan" && r.effort == "low");
    assert_eq!((record.session_id.as_str(), record.transcript_path.as_str(), record.exit_code), (BEES, bees.to_str().unwrap(), None));
    viewer.send(&chat_stream::user_line("who"));
    let turn = viewer.until(|l| ty(l) == "result");
    assert_eq!(said(turn.iter().rev().find(|l| ty(l) == "assistant").unwrap()), format!("i am {BEES}"));
    // And it can still move: the failed pick did not leave it thinking a move is under way.
    viewer.send_frame(&json!({ "type": "resume", "request": "r3", "session": OPEN }).to_string());
    viewer.pump(|v| v.snapshots.len() == 3);
    assert_eq!((viewer.snapshot["epoch"].as_i64(), viewer.snapshot["session"].as_str()), (Some(2), Some(OPEN)));
    viewer.send(&chat_stream::user_line("who"));
    let turn = viewer.until(|l| ty(l) == "result");
    assert_eq!(said(turn.iter().rev().find(|l| ty(l) == "assistant").unwrap()), format!("i am {OPEN}"));

    // Ending the session is still ending it, also when a move was asked for in the same breath.
    viewer.send_frame(&json!({ "type": "resume", "request": "r4", "session": BEES }).to_string());
    viewer.send_frame(r#"{"type":"kill"}"#);
    viewer.exited();
    assert_eq!(viewer.snapshots.len(), 3);
    assert_eq!(host.ended(Duration::from_secs(15)), Some(0), "host did not exit after it was told to end");
    assert!(host.record().exited_at.is_some());
}

// ---- chats: translated agents ----

// Stands in for `codex app-server`: JSON-RPC, one object per line.
const FAKE_CODEX: &str = r##"
[Console]::InputEncoding = [Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false)
$out = [Console]::Out
function Say($o) { $out.WriteLine(($o | ConvertTo-Json -Compress -Depth 12)) }
$thread = ''
$turn = 0
while ($null -ne ($line = [Console]::In.ReadLine())) {
    $m = $line | ConvertFrom-Json
    if ($null -eq $m.id) { continue }
    switch ($m.method) {
        'initialize' { Say @{ id = $m.id; result = @{ userAgent = 'fake' } } }
        'model/list' { Say @{ id = $m.id; result = @{ data = @(@{ id = 'fake-codex'; model = 'fake-codex'; displayName = 'Fake Codex'; description = ''; hidden = $false; supportedReasoningEfforts = @(@{ reasoningEffort = 'low' }) }) } } }
        'thread/start' { $thread = 'cccccccc-1111-4111-8111-111111111111'; Say @{ id = $m.id; result = @{ thread = @{ id = $thread; preview = ''; name = $null; path = 'C:\rollouts\new.jsonl' }; model = 'fake-codex'; reasoningEffort = 'low' } } }
        'thread/resume' {
            if ($m.params.threadId -like 'dead*') { Say @{ id = $m.id; error = @{ code = -32000; message = 'thread not found' } }; continue }
            $thread = $m.params.threadId
            Say @{ id = $m.id; result = @{ thread = @{ id = $thread; preview = 'asked there'; name = 'Other thread'; path = 'C:\rollouts\other.jsonl' }; model = 'fake-codex'; reasoningEffort = 'low' } }
        }
        'thread/turns/list' { Say @{ id = $m.id; result = @{ nextCursor = $null; data = @(@{ id = 'old-turn'; status = 'completed'; items = @(@{ type = 'userMessage'; id = 'old-u'; content = @(@{ type = 'text'; text = 'asked there' }) }, @{ type = 'agentMessage'; id = 'old-a'; text = 'answered there' }) }) } } }
        'thread/list' { Say @{ id = $m.id; result = @{ data = @(@{ id = $thread; name = $null; preview = 'this one'; updatedAt = 20 }, @{ id = 'dddddddd-2222-4222-8222-222222222222'; name = 'Other thread'; preview = 'asked there'; updatedAt = 10 }) } } }
        'turn/start' {
            $turn++
            $text = $m.params.input[0].text
            Say @{ id = $m.id; result = @{ turn = @{ id = "turn-$turn"; status = 'inProgress' } } }
            Say @{ method = 'turn/started'; params = @{ threadId = $thread; turn = @{ id = "turn-$turn" } } }
            Say @{ method = 'item/completed'; params = @{ threadId = $thread; item = @{ type = 'userMessage'; id = "u-$turn"; content = @(@{ type = 'text'; text = $text }) } } }
            if ($text -eq 'ask') { Say @{ id = 70; method = 'item/commandExecution/requestApproval'; params = @{ threadId = $thread; turnId = "turn-$turn"; itemId = 'exec-1'; command = 'make'; reason = 'builds' } }; continue }
            Say @{ method = 'item/started'; params = @{ threadId = $thread; item = @{ type = 'agentMessage'; id = "a-$turn"; text = '' } } }
            Say @{ method = 'item/agentMessage/delta'; params = @{ threadId = $thread; itemId = "a-$turn"; delta = 'echo' } }
            Say @{ method = 'item/completed'; params = @{ threadId = $thread; item = @{ type = 'agentMessage'; id = "a-$turn"; text = "echo: $text in $thread" } } }
            Say @{ method = 'turn/completed'; params = @{ threadId = $thread; turn = @{ id = "turn-$turn"; status = 'completed'; error = $null } } }
        }
        default {
            if ($m.id -eq 70 -and $null -ne $m.result) {
                Say @{ method = 'item/completed'; params = @{ threadId = $thread; item = @{ type = 'agentMessage'; id = 'a-ask'; text = "decision: $($m.result.decision)" } } }
                Say @{ method = 'turn/completed'; params = @{ threadId = $thread; turn = @{ id = "turn-$turn"; status = 'completed'; error = $null } } }
            }
        }
    }
}
"##;

#[test]
fn a_codex_chat_host_speaks_json_rpc_to_the_app_server_and_the_same_lines_to_a_viewer() {
    let dir = Host::dir();
    let fake = script(&dir, "fake-codex.ps1", FAKE_CODEX);
    let spec = HostSpec {
        session_id: String::new(),
        provider: "Codex".into(),
        kind: CHAT.into(),
        restore_mode: "default".into(),
        ..Host::spec(&dir, cli(&fake))
    };
    let mut host = Host::start(dir, spec);
    const FIRST: &str = "cccccccc-1111-4111-8111-111111111111";
    const SECOND: &str = "dddddddd-2222-4222-8222-222222222222";
    // The thread is the app server's to name: the record learns it once the thread is open.
    let record = host.record_when(|r| r.session_id == FIRST && r.model == "fake-codex");
    assert_eq!(
        (record.kind.as_str(), record.provider.as_str(), record.permission_mode.as_str(), record.effort.as_str(), record.transcript_path.as_str()),
        (CHAT, "Codex", "default", "low", r"C:\rollouts\new.jsonl")
    );

    let mut viewer = host.attach(0);
    viewer.pump(|v| v.catalog.is_some() && !v.settings.is_empty());
    let catalog = viewer.catalog.clone().unwrap();
    assert_eq!((catalog["agent"].as_str(), catalog["models"][0]["value"].as_str()), (Some("Codex"), Some("fake-codex")));
    assert_eq!(viewer.settings_of(), ("default".into(), "fake-codex".into(), "low".into()));

    viewer.send(&chat_stream::user_line("héllo"));
    let turn = viewer.until(|l| ty(l) == "result");
    assert_eq!(turn.iter().map(ty).collect::<Vec<_>>(), ["user", "assistant", "result"]);
    assert_eq!((said(&turn[0]), said(&turn[1])), ("héllo".to_string(), format!("echo: héllo in {FIRST}")));
    // The start of the turn and the words as they came went to the viewer attached then, and not into the scrollback.
    assert_eq!(viewer.live.iter().map(ty).collect::<Vec<_>>(), ["system", "stream_event", "stream_event"]);
    assert_eq!(host.record_when(|r| r.agent_status == "idle" && r.last_event == "Stop").title, "héllo");
    assert_eq!(viewer.titles, ["héllo"]);

    // An approval reaches the viewer as a request, and the viewer's answer reaches the app server as Codex names it.
    viewer.send(&chat_stream::user_line("ask"));
    let asked = viewer.until(|l| ty(l) == "control_request");
    let request = asked.last().unwrap();
    assert_eq!(
        (request["request_id"].as_str(), request["request"]["tool_name"].as_str(), request["request"]["input"]["command"].as_str()),
        (Some("cx-70"), Some("Shell"), Some("make"))
    );
    host.record_when(|r| r.agent_status == "waiting");
    viewer.send(r#"{"type":"control_response","response":{"subtype":"success","request_id":"cx-70","response":{"behavior":"allow","updatedPermissions":[{"type":"addRules"}]}}}"#);
    let answered = viewer.until(|l| ty(l) == "result");
    assert_eq!(answered.iter().map(ty).collect::<Vec<_>>(), ["control_response", "assistant", "result"]);
    assert_eq!(said(&answered[1]), "decision: acceptForSession");

    // The conversations in the folder, without the one open here; then a move to one, in the same process.
    let child = host.record().child_pid;
    viewer.send_frame(r#"{"type":"sessions","request":"s1"}"#);
    let list = viewer.next_answer();
    let listed: Vec<(&str, &str)> =
        list["sessions"].as_array().unwrap().iter().map(|e| (e["id"].as_str().unwrap(), e["title"].as_str().unwrap())).collect();
    assert_eq!(listed, [(SECOND, "Other thread")]);
    viewer.send_frame(r#"{"type":"resume","request":"r0","session":"dead0000-3333-4333-8333-333333333333"}"#);
    let refused = viewer.next_answer();
    assert_eq!((refused["ok"].as_bool(), refused["error"].as_str()), (Some(false), Some("Could not resume that conversation: thread not found")));
    viewer.send_frame(&format!(r#"{{"type":"resume","request":"r1","session":"{SECOND}"}}"#));
    viewer.pump(|v| v.snapshots.len() == 2);
    assert_eq!(
        (viewer.snapshot["epoch"].as_i64(), viewer.snapshot["session"].as_str(), viewer.snapshot["title"].as_str()),
        (Some(1), Some(SECOND), Some("Other thread"))
    );
    let seeded = viewer.until(|l| ty(l) == "assistant");
    assert_eq!(seeded.iter().map(said).collect::<Vec<_>>(), ["asked there", "answered there"]);
    assert!(seeded.iter().all(|l| l["history"] == true));
    let record = host.record_when(|r| r.session_id == SECOND);
    assert_eq!((record.child_pid, record.title.as_str(), record.transcript_path.as_str()), (child, "Other thread", r"C:\rollouts\other.jsonl"));
    viewer.send(&chat_stream::user_line("who"));
    assert_eq!(said(&viewer.until(|l| ty(l) == "result")[1]), format!("echo: who in {SECOND}"));

    // Earlier turns are the app server's to page: asked by the oldest message shown, answered to the asker.
    viewer.send_frame(r#"{"type":"history","request":"h1","uuid":"old-u"}"#);
    let page = viewer.next_history();
    assert_eq!((page["request"].as_str(), page["lines"].as_array().unwrap().len(), page["next"].is_null()), (Some("h1"), 0, true));

    viewer.send_frame(r#"{"type":"kill"}"#);
    viewer.exited();
    assert_eq!(host.ended(Duration::from_secs(15)), Some(0), "host did not exit after it was told to end");
}

const FAKE_ACP: &str = r##"
[Console]::InputEncoding = [Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false)
$out = [Console]::Out
function Say($o) { $out.WriteLine(($o | ConvertTo-Json -Compress -Depth 12)) }
$session = 'ses_fakeacp00000000000000001'
while ($null -ne ($line = [Console]::In.ReadLine())) {
    $m = $line | ConvertFrom-Json
    if ($null -eq $m.id) { continue }
    switch ($m.method) {
        'initialize' { Say @{ jsonrpc = '2.0'; id = $m.id; result = @{ protocolVersion = 1; agentCapabilities = @{ loadSession = $true; sessionCapabilities = @{ list = @{}; resume = @{} } }; agentInfo = @{ name = 'Fake ACP'; version = '1' } } } }
        'session/resume' {
            Say @{ jsonrpc = '2.0'; id = $m.id; result = @{ sessionId = $session } }
            Say @{ jsonrpc = '2.0'; method = 'session/update'; params = @{ sessionId = $session; update = @{ sessionUpdate = 'available_commands_update'; availableCommands = @(@{ name = 'goal'; description = 'Run until done' }, @{ name = 'fresh-skill'; description = 'Just written' }) } } }
        }
        'session/new' { Say @{ jsonrpc = '2.0'; id = $m.id; result = @{ sessionId = $session; configOptions = @(@{ id = 'model'; name = 'Model'; category = 'model'; type = 'select'; currentValue = 'fake-model'; options = @(@{ value = 'fake-model'; name = 'Fake Model' }) }, @{ id = 'effort'; name = 'Effort'; category = 'thought_level'; type = 'select'; currentValue = 'low'; options = @(@{ value = 'low'; name = 'Low' }) }) } }
            Say @{ jsonrpc = '2.0'; method = 'session/update'; params = @{ sessionId = $session; update = @{ sessionUpdate = 'available_commands_update'; availableCommands = @(@{ name = 'goal'; description = 'Run until done' }) } } }
        }
        'session/prompt' {
            $text = $m.params.prompt[0].text
            Say @{ jsonrpc = '2.0'; method = 'session/update'; params = @{ sessionId = $session; update = @{ sessionUpdate = 'agent_message_chunk'; messageId = 'msg_fake_1'; content = @{ type = 'text'; text = "echo: $text in $($m.params.sessionId)" } } } }
            Say @{ jsonrpc = '2.0'; id = $m.id; result = @{ stopReason = 'end_turn' } }
            if ($text -eq 'and then say more') {
                Start-Sleep -Milliseconds 400
                Say @{ jsonrpc = '2.0'; method = 'session/update'; params = @{ sessionId = $session; update = @{ sessionUpdate = 'agent_message_chunk'; messageId = 'msg_fake_2'; content = @{ type = 'text'; text = 'said after the turn' } } } }
            }
        }
    }
}
"##;

const ACP_SESSION: &str = "ses_fakeacp00000000000000001";

fn acp_chat(dir: &tempfile::TempDir, provider: &str, fake: &Path) -> HostSpec {
    HostSpec { session_id: String::new(), provider: provider.into(), kind: CHAT.into(), ..Host::spec(dir, cli(fake)) }
}

#[test]
fn an_acp_chat_host_sends_what_a_viewer_types_as_a_prompt_and_the_agents_reply_reaches_the_viewer() {
    let dir = Host::dir();
    let fake = script(&dir, "fake-acp.ps1", FAKE_ACP);
    let spec = acp_chat(&dir, "OpenCode", &fake);
    let mut host = Host::start(dir, spec);
    let record = host.record_when(|r| r.session_id == ACP_SESSION && r.model == "fake-model");
    assert_eq!((record.kind.as_str(), record.provider.as_str(), record.effort.as_str()), (CHAT, "OpenCode", "low"));

    let mut viewer = host.attach(0);
    viewer.pump(|v| v.catalog.is_some() && !v.settings.is_empty());
    let catalog = viewer.catalog.clone().unwrap();
    assert_eq!((catalog["agent"].as_str(), catalog["models"][0]["value"].as_str()), (Some("OpenCode"), Some("fake-model")));
    assert_eq!(viewer.settings_of(), ("".into(), "fake-model".into(), "low".into()));

    let asked = chrono::Utc::now() - chrono::Duration::seconds(1);
    viewer.send(&chat_stream::user_line("héllo"));
    let turn = viewer.until(|l| ty(l) == "result");
    assert_eq!(turn.iter().map(ty).collect::<Vec<_>>(), ["user", "assistant", "result"]);
    assert_eq!((said(&turn[0]), said(&turn[1])), ("héllo".to_string(), format!("echo: héllo in {ACP_SESSION}")));
    // The agent's protocol says no times: each message is kept with when the host heard it, and the end of the turn with none.
    for message in &turn[..2] {
        let at = chrono::DateTime::parse_from_rfc3339(message["timestamp"].as_str().unwrap()).unwrap();
        assert!(at >= asked && at <= chrono::Utc::now() + chrono::Duration::seconds(1), "{at}");
    }
    assert!(turn[2].get("timestamp").is_none());
    // A viewer that attaches afterwards reads the same times: they are in what the host kept.
    {
        let mut later = host.attach(0);
        later.pump(|v| v.lines.len() >= 3);
        assert_eq!(turn[0]["timestamp"], later.lines[0]["timestamp"]);
        assert_eq!(turn[1]["timestamp"], later.lines[1]["timestamp"]);
    }
    assert_eq!(turn[2]["subtype"], "success");
    assert_eq!(viewer.live.iter().map(ty).collect::<Vec<_>>(), ["system", "stream_event", "stream_event"]);
    assert_eq!(host.record_when(|r| r.agent_status == "idle" && r.last_event == "Stop").title, "héllo");

    // A rename is kept by the host beside its records, and the agent hears nothing of it.
    viewer.send_frame(r#"{"type":"rename","request":"n1","name":"named here"}"#);
    let renamed = viewer.next_answer();
    assert_eq!((ty(&renamed), renamed["ok"].as_bool(), renamed["name"].as_str()), ("renamed", Some(true), Some("named here")));
    assert_eq!(viewer.titles.last().map(String::as_str), Some("named here"));
    host.record_when(|r| r.title == "named here");
    assert_eq!(FileChatNames::new(host.path(), "OpenCode").of(ACP_SESSION), "named here");
    viewer.send(&chat_stream::user_line("again"));
    let second = viewer.until(|l| ty(l) == "result");
    assert_eq!(second.iter().map(ty).collect::<Vec<_>>(), ["user", "assistant", "result"]);
    assert_eq!((said(&second[0]), said(&second[1])), ("again".to_string(), format!("echo: again in {ACP_SESSION}")));
    assert_eq!(host.record().title, "named here");

    // What only a Claude chat has is refused for it at once.
    viewer.send_frame(r#"{"type":"btw","request":"b1","question":"why?"}"#);
    assert_eq!(viewer.next_frame("btw_answer")["error"], "Side questions via control channel are supported on Claude chats.");

    viewer.send_frame(r#"{"type":"kill"}"#);
    viewer.exited();
    assert_eq!(host.ended(Duration::from_secs(15)), Some(0), "host did not exit after it was told to end");
}

#[test]
fn an_acp_chat_host_keeps_its_initial_title_past_its_initial_prompt_and_persists_it() {
    let dir = Host::dir();
    let fake = script(&dir, "fake-acp.ps1", FAKE_ACP);
    let spec = HostSpec {
        title: "  My Spawned\nTab  ".into(),
        initial_prompt: "A very long initial prompt that should never replace the explicit tab title".into(),
        ..acp_chat(&dir, "Agy", &fake)
    };
    let mut host = Host::start(dir, spec);
    let settled = host.record_when(|r| r.session_id == ACP_SESSION && r.agent_status == "idle" && r.last_event == "Stop");
    assert_eq!(settled.title, "My Spawned Tab");
    assert_eq!(FileChatNames::new(host.path(), "Agy").of(ACP_SESSION), "My Spawned Tab");

    let mut viewer = host.attach(0);
    viewer.pump(|v| v.lines.len() >= 3);
    assert_eq!(viewer.snapshot["title"], "My Spawned Tab");
    assert!(viewer.titles.is_empty());

    viewer.send_frame(r#"{"type":"kill"}"#);
    viewer.exited();
    assert_eq!(host.ended(Duration::from_secs(15)), Some(0), "host did not exit after it was told to end");
}

#[test]
fn what_an_agent_says_after_its_turn_is_kept_for_a_viewer_that_was_not_watching() {
    let dir = Host::dir();
    let fake = script(&dir, "fake-acp.ps1", FAKE_ACP);
    let spec = acp_chat(&dir, "Agy", &fake);
    let mut host = Host::start(dir, spec);
    let record = host.record_when(|r| r.session_id == ACP_SESSION && r.model == "fake-model");
    let mut viewer = Viewer::attach(&host.ready, 0, false);
    assert_eq!(record.provider, "Agy");
    viewer.pump(|v| v.catalog.is_some());

    viewer.send(&chat_stream::user_line("and then say more"));
    let turn = viewer.until(|l| ty(l) == "result");
    assert_eq!(turn.iter().map(ty).collect::<Vec<_>>(), ["user", "assistant", "result"]);

    // Nothing else is sent and nothing follows it: the host makes it a line of the conversation on its own.
    let after = viewer.until(|l| ty(l) == "assistant");
    assert_eq!(said(after.last().unwrap()), "said after the turn");
    host.record_when(|r| r.agent_status == "busy");

    // A viewer that attaches now (a phone opening the chat) was not there while it was typed, and reads it all the same.
    {
        let mut late = host.attach(0);
        late.pump(|v| v.lines.len() >= 4);
        assert_eq!(late.lines[..4].iter().map(ty).collect::<Vec<_>>(), ["user", "assistant", "result", "assistant"]);
        assert_eq!(said(&late.lines[3]), "said after the turn");
    }

    viewer.send_frame(r#"{"type":"kill"}"#);
    viewer.exited();
    assert_eq!(host.ended(Duration::from_secs(15)), Some(0), "host did not exit after it was told to end");
}

#[test]
fn an_antigravity_chat_host_has_the_agent_read_its_skills_again_when_a_viewer_asks() {
    let dir = Host::dir();
    let fake = script(&dir, "fake-acp.ps1", FAKE_ACP);
    let spec = acp_chat(&dir, "Agy", &fake);
    let mut host = Host::start(dir, spec);
    host.record_when(|r| r.session_id == ACP_SESSION && r.model == "fake-model");
    let mut viewer = host.attach(0);
    viewer.pump(|v| v.catalog.as_ref().is_some_and(|c| c["commands"].as_array().is_some_and(|a| a.len() == 1)));
    assert_eq!(viewer.catalog.as_ref().unwrap()["reload"], true);

    viewer.send(&chat_stream::user_line("before"));
    viewer.until(|l| ty(l) == "result");
    host.record_when(|r| r.agent_status == "idle" && r.last_event == "Stop");

    viewer.send_frame(r#"{"type":"commands","request":"c1"}"#);
    let answer = viewer.next_answer();
    assert_eq!(
        (ty(&answer), answer["request"].as_str(), answer["ok"].as_bool(), answer["count"].as_i64()),
        ("commands", Some("c1"), Some(true), Some(2))
    );
    assert_eq!(answer["added"], json!(["fresh-skill"]));
    let names: Vec<&str> =
        viewer.catalog.as_ref().unwrap()["commands"].as_array().unwrap().iter().map(|c| c["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["goal", "fresh-skill"]);

    // The conversation is the same one, at rest, and takes the next message.
    let record = host.record();
    assert_eq!((record.session_id.as_str(), record.agent_status.as_str()), (ACP_SESSION, "idle"));
    viewer.send(&chat_stream::user_line("after"));
    let turn = viewer.until(|l| ty(l) == "result");
    assert_eq!(said(&turn[1]), format!("echo: after in {ACP_SESSION}"));

    viewer.send_frame(r#"{"type":"kill"}"#);
    viewer.exited();
    assert_eq!(host.ended(Duration::from_secs(15)), Some(0), "host did not exit after it was told to end");
}

fn member(conversation: &str, role: &str, wake: &str) -> Value {
    json!({
        "conversation_id": conversation, "role": role, "desired_state": "RUNNING", "desired_model": "some-model",
        "applied_model": "some-model", "workspace_mode": "inherit", "phase": "RUNNING", "wake_mode": wake, "wait_since": 0,
        "last_read_seq": 0, "last_nudged_seq": 0, "last_park_blocked_seq": 0, "killed": false, "model": "some-model",
    })
}

fn post(seq: i64, agent: &str, text: &str, time: &str) -> String {
    json!({ "seq": seq, "agent": agent, "text": text, "time": time, "kind": "post", "request_id": format!("00000000-0000-4000-8000-0000000000{seq:02}") })
        .to_string()
}

fn notice(index: i64, at: &str, content: &str) -> String {
    json!({ "step_index": index, "source": "SYSTEM", "type": "SYSTEM_MESSAGE", "status": "DONE", "created_at": at, "content": content }).to_string()
}

#[test]
fn an_antigravity_chat_host_shows_the_swarm_its_conversation_coordinates_and_each_post_once_to_whoever_attaches() {
    const SESSION: &str = "5a5a5a5a-1111-4222-8333-444444444444";
    const MEMBER: &str = "6b6b6b6b-1111-4222-8333-444444444444";
    let dir = Host::dir();
    let brain = dir.path().join("brain");
    let swarm = brain.join(SESSION).join(".system_generated").join("swarm");
    let board = swarm.join("board.jsonl");
    std::fs::create_dir_all(&swarm).unwrap();
    std::fs::write(
        swarm.join("members.json"),
        json!({ "title": "Made-up swarm", "members": { "coordinator": member(SESSION, "coordinator", "mentions"), "parser": member(MEMBER, "worker", "working") } })
            .to_string(),
    )
    .unwrap();
    std::fs::write(&board, format!("{}\n", post(1, "coordinator", "**Brief**", "2026-03-04 11:00:05"))).unwrap();
    let fake = script(&dir, "fake-acp.ps1", &FAKE_ACP.replace(ACP_SESSION, SESSION));
    let spec = HostSpec { agy_brain: brain.to_string_lossy().into_owned(), ..acp_chat(&dir, "Agy", &fake) };
    let mut host = Host::start(dir, spec);
    let sub = |l: &Value| -> Option<String> { (ty(l) == "system").then(|| l["subtype"].as_str().unwrap_or("").to_string()) };
    let posts = |lines: &[Value]| -> Vec<i64> {
        lines.iter().filter(|l| sub(l).as_deref() == Some("swarm_post")).map(|l| l["seq"].as_i64().unwrap()).collect()
    };

    host.record_when(|r| r.session_id == SESSION && r.model == "fake-model");
    let mut viewer = host.attach(0);
    let first = viewer.until(|l| sub(l).as_deref() == Some("swarm_post"));
    let kinds: Vec<String> = first.iter().filter_map(sub).filter(|s| s.starts_with("swarm_")).collect();
    assert_eq!(kinds, ["swarm_roster", "swarm_post"]);
    let roster = first.iter().find(|l| sub(l).as_deref() == Some("swarm_roster")).unwrap();
    assert_eq!(roster["title"], "Made-up swarm");
    let members = roster["members"].as_array().unwrap();
    assert_eq!((members.len(), members[0]["name"].as_str()), (1, Some("parser")));
    assert_eq!(host.record().agent_status, "idle");

    let logs = brain.join(MEMBER).join(".system_generated").join("logs");
    std::fs::create_dir_all(&logs).unwrap();
    std::fs::write(logs.join("transcript.jsonl"), format!("{}\n", notice(0, "2026-03-04T11:00:06Z", "your brief"))).unwrap();
    let mut appended = std::fs::OpenOptions::new().append(true).open(&board).unwrap();
    writeln!(appended, "{}", post(2, "parser", "on it", "2026-03-04 11:01:00")).unwrap();
    drop(appended);
    let next = viewer.until(|l| sub(l).as_deref() == Some("swarm_post"));
    assert_eq!(posts(&next), [2]);
    host.record_when(|r| r.agent_status == "scheduled");

    {
        let mut later = host.attach(0);
        later.pump(|v| posts(&v.lines).len() >= 2);
        assert_eq!(posts(&later.lines), [1, 2]);
        let rosters = later.lines.iter().filter(|l| sub(l).as_deref() == Some("swarm_roster")).count();
        assert!((1..=2).contains(&rosters), "{rosters}");
    }
    std::thread::sleep(Duration::from_millis(2500));
    {
        let mut again = host.attach(0);
        again.pump(|v| posts(&v.lines).len() >= 2);
        assert_eq!(posts(&again.lines), [1, 2]);
    }

    viewer.send_frame(r#"{"type":"kill"}"#);
    viewer.exited();
    assert_eq!(host.ended(Duration::from_secs(15)), Some(0), "host did not exit after it was told to end");
}

#[test]
fn an_aeh_chat_host_exposes_aeh_agent_name_and_completes_a_turn() {
    let dir = Host::dir();
    let fake = script(&dir, "fake-acp.ps1", FAKE_ACP);
    let spec = acp_chat(&dir, "Aeh", &fake);
    let mut host = Host::start(dir, spec);
    let record = host.record_when(|r| r.session_id == ACP_SESSION && r.model == "fake-model");
    assert_eq!((record.kind.as_str(), record.provider.as_str(), record.effort.as_str()), (CHAT, "Aeh", "low"));

    let mut viewer = host.attach(0);
    viewer.pump(|v| v.catalog.is_some() && !v.settings.is_empty());
    let catalog = viewer.catalog.clone().unwrap();
    assert_eq!((catalog["agent"].as_str(), catalog["models"][0]["value"].as_str()), (Some("AEH"), Some("fake-model")));

    viewer.send(&chat_stream::user_line("hello aeh"));
    let turn = viewer.until(|l| ty(l) == "result");
    assert_eq!((said(&turn[0]), said(&turn[1])), ("hello aeh".to_string(), format!("echo: hello aeh in {ACP_SESSION}")));

    viewer.send_frame(r#"{"type":"kill"}"#);
    viewer.exited();
    assert_eq!(host.ended(Duration::from_secs(15)), Some(0), "host did not exit after it was told to end");
}
