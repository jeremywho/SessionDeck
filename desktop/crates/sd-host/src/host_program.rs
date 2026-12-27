//! `SessionDeck.exe --host` (`Host/HostProgram.cs`): one process owning one pseudoconsole, or one
//! chat CLI on plain pipes. It outlives the app window on purpose: the app is a viewer that attaches
//! over a loopback WebSocket and can come and go.
//!
//! Everything one host owns lives in one [`Host`], so several hosts can run in one process (the
//! tests do). Locks are taken in one order only: `size_lock`, then `viewers`, then `state`.
//! `agent_order` is taken before `state` or `viewers`, never after. Nothing holds `state` while it
//! takes `viewers`.

#![cfg(windows)]

use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Read, Write};
use std::mem::ManuallyDrop;
use std::os::windows::io::FromRawHandle;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use chrono::Utc;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::{CloseFrame, Role};
use uuid::Uuid;
use windows::Win32::System::Console::{GetStdHandle, STD_OUTPUT_HANDLE};

use crate::acp_chat::AcpChat;
use crate::agy_disk::AgyDisk;
use crate::agy_watch::AgyWatch;
use crate::chat_agent::{ChatAgent, ChatEffect, ChatEffectKind, ChatSeed};
use crate::chat_frames::{
    CHAT_KIND, CHAT_REVISION, commands_frame, history_frame, host_line, is_session_id, list_frame,
    live_frame, no_commands_frame, not_renamed_frame, refused_frame, renamed_frame,
};
use crate::chat_live::ChatLive;
use crate::chat_lines::stamped_now;
use crate::chat_names::{FileChatNames, clean};
use crate::chat_sessions;
use crate::chat_stream::{self, ChatStream, ControlAnswer};
use crate::chat_transcript;
use crate::codex_chat::CodexChat;
use crate::conpty::{ConPty, detach_std_handles};
use crate::hooks;
use crate::liveness;
use crate::pipe_child::PipeChild;
use crate::record_gate;
use crate::ring::Ring;
use crate::spec::{HostRecord, HostSpec};
use crate::tcp_peer;
use crate::title_marks;

const DSR_QUERY: &[u8] = b"\x1b[6n";
const DSR_REPLY: &[u8] = b"\x1b[1;1R";
const SMALLEST_RING: usize = 64 * 1024;
const HEAD_MOST: usize = 65536;
const HOOK_BODY_MOST: usize = 1 << 20;
const CHAT_ERRORS_KEPT: usize = 8192;
const HISTORY_PAGE_BYTES: usize = 256 * 1024;
const HISTORY_PAGE_LINES: usize = 400;
const SESSIONS_LISTED: usize = 200;
const MOST_CHILD_CONVERSATIONS: usize = 64;
const KEEP_ALIVE: Duration = Duration::from_secs(30);
const ENDED: &str = "The session has ended.";

// ---- pure helpers, public for tests ----

/// The host answers cursor-position queries itself unless a viewer that can answer them is
/// attached: exactly one responder, never two.
pub fn host_answers_queries(viewers_passive: impl IntoIterator<Item = bool>) -> bool {
    viewers_passive.into_iter().all(|p| p)
}

/// The first text frame of an attach: where the bytes that follow start in the ring, and the pty's
/// size so a viewer that may not resize can render it. For a chat host, `chat` says what it can do,
/// `session` names the conversation, `earlier` says the transcript goes back further than the
/// scrollback did at its start, `epoch` changes when the host moves to another conversation, and
/// `cut` says the bytes that follow may begin mid-line.
#[allow(clippy::too_many_arguments)]
pub fn snapshot_json(
    start: i64,
    end: i64,
    title: &str,
    cols: i32,
    rows: i32,
    kind: &str,
    chat: i32,
    session: &str,
    earlier: bool,
    epoch: i32,
    cut: bool,
) -> String {
    json!({
        "type": "snapshot",
        "start": start,
        "end": end,
        "title": title,
        "cols": cols,
        "rows": rows,
        "kind": kind,
        "chat": chat,
        "session": session,
        "earlier": earlier,
        "epoch": epoch,
        "cut": cut,
    })
    .to_string()
}

/// A terminal snapshot: no chat fields set.
pub fn terminal_snapshot_json(start: i64, end: i64, title: &str, cols: i32, rows: i32) -> String {
    snapshot_json(start, end, title, cols, rows, "", 0, "", false, 0, false)
}

pub fn size_json(cols: i32, rows: i32) -> String {
    json!({ "type": "size", "cols": cols, "rows": rows }).to_string()
}

/// `/hook/Stop?token=…` names the event in the path; `/hook?token=…` names none.
pub fn event_from_path(path: &str) -> String {
    let p = path.split_once('?').map_or(path, |(p, _)| p);
    p.strip_prefix("/hook/").map_or_else(String::new, |rest| rest.trim_matches('/').to_string())
}

/// Claude and Codex name the event in the body; agy's forwarder names it in the path instead.
pub fn event_name(root: &Value, from_query: &str) -> String {
    match root.get("hook_event_name").and_then(Value::as_str) {
        Some(name) if !name.is_empty() => name.to_string(),
        _ => from_query.to_string(),
    }
}

/// The non-secret proxy/endpoint variable that routes a provider's CLI (`FreshEnvironment.RoutingVarFor`), or empty.
pub fn routing_var_for(provider: &str) -> &'static str {
    match provider {
        "Agy" => "CLOUD_CODE_URL",
        "Claude" => "ANTHROPIC_BASE_URL",
        "Codex" => "OPENAI_BASE_URL",
        _ => "",
    }
}

/// `NAME=VALUE` for the provider's routing variable (`FreshEnvironment.RoutingEnvFor`); `None` when
/// the provider has none or it is unset. The record stores `None` as `""`: a JSON `null` there
/// means a host from before the field existed.
pub fn routing_env_for(provider: &str, get_env: impl Fn(&str) -> Option<String>) -> Option<String> {
    let name = routing_var_for(provider);
    if name.is_empty() {
        return None;
    }
    let value = get_env(name).unwrap_or_default();
    let value = value.trim();
    (!value.is_empty()).then(|| format!("{name}={value}"))
}

/// The query of a request target, decoded as `Uri.UnescapeDataString` does (`+` stays a plus).
pub fn parse_query(target: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let Some((_, query)) = target.split_once('?') else { return out };
    for part in query.split('&').filter(|p| !p.is_empty()) {
        match part.split_once('=') {
            Some((k, v)) => out.insert(unescape(k), unescape(v)),
            None => out.insert(unescape(part), String::new()),
        };
    }
    out
}

fn unescape(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let (Some(h), Some(l)) = (bytes.get(i + 1).and_then(hex), bytes.get(i + 2).and_then(hex))
        {
            out.push(h << 4 | l);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex(b: &u8) -> Option<u8> {
    (*b as char).to_digit(16).map(|d| d as u8)
}

/// OSC 0 / OSC 2 window-title sequences, the way a terminal would read them, across chunks.
#[derive(Default)]
pub struct OscTitles {
    buf: Vec<u8>,
    in_osc: bool,
}

impl OscTitles {
    /// The titles that end in `chunk`, trimmed, in order.
    pub fn feed(&mut self, chunk: &[u8]) -> Vec<String> {
        let mut titles = Vec::new();
        let mut i = 0;
        while i < chunk.len() {
            let b = chunk[i];
            if !self.in_osc {
                if b == 0x1b && chunk.get(i + 1) == Some(&b']') {
                    self.in_osc = true;
                    self.buf.clear();
                    i += 1;
                }
            } else if b == 0x07 || b == 0x1b {
                self.in_osc = false;
                let s = String::from_utf8_lossy(&self.buf);
                if let Some(title) = s.strip_prefix("0;").or_else(|| s.strip_prefix("2;")) {
                    titles.push(title.trim().to_string());
                }
            } else if self.buf.len() < 512 {
                self.buf.push(b);
            }
            i += 1;
        }
        titles
    }
}

fn text<'a>(root: &'a Value, name: &str) -> &'a str {
    root.get(name).and_then(Value::as_str).unwrap_or("")
}

fn to_bytes(value: &Value) -> Vec<u8> {
    serde_json::to_vec(value).unwrap_or_default()
}

fn exit_frame(code: u32) -> Vec<u8> {
    to_bytes(&json!({ "type": "exit", "code": code }))
}

fn title_frame(title: &str) -> Vec<u8> {
    to_bytes(&json!({ "type": "title", "title": title }))
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn dir_of(path: &str) -> String {
    Path::new(path).parent().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default()
}

fn new_token() -> String {
    // A v4 UUID fixes byte 6's high nibble and byte 8's top bits; the other fourteen bytes are random.
    let (a, b) = (Uuid::new_v4().into_bytes(), Uuid::new_v4().into_bytes());
    let mut bytes: Vec<u8> = a.iter().enumerate().filter(|(i, _)| *i != 6 && *i != 8).map(|(_, b)| *b).collect();
    bytes.extend_from_slice(&b[..2]);
    bytes.iter().map(|b| format!("{b:02X}")).collect()
}

fn claude_sessions_dir() -> PathBuf {
    std::env::var_os("USERPROFILE").map(PathBuf::from).unwrap_or_default().join(".claude").join("sessions")
}

/// Appends a line to `%TEMP%\sessiondeck-host.log`, as `HostProgram.Log` does.
pub fn log(line: &str) {
    let path = std::env::temp_dir().join("sessiondeck-host.log");
    let entry = format!("{} [{}] {line}\r\n", round_trip_stamp(chrono::Local::now()), std::process::id());
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = f.write_all(entry.as_bytes());
    }
}

/// .NET's round-trip ("O") form: seven fractional digits and the offset. chrono has no `%.7f`.
fn round_trip_stamp<Tz: chrono::TimeZone>(at: chrono::DateTime<Tz>) -> String
where
    Tz::Offset: std::fmt::Display,
{
    use chrono::Timelike;
    format!(
        "{}.{:07}{}",
        at.format("%Y-%m-%dT%H:%M:%S"),
        at.nanosecond() % 1_000_000_000 / 100,
        at.format("%:z")
    )
}

// ---- entry points ----

/// What a host reports once it is up: where it listens and the record it wrote.
#[derive(Clone, Debug)]
pub struct Ready {
    pub port: u16,
    pub token: String,
    pub record_path: PathBuf,
}

pub type RoutingEnvFn = Box<dyn Fn(&str) -> Option<String> + Send + Sync>;
pub type ReadyFn = Box<dyn FnOnce(&Ready) + Send>;

/// The seams `run` fills from the process and tests fill themselves.
#[derive(Default)]
pub struct ServeOptions {
    /// The exe the hook forwarders run; the current exe when `None`.
    pub exe_path: Option<String>,
    /// Reads the routing variables; the process environment when `None`.
    pub routing_env: Option<RoutingEnvFn>,
    /// Told once the record is written, where `HostProgram` prints `ready`.
    pub on_ready: Option<ReadyFn>,
    /// Clears this process's std handles before the pseudoconsole is made. Only for a real `--host` process.
    pub detach_std_handles: bool,
}

/// `SessionDeck.exe --host`: the spec on stdin, `ready` on stdout once the record is written.
/// 0 when the child ended, 1 when the host failed, 2 for a spec it could not read.
pub fn run() -> i32 {
    let mut json = String::new();
    let spec = match io::stdin().read_to_string(&mut json).map_err(|e| e.to_string()).and_then(|_| {
        match serde_json::from_str::<Option<HostSpec>>(&json) {
            Ok(Some(spec)) => Ok(spec),
            Ok(None) => Err("empty spec".to_string()),
            Err(e) => Err(e.to_string()),
        }
    }) {
        Ok(spec) => spec,
        Err(e) => {
            log(&format!("bad spec: {e}"));
            return 2;
        }
    };
    serve(spec)
}

/// Serves `spec` as a real `--host` process: `ready` goes to stdout, whose handle is taken before
/// the std handles are cleared for the pseudoconsole.
pub fn serve(spec: HostSpec) -> i32 {
    let stdout = unsafe { GetStdHandle(STD_OUTPUT_HANDLE) }
        .ok()
        .filter(|h| !h.is_invalid() && !h.0.is_null())
        .map(|h| h.0 as usize);
    serve_with(
        spec,
        ServeOptions {
            on_ready: Some(Box::new(move |_: &Ready| {
                if let Some(handle) = stdout {
                    write_ready(handle);
                }
            })),
            detach_std_handles: true,
            ..ServeOptions::default()
        },
    )
}

/// The handle is borrowed, never closed: the spawner reads `ready` as one line from this pipe.
fn write_ready(handle: usize) {
    let mut out = ManuallyDrop::new(unsafe { File::from_raw_handle(handle as *mut std::ffi::c_void) });
    let _ = out.write_all(b"ready\r\n");
    let _ = out.flush();
}

/// As [`serve`], with the process's seams supplied by the caller. Returns 1 when the host could not be started.
pub fn serve_with(spec: HostSpec, options: ServeOptions) -> i32 {
    let id = spec.id.clone();
    match Host::serve(spec, options) {
        Ok(code) => code,
        Err(e) => {
            log(&format!("host {id}: {e}"));
            1
        }
    }
}

// ---- the host ----

enum Out {
    Text(Vec<u8>),
    Binary(Vec<u8>),
    Close,
}

type Outbox = UnboundedSender<Out>;

fn send_text(out: &Outbox, data: Vec<u8>) {
    let _ = out.send(Out::Text(data));
}

struct Viewer {
    id: u64,
    out: Outbox,
    /// A viewer that answers none of the program's terminal queries (a phone through the gateway); the host answers for it.
    passive: bool,
    /// Names this viewer to whatever answers it later (a translated chat's answers come back on another thread).
    tag: String,
}

/// The viewers and what is shown to them, under one lock: an attach reads the scrollback and joins
/// under it, so a viewer gets each byte exactly once.
struct Viewers {
    list: Vec<Viewer>,
    /// What attached viewers show that the scrollback does not hold.
    live: Option<ChatLive>,
    /// Whether the transcript held more conversation than the scrollback was started with.
    chat_earlier: bool,
    /// Where the scrollback was last emptied.
    ring_floor: i64,
    /// Goes up each time the host serves another conversation.
    chat_epoch: i32,
}

/// A chat whose agent has no stream-json mode: this turns its protocol into the lines a viewer reads.
enum Agent {
    Codex(Box<CodexChat>),
    Acp(Box<AcpChat>),
}

impl Agent {
    fn chat(&mut self) -> &mut dyn ChatAgent {
        match self {
            Agent::Codex(c) => c.as_mut(),
            Agent::Acp(a) => a.as_mut(),
        }
    }

    fn view(&self) -> &dyn ChatAgent {
        match self {
            Agent::Codex(c) => c.as_ref(),
            Agent::Acp(a) => a.as_ref(),
        }
    }
}

/// What `lock(_record)` guards in the C# host: the record, the stream-json state and the translator.
struct State {
    record: HostRecord,
    chat: ChatStream,
    agent: Option<Agent>,
    last_written: Option<String>,
}

/// The conversation a chat host's CLI runs: its id, the command that starts the CLI on it, its transcript, and what to call it.
#[derive(Clone, Debug)]
struct Conversation {
    session: String,
    command: String,
    history_path: String,
    title: String,
}

#[derive(Default)]
struct Swap {
    /// The conversation to start when the CLI ends, asked for by a viewer.
    swap_to: Option<String>,
    /// The conversation the CLI was just started on and has not yet introduced itself in.
    unproven: Option<Conversation>,
    swapping: bool,
}

/// The conversation the CLI was last started on, its transcript, and the command that started it.
#[derive(Clone, Default)]
struct ChatPlace {
    session: String,
    history_path: String,
    command: String,
}

/// Control requests asked of the Claude CLI and not yet answered: id to the viewer that asked.
struct Asked<T> {
    prefix: &'static str,
    count: u64,
    open: HashMap<String, (Outbox, T)>,
}

impl<T> Asked<T> {
    fn new(prefix: &'static str) -> Self {
        Self { prefix, count: 0, open: HashMap::new() }
    }

    fn ask(&mut self, out: &Outbox, what: T) -> String {
        self.count += 1;
        let id = format!("{}{}", self.prefix, self.count);
        self.open.insert(id.clone(), (out.clone(), what));
        id
    }

    fn take(&mut self, id: &str) -> Option<(Outbox, T)> {
        self.open.remove(id)
    }
}

struct Pending {
    renames: Asked<String>,
    reloads: Asked<(String, HashMap<String, String>)>,
    mcp: Asked<(String, bool)>,
    rewinds: Asked<(String, bool)>,
    tasks: Asked<(String, String, String)>,
    cwd: Asked<(String, String)>,
    btw: Asked<(String, String)>,
}

impl Pending {
    fn new() -> Self {
        Self {
            renames: Asked::new(chat_stream::RENAME_PREFIX),
            reloads: Asked::new(chat_stream::RELOAD_PREFIX),
            mcp: Asked::new(chat_stream::MCP_PREFIX),
            rewinds: Asked::new(chat_stream::REWIND_PREFIX),
            tasks: Asked::new(chat_stream::TASK_CONTROL_PREFIX),
            cwd: Asked::new(chat_stream::CWD_PREFIX),
            btw: Asked::new(chat_stream::BTW_PREFIX),
        }
    }
}

#[derive(Default)]
struct Peers {
    table: Option<HashMap<u32, (u32, String)>>,
    at: Option<Instant>,
    logs: u32,
}

/// Wakes the host's timers when it ends, so none outlives it by a tick.
#[derive(Default)]
struct Stopper {
    stopped: Mutex<bool>,
    cv: Condvar,
}

impl Stopper {
    /// Waits `d`; true once the host has stopped.
    fn wait(&self, d: Duration) -> bool {
        let guard = lock(&self.stopped);
        let (guard, _) = self.cv.wait_timeout_while(guard, d, |s| !*s).unwrap_or_else(PoisonError::into_inner);
        *guard
    }

    fn stop(&self) {
        *lock(&self.stopped) = true;
        self.cv.notify_all();
    }
}

/// The asking viewer, as a handler that answers later needs it.
#[derive(Clone)]
struct Asker {
    out: Outbox,
    tag: String,
}

struct Host {
    spec: HostSpec,
    record_path: PathBuf,
    token: String,
    seed_bytes: usize,
    ring: Ring,
    is_chat: bool,
    has_agent: bool,
    pty: Option<ConPty>,
    /// The chat CLI; its lock is the one input to it is written under (`ChatInputLock`).
    pipe: Mutex<Option<Arc<PipeChild>>>,
    /// The output and error streams of the CLI just started, for the supervisor to read.
    pipe_streams: Mutex<Option<(File, File)>>,
    state: Mutex<State>,
    viewers: Mutex<Viewers>,
    /// Orders a resize against an attach so no viewer misses one.
    size_lock: Mutex<()>,
    /// Taken first by whoever asks the translator anything.
    agent_order: Mutex<()>,
    swap: Mutex<Swap>,
    place: Mutex<ChatPlace>,
    chat_errors: Mutex<String>,
    pending: Mutex<Pending>,
    kill_requested: AtomicBool,
    exited: AtomicBool,
    exit_code: AtomicU32,
    born: Instant,
    output_bytes: AtomicI64,
    /// Milliseconds after `born` of the last output, 0 for none yet.
    last_output_ms: AtomicI64,
    osc: Mutex<OscTitles>,
    peers: Mutex<Peers>,
    next_viewer: AtomicU64,
    connections: AtomicUsize,
    stopper: Stopper,
}

/// Counts a connection for as long as it is served, however its task ends.
struct Connection(Arc<Host>);

impl Drop for Connection {
    fn drop(&mut self) {
        self.0.connections.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Host {
    fn state(&self) -> MutexGuard<'_, State> {
        lock(&self.state)
    }

    fn viewers(&self) -> MutexGuard<'_, Viewers> {
        lock(&self.viewers)
    }

    fn claude_settings_path(spec: &HostSpec) -> PathBuf {
        let data = Path::new(&spec.hosts_dir).parent().map(Path::to_path_buf).unwrap_or_default();
        data.join("hook-settings").join(format!("{}.claude.json", spec.id))
    }

    /// The folder handed to agy as `--add-dir`, holding only this host's hooks.json.
    fn agy_hooks_dir(spec: &HostSpec) -> PathBuf {
        let data = Path::new(&spec.hosts_dir).parent().map(Path::to_path_buf).unwrap_or_default();
        data.join("hook-settings").join(format!("{}.agy", spec.id))
    }

    fn spawn_pipe(command: &str, cwd: &str) -> io::Result<(PipeChild, File, File)> {
        let mut child = PipeChild::spawn(command, cwd)?;
        let out = child.take_output().ok_or_else(|| io::Error::other("no output stream"))?;
        let err = child.take_error().ok_or_else(|| io::Error::other("no error stream"))?;
        Ok((child, out, err))
    }

    fn serve(spec: HostSpec, options: ServeOptions) -> io::Result<i32> {
        std::fs::create_dir_all(&spec.hosts_dir)?;
        let record_path = Path::new(&spec.hosts_dir).join(format!("{}.json", spec.id));
        let ring_bytes = spec.ring_bytes.max(SMALLEST_RING);
        let seed_bytes = ring_bytes / 2;

        let listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))?;
        let port = listener.local_addr()?.port();
        let token = new_token();

        let exe = match &options.exe_path {
            Some(exe) => exe.clone(),
            None => std::env::current_exe().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default(),
        };
        let hook_cmd = hooks::hook_command(&exe, port, &token);
        let mut command_line = spec.command_line.replace(hooks::COMMAND_PLACEHOLDER, &hook_cmd);
        if command_line.contains(hooks::CLAUDE_SETTINGS_PLACEHOLDER) {
            let settings = Self::claude_settings_path(&spec);
            if let Some(dir) = settings.parent() {
                std::fs::create_dir_all(dir)?;
            }
            std::fs::write(&settings, hooks::claude_settings_json(&hook_cmd))?;
            command_line = command_line
                .replace(hooks::CLAUDE_SETTINGS_PLACEHOLDER, &settings.to_string_lossy().replace('\\', "/"));
        }
        if command_line.contains(hooks::AGY_HOOKS_DIR_PLACEHOLDER) {
            let dir = Self::agy_hooks_dir(&spec);
            std::fs::create_dir_all(dir.join(".agents"))?;
            std::fs::write(dir.join(".agents").join("hooks.json"), hooks::agy_hooks_json(port, &token))?;
            command_line =
                command_line.replace(hooks::AGY_HOOKS_DIR_PLACEHOLDER, &dir.to_string_lossy().replace('\\', "/"));
        }

        let chat = spec.kind == CHAT_KIND;
        let data_dir = Path::new(&spec.hosts_dir).parent().map(Path::to_path_buf).unwrap_or_default();
        let mut pipe = None;
        if chat {
            let (child, out, err) = Self::spawn_pipe(&command_line, &spec.cwd)?;
            pipe = Some((Arc::new(child), out, err));
        }
        let agent = if chat && spec.provider == "Codex" {
            let mut codex = CodexChat::new(
                spec.cwd.clone(),
                spec.session_id.clone(),
                spec.restore_model.clone(),
                spec.restore_effort.clone(),
                spec.restore_mode.clone(),
                seed_bytes,
            );
            if spec.session_id.is_empty() && !spec.title.is_empty() {
                codex = codex.with_initial_title(&spec.title);
            }
            Some(Agent::Codex(Box::new(codex)))
        } else if chat && AcpChat::speaks(&spec.provider) {
            let mut acp = AcpChat::new(
                &spec.provider,
                &spec.cwd,
                &spec.session_id,
                &spec.restore_model,
                &spec.restore_effort,
                &spec.restore_mode,
            )
            .with_budget(seed_bytes)
            .with_names(Box::new(FileChatNames::new(&data_dir, spec.provider.clone())));
            if spec.session_id.is_empty() && !spec.title.is_empty() {
                acp = acp.with_initial_title(&spec.title);
            }
            if spec.provider == "Agy" {
                acp = acp.with_disk(Box::new(AgyDisk::new(
                    (!spec.agy_brain.is_empty()).then(|| PathBuf::from(&spec.agy_brain)),
                )));
            }
            Some(Agent::Acp(Box::new(acp)))
        } else {
            None
        };

        // A terminal only: a chat's CLI is the one on the pipes, whoever speaks its protocol.
        let mut pty = None;
        let mut pty_output = None;
        if !chat {
            if options.detach_std_handles {
                detach_std_handles();
            }
            let mut p = ConPty::spawn(&command_line, &spec.cwd, spec.cols, spec.rows)?;
            pty_output = p.take_output();
            pty = Some(p);
        }

        let routing = match &options.routing_env {
            Some(read) => routing_env_for(&spec.provider, |n| read(n)),
            None => routing_env_for(&spec.provider, |n| std::env::var(n).ok()),
        };
        let started_at = Utc::now();
        let mut record = HostRecord {
            id: spec.id.clone(),
            session_id: spec.session_id.clone(),
            provider: spec.provider.clone(),
            command_line: spec.command_line.clone(),
            cwd: spec.cwd.clone(),
            host_pid: std::process::id(),
            host_start_ticks: liveness::current_process_start_ticks(),
            host_bin: Path::new(&exe).parent().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default(),
            profile: spec.profile.clone(),
            protocol: HostRecord::CURRENT_PROTOCOL,
            kind: spec.kind.clone(),
            chat_revision: if chat { CHAT_REVISION } else { 0 },
            routing_env: Some(routing.unwrap_or_default()),
            child_pid: match (&pipe, &pty) {
                (Some((p, _, _)), _) => p.pid(),
                (_, Some(p)) => p.pid(),
                _ => 0,
            },
            transcript_path: if chat { spec.history_path.clone() } else { String::new() },
            port,
            token: token.clone(),
            started_at,
            title: if chat && spec.session_id.is_empty() && !spec.title.is_empty() { clean(&spec.title) } else { spec.title.clone() },
            ..HostRecord::default()
        };
        // A resumed agy conversation fires no SessionStart; it sits at its prompt until spoken to.
        if spec.provider == "Agy" && spec.command_line.contains(hooks::AGY_HOOKS_DIR_PLACEHOLDER) {
            record.agent_status = "idle".to_string();
            record.status_at = Some(started_at);
        }
        if chat {
            // The CLI reports nothing until it is spoken to: a chat session starts out waiting for the person.
            record.agent_status = "idle".to_string();
            record.status_at = Some(started_at);
        }

        let has_agent = agent.is_some();
        let (pipe_child, pipe_streams) = match pipe {
            Some((child, out, err)) => (Some(child), Some((out, err))),
            None => (None, None),
        };
        let host = Arc::new(Host {
            record_path,
            token: token.clone(),
            seed_bytes,
            ring: Ring::new(ring_bytes),
            is_chat: chat,
            has_agent,
            pty,
            pipe: Mutex::new(pipe_child),
            pipe_streams: Mutex::new(pipe_streams),
            state: Mutex::new(State { record, chat: ChatStream::new(), agent, last_written: None }),
            viewers: Mutex::new(Viewers {
                list: Vec::new(),
                live: chat.then(|| ChatLive::new(has_agent)),
                chat_earlier: false,
                ring_floor: 0,
                chat_epoch: 0,
            }),
            size_lock: Mutex::new(()),
            agent_order: Mutex::new(()),
            swap: Mutex::new(Swap::default()),
            place: Mutex::new(ChatPlace {
                session: spec.session_id.clone(),
                history_path: spec.history_path.clone(),
                command: command_line.clone(),
            }),
            chat_errors: Mutex::new(String::new()),
            pending: Mutex::new(Pending::new()),
            kill_requested: AtomicBool::new(false),
            exited: AtomicBool::new(false),
            exit_code: AtomicU32::new(0),
            born: Instant::now(),
            output_bytes: AtomicI64::new(0),
            last_output_ms: AtomicI64::new(0),
            osc: Mutex::new(OscTitles::default()),
            peers: Mutex::new(Peers::default()),
            next_viewer: AtomicU64::new(1),
            connections: AtomicUsize::new(0),
            stopper: Stopper::default(),
            spec,
        });

        if chat {
            let seed = chat_transcript::before(
                Path::new(&host.spec.history_path),
                i64::MAX,
                seed_bytes,
                i32::MAX as usize,
            );
            let mut v = host.viewers();
            v.chat_earlier = seed.next >= 0;
            for line in &seed.lines {
                host.append_chat_line_locked(&mut v, line);
            }
        }
        host.write_record();
        if let Some(ready) = options.on_ready {
            ready(&Ready { port, token, record_path: host.record_path.clone() });
        }

        let mut threads = Vec::new();
        if chat {
            // One thread sees the CLI through its life, and through each conversation it is started again on.
            let h = host.clone();
            threads.push(spawn_named("chat-child", move || h.chat_supervise()));
        } else {
            let h = host.clone();
            let output = pty_output.ok_or_else(|| io::Error::other("the pseudoconsole has no output"))?;
            threads.push(spawn_named("pty-read", move || h.read_loop(output)));
            if !host.spec.initial_prompt.is_empty() {
                let h = host.clone();
                let prompt = host.spec.initial_prompt.clone();
                spawn_named("initial-prompt", move || h.type_when_quiet(&prompt));
            }
            let h = host.clone();
            threads.push(spawn_named("pty-wait", move || {
                if let Some(pty) = &h.pty {
                    let code = pty.wait_for_exit();
                    h.exit_code.store(code, Ordering::SeqCst);
                    h.exited.store(true, Ordering::SeqCst);
                    pty.close_pseudo_console();
                }
            }));
        }

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("sd-host-io")
            .enable_all()
            .build()?;
        listener.set_nonblocking(true)?;
        let accept = {
            let _guard = runtime.enter();
            let listener = TcpListener::from_std(listener)?;
            runtime.spawn(accept_loop(host.clone(), listener))
        };

        for t in threads {
            let _ = t.join();
        }

        let code = host.exit_code.load(Ordering::SeqCst);
        if chat {
            let errors = lock(&host.chat_errors).trim().to_string();
            // Nothing more will be said: what was half said is kept, so a viewer that comes later reads it too.
            {
                let mut v = host.viewers();
                let now = Utc::now();
                let cuts = v.live.as_mut().map(|l| l.ending(now)).unwrap_or_default();
                for cut in &cuts {
                    host.append_chat_line_locked(&mut v, cut);
                }
            }
            if !errors.is_empty() {
                host.append_chat_line(&host_line("stderr", &errors));
            }
        }
        {
            let mut st = host.state();
            st.record.exit_code = Some(code);
            st.record.exited_at = Some(Utc::now());
        }
        host.write_record();
        let _ = std::fs::remove_file(Self::claude_settings_path(&host.spec));
        let _ = std::fs::remove_dir_all(Self::agy_hooks_dir(&host.spec));
        host.broadcast_text(exit_frame(code));
        for viewer in &host.viewers().list {
            let _ = viewer.out.send(Out::Close);
        }
        host.stopper.stop();
        accept.abort();
        let deadline = Instant::now() + Duration::from_secs(2);
        while host.connections.load(Ordering::SeqCst) > 0 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        runtime.shutdown_timeout(Duration::from_millis(500));
        if let Some(pipe) = lock(&host.pipe).as_ref() {
            pipe.kill_tree();
        }
        Ok(0)
    }

    // ---- terminal ----

    /// Ready means: the CLI has drawn something, has been quiet for two seconds, is not showing a
    /// folder-trust question, and (Claude) has reported its first hook event. Waits up to five minutes.
    fn type_when_quiet(&self, prompt: &str) {
        let deadline = Instant::now() + Duration::from_secs(5 * 60);
        let claude = self.state().record.provider.eq_ignore_ascii_case("Claude");
        while Instant::now() < deadline && !self.exited.load(Ordering::SeqCst) {
            thread::sleep(Duration::from_millis(250));
            let bytes = self.output_bytes.load(Ordering::SeqCst);
            let last = self.last_output_ms.load(Ordering::SeqCst);
            if bytes < 200 || last == 0 {
                continue;
            }
            if self.millis() - last < 2000 {
                continue;
            }
            if claude && self.state().record.hook_events == 0 {
                continue;
            }
            let (_, tail) = self.ring.since((self.ring.end() - 6000).max(0));
            let recent = String::from_utf8_lossy(&tail).to_lowercase();
            if recent.contains("trust this folder") || recent.contains("trust") && recent.contains("enter to confirm") {
                continue;
            }
            let Some(pty) = &self.pty else { return };
            let typed = prompt.replace("\r\n", "\n").replace('\n', " ");
            let sent = pty.write_input(typed.as_bytes()).and_then(|()| {
                thread::sleep(Duration::from_millis(400));
                pty.write_input(b"\r")
            });
            if let Err(e) = sent {
                log(&format!("initial prompt: {e}"));
            }
            return;
        }
    }

    fn millis(&self) -> i64 {
        (self.born.elapsed().as_millis() as i64).max(1)
    }

    fn read_loop(&self, mut output: File) {
        let mut buf = vec![0u8; 65536];
        loop {
            let n = match output.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => n,
            };
            let chunk = &buf[..n];
            self.output_bytes.fetch_add(n as i64, Ordering::SeqCst);
            self.last_output_ms.store(self.millis(), Ordering::SeqCst);
            self.append_and_send(chunk);
            self.scan_title(chunk);
            let host_answers = host_answers_queries(self.viewers().list.iter().map(|v| v.passive));
            if host_answers
                && chunk.windows(DSR_QUERY.len()).any(|w| w == DSR_QUERY)
                && let Some(pty) = &self.pty
            {
                let _ = pty.write_input(DSR_REPLY);
            }
        }
    }

    fn scan_title(&self, chunk: &[u8]) {
        let titles = lock(&self.osc).feed(chunk);
        for title in titles {
            // A pane given a name keeps it over the shell's own path; a CLI that titles itself still wins.
            let shell_path = title_marks::is_exe_path(&title) && !self.spec.title.is_empty();
            let renamed = {
                let mut st = self.state();
                if title.is_empty() || title == st.record.title || shell_path {
                    continue;
                }
                // A spinner frame changes only the leading mark; the record on disk keeps the name it has.
                let renamed = !title_marks::same_name(&title, &st.record.title);
                st.record.title = title.clone();
                renamed
            };
            if renamed {
                self.write_record();
            }
            self.broadcast_text(title_frame(&title));
        }
    }

    /// Into the scrollback and out to every viewer as one step, under the lock an attach takes.
    fn append_and_send(&self, data: &[u8]) {
        let v = self.viewers();
        self.ring.append(data);
        for c in &v.list {
            let _ = c.out.send(Out::Binary(data.to_vec()));
        }
    }

    // ---- chat lines ----

    /// A line of the conversation: into the scrollback and to every viewer, after whatever was half said when it ends a turn.
    fn append_chat_line(&self, line: &[u8]) {
        let mut v = self.viewers();
        self.append_chat_line_locked(&mut v, line);
    }

    fn append_chat_line_locked(&self, v: &mut Viewers, line: &[u8]) {
        let kept = match v.live.as_mut() {
            Some(live) => live.keep(line, Utc::now()),
            None => vec![line.to_vec()],
        };
        for k in kept {
            let mut framed = k;
            framed.push(b'\n');
            self.ring.append(&framed);
            for c in &v.list {
                let _ = c.out.send(Out::Binary(framed.clone()));
            }
        }
    }

    /// A line for the viewers attached now, noted under the lock a viewer attaches under.
    fn say_live(&self, line: &[u8]) {
        let frame = live_frame(line);
        let mut v = self.viewers();
        if let Some(live) = v.live.as_mut() {
            live.said(line);
        }
        for c in &v.list {
            send_text(&c.out, frame.clone());
        }
    }

    fn broadcast_text(&self, data: Vec<u8>) {
        for c in &self.viewers().list {
            send_text(&c.out, data.clone());
        }
    }

    fn current_pipe(&self) -> Option<Arc<PipeChild>> {
        lock(&self.pipe).clone()
    }

    // ---- the chat CLI's life ----

    /// Sees the CLI through its life, and through each conversation it is started again on. Only
    /// the child and the scrollback change, and those only once the CLI has introduced itself on the
    /// new conversation; if it ends without doing so, the conversation before it is started again.
    fn chat_supervise(self: &Arc<Self>) {
        let (mut mode, mut effort) = (self.spec.restore_mode.clone(), self.spec.restore_effort.clone());
        let mut prompt = self.spec.initial_prompt.clone();
        let mut timers = false;
        loop {
            let Some(pipe) = self.current_pipe() else { return };
            let Some((output, error)) = lock(&self.pipe_streams).take() else { return };
            let (read_done, reader_done) = mpsc::channel::<()>();
            let h = self.clone();
            let reader = spawn_named("chat-read", move || {
                h.chat_read_loop(output);
                let _ = read_done.send(());
            });
            let (errors_done, drained) = mpsc::channel::<()>();
            let h = self.clone();
            spawn_named("chat-stderr", move || {
                h.drain_chat_errors(error);
                let _ = errors_done.send(());
            });
            if self.has_agent {
                self.agent(|a, _| a.chat().start());
                if !timers {
                    timers = true;
                    self.start_agent_timers();
                }
                if !prompt.is_empty() {
                    self.agent_input(&chat_stream::user_line(&prompt));
                }
            } else {
                // What the CLI offers and what is in force, asked once so every viewer can be told without asking itself.
                self.write_chat_input(&chat_stream::initialize_line());
                for line in chat_stream::restore_lines(&mode, &effort) {
                    self.write_chat_input(&line);
                }
                self.write_chat_input(&chat_stream::settings_line());
                if !prompt.is_empty() {
                    self.write_chat_input(&chat_stream::user_line(&prompt));
                }
            }
            prompt.clear();
            // A kill that arrived while the CLI was between conversations found nothing to end.
            if self.kill_requested.load(Ordering::SeqCst) {
                pipe.kill_tree();
            }

            let code = pipe.wait_for_exit();
            // Something the CLI started can hold the output pipe open past the CLI's own exit.
            if reader_done.recv_timeout(Duration::from_secs(3)).is_err() {
                pipe.kill_tree();
            }
            let _ = reader.join();
            let _ = drained.recv_timeout(Duration::from_secs(3));

            let (picked, silent) = {
                let mut s = lock(&self.swap);
                (s.swap_to.take(), s.unproven.take())
            };
            // The mode and effort are what the session was in a moment ago; the CLI that reported them is gone.
            {
                let st = self.state();
                (mode, effort) = (st.record.permission_mode.clone(), st.record.effort.clone());
            }
            let mut started = false;
            if self.kill_requested.load(Ordering::SeqCst) {
            } else if let Some(picked) = picked {
                started = self.begin(self.conversation_for(&picked), true, "")
                    || self.begin(self.current_conversation(), false, "Could not resume that conversation.");
            } else if silent.is_some() {
                let said = lock(&self.chat_errors).trim().to_string();
                let note = if said.is_empty() {
                    "Could not resume that conversation.".to_string()
                } else {
                    format!("Could not resume that conversation: {said}")
                };
                started = self.begin(self.current_conversation(), false, &note);
            }
            drop(pipe);
            if started {
                continue;
            }
            let mut s = lock(&self.swap);
            s.swapping = false;
            self.exit_code.store(code, Ordering::SeqCst);
            self.exited.store(true, Ordering::SeqCst);
            return;
        }
    }

    fn start_agent_timers(self: &Arc<Self>) {
        // An agent can go on working and speaking after it has ended its turn: the translator is told that time is passing.
        let h = self.clone();
        spawn_named("agent-tick", move || {
            while !h.stopper.wait(Duration::from_secs(1)) {
                if h.exited.load(Ordering::SeqCst) {
                    break;
                }
                h.agent(|a, record| a.chat().tick(record, Utc::now()));
            }
        });
        // Antigravity writes its subagents' and swarm's steps to disk: they are read there and handed to the translator.
        if self.spec.provider != "Agy" || !matches!(self.state().agent, Some(Agent::Acp(_))) {
            return;
        }
        let brain = (!self.spec.agy_brain.is_empty()).then(|| PathBuf::from(&self.spec.agy_brain));
        let h = self.clone();
        spawn_named("agy-watch", move || {
            let mut watch = AgyWatch::new(AgyDisk::new(brain));
            while !h.stopper.wait(Duration::from_secs(1)) {
                if h.exited.load(Ordering::SeqCst) {
                    break;
                }
                let session = h.state().record.session_id.clone();
                if let Some(news) = watch.look(&session, Utc::now()) {
                    h.agent(move |a, record| match a {
                        Agent::Acp(acp) => acp.outside(news, record, Utc::now()),
                        Agent::Codex(_) => Vec::new(),
                    });
                }
            }
        });
    }

    /// The conversation served now, as something to start the CLI on again. Once it has a transcript
    /// the CLI refuses to start a session under its id and resumes it instead.
    fn current_conversation(&self) -> Conversation {
        let (session, title, model) = {
            let st = self.state();
            (st.record.session_id.clone(), st.record.title.clone(), st.record.model.clone())
        };
        let path = self.chat_transcript_path();
        let resumable =
            !self.spec.chat_resume_command.is_empty() && is_session_id(&session) && Path::new(&path).is_file();
        let command = if resumable { self.resume_command(&session, &model) } else { lock(&self.place).command.clone() };
        Conversation { session, command, history_path: path, title }
    }

    fn conversation_for(&self, session: &str) -> Conversation {
        let model = self.state().record.model.clone();
        let dir = dir_of(&lock(&self.place).history_path);
        let path = chat_sessions::transcript_of(Path::new(&dir), session)
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        let title = if path.is_empty() { String::new() } else { chat_sessions::title(Path::new(&path)).unwrap_or_default() };
        Conversation { session: session.to_string(), command: self.resume_command(session, &model), history_path: path, title }
    }

    /// The command that brings the CLI up on a conversation: the spawner's, with the model the chat is on unless the launcher names its own.
    fn resume_command(&self, session: &str, model: &str) -> String {
        chat_sessions::command(&self.spec.chat_resume_command, session, if self.spec.chat_model_fixed { "" } else { model })
    }

    /// Starts the CLI on a conversation. One that is `unproven` changes nothing a viewer sees until the
    /// CLI introduces itself. Otherwise it is the conversation already served, started again: the
    /// scrollback stands and `note` is added to it. False when the CLI could not be started at all.
    fn begin(&self, c: Conversation, unproven: bool, note: &str) -> bool {
        if c.command.is_empty() {
            return false;
        }
        let (fresh, out, err) = match Self::spawn_pipe(&c.command, &self.spec.cwd) {
            Ok(started) => started,
            Err(e) => {
                log(&format!("start {}: {e}", c.session));
                return false;
            }
        };
        let pid = fresh.pid();
        *lock(&self.pipe_streams) = Some((out, err));
        *lock(&self.pipe) = Some(Arc::new(fresh));
        lock(&self.chat_errors).clear();
        {
            let mut st = self.state();
            st.chat.new_conversation();
            st.record.child_pid = pid;
            st.record.agent_status = "idle".to_string();
            st.record.status_at = Some(Utc::now());
            st.record.last_tool.clear();
            st.record.last_event.clear();
        }
        if !unproven {
            lock(&self.place).command = c.command.clone();
        }
        let session = c.session.clone();
        {
            let mut s = lock(&self.swap);
            s.unproven = unproven.then_some(c);
            if !unproven {
                s.swapping = false;
            }
        }
        self.write_record();
        log(&format!("started on {session} child={pid} unproven={unproven}"));
        if !note.is_empty() {
            self.append_chat_line(&host_line("stderr", note));
            self.broadcast_text(refused_frame("", note));
        }
        true
    }

    /// The CLI has introduced itself on the conversation it was started on: the record names it, the
    /// scrollback is emptied and filled from its transcript, and every viewer is told to start over.
    fn serve_conversation(&self, c: Conversation) {
        let seed = chat_transcript::before(Path::new(&c.history_path), i64::MAX, self.seed_bytes, i32::MAX as usize);
        {
            let mut st = self.state();
            st.record.session_id = c.session.clone();
            st.record.transcript_path = c.history_path.clone();
            st.record.command_line = c.command.clone();
            st.record.title = c.title.clone();
        }
        *lock(&self.place) =
            ChatPlace { session: c.session.clone(), history_path: c.history_path.clone(), command: c.command.clone() };
        let epoch = {
            let mut v = self.viewers();
            v.chat_earlier = seed.next >= 0;
            if let Some(live) = v.live.as_mut() {
                live.reset();
            }
            v.ring_floor = self.ring.clear();
            v.chat_epoch += 1;
            let snapshot = snapshot_json(
                v.ring_floor,
                v.ring_floor,
                &c.title,
                0,
                0,
                CHAT_KIND,
                CHAT_REVISION,
                &c.session,
                v.chat_earlier,
                v.chat_epoch,
                false,
            )
            .into_bytes();
            for viewer in &v.list {
                send_text(&viewer.out, snapshot.clone());
            }
            for line in &seed.lines {
                self.append_chat_line_locked(&mut v, line);
            }
            v.chat_epoch
        };
        lock(&self.swap).swapping = false;
        self.write_record();
        log(&format!("serving {} epoch={epoch}", c.session));
    }

    /// As [`Self::serve_conversation`], for a translated chat: the agent has moved to another conversation and said what it holds.
    fn serve_seed(&self, seed: &ChatSeed) {
        let epoch = {
            let mut v = self.viewers();
            v.chat_earlier = seed.earlier;
            if let Some(live) = v.live.as_mut() {
                live.reset();
            }
            v.ring_floor = self.ring.clear();
            v.chat_epoch += 1;
            let snapshot = snapshot_json(
                v.ring_floor,
                v.ring_floor,
                &seed.title,
                0,
                0,
                CHAT_KIND,
                CHAT_REVISION,
                &seed.session,
                v.chat_earlier,
                v.chat_epoch,
                false,
            )
            .into_bytes();
            let (goal, states) = {
                let st = self.state();
                match st.agent.as_ref() {
                    Some(a) => (a.view().goal_frame(), a.view().state_frames()),
                    None => (String::new(), Vec::new()),
                }
            };
            for viewer in &v.list {
                send_text(&viewer.out, snapshot.clone());
                if !goal.is_empty() {
                    send_text(&viewer.out, goal.clone().into_bytes());
                }
                for frame in states.iter().filter(|f| !f.is_empty()) {
                    send_text(&viewer.out, frame.clone().into_bytes());
                }
            }
            for line in &seed.lines {
                self.append_chat_line_locked(&mut v, line);
            }
            v.chat_epoch
        };
        log(&format!("serving {} epoch={epoch}", seed.session));
    }

    /// Asks the translator for what follows from something and carries it out. What one thing leads
    /// to is kept and shown before the next is worked out; what goes to the agent is written last and
    /// outside every lock, since a write waits while the agent is not reading.
    fn agent<F>(&self, what: F)
    where
        F: FnOnce(&mut Agent, &mut HostRecord) -> Vec<ChatEffect>,
    {
        let order = lock(&self.agent_order);
        let (effects, changed) = {
            let mut st = self.state();
            let State { record, agent, .. } = &mut *st;
            let Some(agent) = agent.as_mut() else { return };
            let before = ChatStream::signature(record);
            let effects = what(agent, record);
            let changed = ChatStream::signature(record) != before;
            (effects, changed)
        };
        for effect in &effects {
            match effect.kind {
                // A message with no time of its own is being said now; stamped before it is kept.
                ChatEffectKind::Durable => self.append_chat_line(&stamped_now(&effect.data, Utc::now())),
                ChatEffectKind::Live => self.say_live(&effect.data),
                ChatEffectKind::Frame => self.broadcast_text(effect.data.clone()),
                ChatEffectKind::Reset => {
                    if let Some(seed) = &effect.seed {
                        self.serve_seed(seed);
                    }
                }
                ChatEffectKind::Reply => {
                    let asker = self.viewers().list.iter().find(|c| c.tag == effect.tag).map(|c| c.out.clone());
                    if let Some(out) = asker {
                        send_text(&out, effect.data.clone());
                    }
                }
                ChatEffectKind::ToCli => {}
            }
        }
        drop(order);
        for effect in effects.iter().filter(|e| e.kind == ChatEffectKind::ToCli) {
            self.write_chat_input(&String::from_utf8_lossy(&effect.data));
        }
        if changed {
            self.write_record();
        }
    }

    fn agent_input(&self, line: &str) {
        match serde_json::from_str::<Value>(line) {
            Ok(root) => self.agent(|a, record| a.chat().from_viewer(&root, record, Utc::now())),
            Err(e) => log(&format!("message: {e}")),
        }
    }

    fn chat_read_loop(&self, mut output: File) {
        let mut buf = vec![0u8; 65536];
        let mut partial = Vec::new();
        loop {
            let n = match output.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => n,
            };
            for &b in &buf[..n] {
                if b == b'\n' {
                    self.chat_line(&partial);
                    partial.clear();
                } else {
                    partial.push(b);
                }
            }
        }
        if !partial.is_empty() {
            self.chat_line(&partial);
        }
    }

    fn chat_line(&self, raw: &[u8]) {
        let mut length = raw.len();
        while length > 0 && (raw[length - 1] == b'\r' || raw[length - 1] == b' ') {
            length -= 1;
        }
        if length == 0 {
            return;
        }
        let line = &raw[..length];
        if self.has_agent {
            // The agent speaks only JSON-RPC on this pipe; anything else is noise.
            if let Ok(message) = serde_json::from_slice::<Value>(line) {
                self.agent(|a, record| a.chat().from_cli(&message, record, Utc::now()));
            }
            return;
        }
        let root = match serde_json::from_slice::<Value>(line) {
            Ok(root) if root.is_object() => root,
            _ => {
                if lock(&self.swap).unproven.is_none() {
                    self.append_chat_line(&host_line("output", &String::from_utf8_lossy(line)));
                }
                return;
            }
        };
        let (proven, unproven) = {
            let mut s = lock(&self.swap);
            let unproven = s.unproven.is_some();
            let proven = if unproven && ChatStream::introduces(&root) { s.unproven.take() } else { None };
            (proven, unproven)
        };
        if let Some(c) = proven {
            self.serve_conversation(c);
        } else if unproven {
            // What a CLI says before it has introduced itself is not part of the conversation still served.
            return;
        }
        if let Some(a) = chat_stream::rename_answer(&root) {
            return self.renamed(a);
        }
        if let Some(a) = chat_stream::reload_answer(&root) {
            return self.reloaded(a);
        }
        if let Some(a) = chat_stream::mcp_answer(&root) {
            return self.mcp_answered(a);
        }
        if let Some(a) = chat_stream::rewind_answer(&root) {
            return self.rewound(a);
        }
        if let Some(a) = chat_stream::task_control_answer(&root) {
            return self.task_control_answered(a);
        }
        if let Some(a) = chat_stream::cwd_answer(&root) {
            return self.cwd_answered(a);
        }
        if let Some(a) = chat_stream::btw_answer(&root) {
            return self.btw_answered(a);
        }
        let (durable, change, renamed, catalog, settings, tasks) = {
            let mut st = self.state();
            let State { record, chat, .. } = &mut *st;
            let title = record.title.clone();
            let durable = chat.durable(&root);
            let change = chat.apply(&root, record, Utc::now());
            let renamed = (record.title != title).then(|| record.title.clone());
            let catalog = change.catalog.then(|| chat.catalog_frame());
            let settings = change.settings.then(|| chat.settings_frame());
            let tasks = change.tasks.then(|| chat.tasks_frame());
            (durable, change, renamed, catalog, settings, tasks)
        };
        let decline = ChatStream::decline(&root);
        let own_answer = ChatStream::answers_the_host(&root);
        if change.record {
            self.write_record();
        }
        if let Some(title) = renamed {
            self.broadcast_text(title_frame(&title));
        }
        for frame in [catalog, settings, tasks].into_iter().flatten() {
            self.broadcast_text(frame.into_bytes());
        }
        if durable {
            self.append_chat_line(&ChatStream::for_ring(line));
        } else if !own_answer {
            self.say_live(line);
        }
        if let Some(decline) = decline {
            self.write_chat_input(&decline);
        }
        if change.refresh {
            self.write_chat_input(&chat_stream::settings_line());
        }
    }

    fn write_chat_input(&self, line: &str) {
        let mut bytes = Vec::with_capacity(line.len() + 1);
        bytes.extend_from_slice(line.as_bytes());
        bytes.push(b'\n');
        let pipe = lock(&self.pipe);
        if let Some(p) = pipe.as_ref()
            && let Err(e) = p.write_input(&bytes)
        {
            log(&format!("chat input: {e}"));
        }
    }

    /// What the CLI says outside the protocol: kept to its last few kilobytes, shown when it ends.
    fn drain_chat_errors(&self, mut error: File) {
        let mut buf = [0u8; 4096];
        loop {
            let n = match error.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => n,
            };
            let mut kept = lock(&self.chat_errors);
            kept.push_str(&String::from_utf8_lossy(&buf[..n]));
            if kept.len() > CHAT_ERRORS_KEPT {
                let mut cut = kept.len() - CHAT_ERRORS_KEPT;
                while !kept.is_char_boundary(cut) {
                    cut += 1;
                }
                kept.drain(..cut);
            }
        }
    }

    /// The transcript of the conversation this host runs now: beside the one it started with, under the id the CLI last reported.
    fn chat_transcript_path(&self) -> String {
        let place = lock(&self.place).clone();
        let dir = dir_of(&place.history_path);
        let session = self.state().record.session_id.clone();
        if dir.is_empty() || session.is_empty() || session == place.session {
            place.history_path
        } else {
            Path::new(&dir).join(format!("{session}.jsonl")).to_string_lossy().into_owned()
        }
    }

    // ---- the server ----

    fn attach(&self, viewer: Viewer, after: i64) {
        // Size and registration under one lock: a resize between them would be announced to every viewer but this one.
        let _size = lock(&self.size_lock);
        let mut v = self.viewers();
        let (start, data) = self.ring.since(after);
        let end = start + data.len() as i64;
        let snapshot = if self.is_chat {
            let (title, session) = {
                let st = self.state();
                (st.record.title.clone(), st.record.session_id.clone())
            };
            snapshot_json(
                start,
                end,
                &title,
                0,
                0,
                CHAT_KIND,
                CHAT_REVISION,
                &session,
                v.chat_earlier || self.ring.start() > v.ring_floor,
                v.chat_epoch,
                start > v.ring_floor,
            )
        } else {
            let title = self.state().record.title.clone();
            let (cols, rows) = self.pty.as_ref().map_or((0, 0), |p| (p.cols() as i32, p.rows() as i32));
            terminal_snapshot_json(start, end, &title, cols, rows)
        };
        send_text(&viewer.out, snapshot.into_bytes());
        if !data.is_empty() {
            let _ = viewer.out.send(Out::Binary(data));
        }
        if self.is_chat {
            let (catalog, settings, goal, tasks, states) = {
                let st = self.state();
                match st.agent.as_ref() {
                    Some(a) => {
                        let a = a.view();
                        (a.catalog_frame(), a.settings_frame(), a.goal_frame(), String::new(), a.state_frames())
                    }
                    None => (st.chat.catalog_frame(), st.chat.settings_frame(), String::new(), st.chat.tasks_frame(), Vec::new()),
                }
            };
            if !catalog.is_empty() {
                send_text(&viewer.out, catalog.into_bytes());
            }
            send_text(&viewer.out, settings.into_bytes());
            for frame in [goal, tasks].into_iter().chain(states).filter(|f| !f.is_empty()) {
                send_text(&viewer.out, frame.into_bytes());
            }
            // After the scrollback, what is being said right now: this viewer then shows what the others do.
            for said in v.live.as_ref().map(ChatLive::now).unwrap_or_default() {
                send_text(&viewer.out, live_frame(&said));
            }
        }
        v.list.push(viewer);
    }

    fn handle_message(&self, payload: &[u8], viewer: &Asker) {
        let root = match serde_json::from_slice::<Value>(payload) {
            Ok(root) => root,
            Err(e) => return log(&format!("message: {e}")),
        };
        let exited = self.exited.load(Ordering::SeqCst);
        let request = text(&root, "request").to_string();
        let tag = viewer.tag.clone();
        let reply = |value: Value| send_text(&viewer.out, to_bytes(&value));
        match text(&root, "type") {
            "history" if self.is_chat => {
                if self.has_agent {
                    let uuid = text(&root, "uuid").to_string();
                    self.agent(|a, _| a.chat().history(&request, &uuid, &tag));
                } else {
                    self.send_history(viewer, &root);
                }
            }
            "sessions" if self.is_chat => {
                if self.has_agent {
                    self.agent(|a, _| a.chat().sessions(&request, &tag));
                } else {
                    self.send_sessions(viewer, &request);
                }
            }
            "resume" if self.is_chat => {
                let session = text(&root, "session").to_string();
                if self.has_agent {
                    self.agent(|a, _| a.chat().resume(&request, &session, &tag));
                } else {
                    self.request_resume(viewer, &request, &session);
                }
            }
            "rename" if self.is_chat => self.rename(viewer, &request, text(&root, "name")),
            "commands" if self.is_chat => {
                if exited {
                    send_text(&viewer.out, no_commands_frame(&request, ENDED));
                } else if self.has_agent {
                    self.agent(|a, _| a.chat().commands(&request, &tag));
                } else {
                    self.reload_commands(viewer, &request);
                }
            }
            "mcp" if self.is_chat => {
                if exited {
                    reply(json!({ "type": "mcp", "request": request, "ok": false, "error": ENDED }));
                } else if self.has_agent {
                    self.agent(|a, _| a.chat().mcp(&request, &root, &tag));
                } else {
                    self.claude_mcp(viewer, &request, &root);
                }
            }
            "fork" if self.is_chat => {
                let (message_id, turn_id) = (text(&root, "messageId"), text(&root, "turnId"));
                if exited {
                    reply(json!({ "type": "forked", "request": request, "ok": false, "error": ENDED }));
                } else if self.has_agent {
                    self.agent(|a, _| a.chat().fork(&request, message_id, turn_id, &tag));
                } else {
                    reply(json!({ "type": "forked", "request": request, "ok": false, "error": "Claude chats do not support in-session forking yet." }));
                }
            }
            "rewind" if self.is_chat => {
                let (message_id, turn_id) = (text(&root, "messageId"), text(&root, "turnId"));
                let dry_run = root.get("dryRun") == Some(&Value::Bool(true));
                if exited {
                    reply(json!({ "type": "rewound", "request": request, "ok": false, "dryRun": dry_run, "error": ENDED }));
                } else if self.has_agent {
                    self.agent(|a, _| a.chat().rewind(&request, message_id, turn_id, dry_run, &tag));
                } else {
                    self.claude_rewind(viewer, &request, message_id, dry_run);
                }
            }
            "task_action" if self.is_chat => {
                let (action, task_id, tool_use_id) = (text(&root, "action"), text(&root, "taskId"), text(&root, "toolUseId"));
                if exited {
                    reply(json!({ "type": "task_result", "request": request, "ok": false, "action": action, "taskId": task_id, "error": ENDED }));
                } else if self.has_agent {
                    reply(json!({ "type": "task_result", "request": request, "ok": false, "action": action, "taskId": task_id, "error": "Task controls are supported on Claude chats." }));
                } else {
                    self.claude_task_action(viewer, &request, action, task_id, tool_use_id);
                }
            }
            "set_cwd" if self.is_chat => {
                let path = text(&root, "path");
                if exited {
                    reply(json!({ "type": "cwd_changed", "request": request, "ok": false, "error": ENDED }));
                } else if self.has_agent {
                    reply(json!({ "type": "cwd_changed", "request": request, "ok": false, "error": "/cd is supported on Claude chats." }));
                } else {
                    self.claude_set_cwd(viewer, &request, path);
                }
            }
            "btw" if self.is_chat => {
                let question = text(&root, "question");
                if exited {
                    reply(json!({ "type": "btw_answer", "request": request, "ok": false, "question": question, "error": ENDED }));
                } else if self.has_agent {
                    reply(json!({ "type": "btw_answer", "request": request, "ok": false, "question": question, "error": "Side questions via control channel are supported on Claude chats." }));
                } else {
                    self.claude_btw(viewer, &request, question, &root);
                }
            }
            "input" if !exited => {
                let data = text(&root, "data");
                if self.is_chat {
                    for line in ChatStream::input_lines(data) {
                        if self.has_agent {
                            self.agent_input(&line);
                        } else {
                            self.write_chat_input(&line);
                        }
                    }
                } else if let Some(pty) = &self.pty
                    && let Err(e) = pty.write_input(data.as_bytes())
                {
                    log(&format!("message: {e}"));
                }
            }
            "resize" if !exited && !self.is_chat => {
                let cols = root.get("cols").and_then(Value::as_i64).unwrap_or(0) as i16;
                let rows = root.get("rows").and_then(Value::as_i64).unwrap_or(0) as i16;
                let _size = lock(&self.size_lock);
                if let Some(pty) = &self.pty {
                    pty.resize(cols, rows);
                    self.broadcast_text(size_json(pty.cols() as i32, pty.rows() as i32).into_bytes());
                }
            }
            "kill" => {
                // Said first: the CLI ending is otherwise read as making way for another conversation, when one was asked for.
                self.kill_requested.store(true, Ordering::SeqCst);
                if let Some(pipe) = self.current_pipe() {
                    pipe.kill_tree();
                } else if let Some(pty) = &self.pty {
                    pty.kill_tree();
                }
            }
            _ => {}
        }
    }

    /// `{"type":"history","request":"…","before":N,"uuid":"…"}`: a page of the conversation older than
    /// the viewer's oldest message, answered to the asking viewer alone.
    fn send_history(&self, viewer: &Asker, ask: &Value) {
        let request = text(ask, "request").to_string();
        let before = ask.get("before").and_then(Value::as_i64).unwrap_or(-1);
        let uuid = text(ask, "uuid").to_string();
        let paths = [self.chat_transcript_path(), lock(&self.place).history_path.clone()];
        let out = viewer.out.clone();
        thread::spawn(move || {
            let paths: Vec<&Path> = paths.iter().map(Path::new).collect();
            let page = chat_transcript::before_message(&paths, before, &uuid, HISTORY_PAGE_BYTES, HISTORY_PAGE_LINES);
            send_text(&out, history_frame(&page, &request));
        });
    }

    /// `{"type":"sessions","request":"…"}`: the conversations in this session's folder, answered to the asking viewer alone.
    fn send_sessions(&self, viewer: &Asker, request: &str) {
        let request = request.to_string();
        let dir = dir_of(&lock(&self.place).history_path);
        let (current, child) = {
            let st = self.state();
            (st.record.session_id.clone(), st.record.child_pid)
        };
        let registry = if self.spec.claude_sessions_dir.is_empty() {
            claude_sessions_dir()
        } else {
            PathBuf::from(&self.spec.claude_sessions_dir)
        };
        let out = viewer.out.clone();
        thread::spawn(move || {
            let live = chat_sessions::live_elsewhere(&registry, child);
            let entries = chat_sessions::list(Path::new(&dir), &current, &live, SESSIONS_LISTED);
            send_text(&out, list_frame(&request, &current, &entries));
        });
    }

    /// `{"type":"rename","request":"…","name":"…"}`: name the session, answered to the asking viewer alone. Never a turn.
    fn rename(&self, viewer: &Asker, request: &str, name: &str) {
        let name = clean(name);
        let refusal = if self.exited.load(Ordering::SeqCst) {
            ENDED
        } else if name.is_empty() {
            "Give the session a name: /rename <name>"
        } else {
            ""
        };
        if !refusal.is_empty() {
            return send_text(&viewer.out, not_renamed_frame(request, refusal));
        }
        if self.has_agent {
            let tag = viewer.tag.clone();
            return self.agent(|a, record| a.chat().rename(request, &name, &tag, record));
        }
        let session = self.state().record.session_id.clone();
        let id = lock(&self.pending).renames.ask(&viewer.out, request.to_string());
        self.write_chat_input(&chat_stream::rename_line(&id, &name, &session));
    }

    /// The CLI answered a rename: it has already said the new name, which is the one told back.
    fn renamed(&self, a: ControlAnswer) {
        let Some((out, request)) = lock(&self.pending).renames.take(&a.id) else { return };
        let title = self.state().record.title.clone();
        send_text(
            &out,
            if a.error.is_empty() { renamed_frame(&request, &title) } else { not_renamed_frame(&request, &a.error) },
        );
    }

    fn reload_commands(&self, viewer: &Asker, request: &str) {
        let before = self.state().chat.command_descriptions();
        let id = lock(&self.pending).reloads.ask(&viewer.out, (request.to_string(), before));
        self.write_chat_input(&chat_stream::reload_plugins_line(&id));
    }

    fn reloaded(&self, a: ControlAnswer) {
        let Some((out, (request, before))) = lock(&self.pending).reloads.take(&a.id) else { return };
        if !a.error.is_empty() {
            return send_text(&out, no_commands_frame(&request, &a.error));
        }
        let (catalog, after) = {
            let mut st = self.state();
            let catalog = match a.answer.get("commands") {
                Some(cmds) if cmds.is_array() && st.chat.update_commands(cmds) => Some(st.chat.catalog_frame()),
                _ => None,
            };
            (catalog, st.chat.command_descriptions())
        };
        if let Some(catalog) = catalog {
            self.broadcast_text(catalog.into_bytes());
        }
        let sorted = |mut names: Vec<String>| {
            names.sort();
            names
        };
        let added = sorted(after.keys().filter(|k| !before.contains_key(*k)).cloned().collect());
        let removed = sorted(before.keys().filter(|k| !after.contains_key(*k)).cloned().collect());
        let changed = sorted(
            after.iter().filter(|(k, v)| before.get(*k).is_some_and(|prev| prev != *v)).map(|(k, _)| k.clone()).collect(),
        );
        send_text(&out, commands_frame(&request, after.len(), &added, &removed, &changed));
    }

    fn claude_mcp(&self, viewer: &Asker, request: &str, ask: &Value) {
        let action = text(ask, "action");
        let name = match text(ask, "name") {
            "" => text(ask, "serverName"),
            n => n,
        };
        let mut pending = lock(&self.pending);
        let line = if action == "toggle" && !name.is_empty() {
            let mut enabled = ask.get("disabled") != Some(&Value::Bool(true));
            if let Some(Value::Bool(e)) = ask.get("enabled") {
                enabled = *e;
            }
            let id = pending.mcp.ask(&viewer.out, (request.to_string(), true));
            chat_stream::mcp_toggle_line(&id, name, enabled)
        } else if action == "reconnect" && !name.is_empty() {
            let id = pending.mcp.ask(&viewer.out, (request.to_string(), true));
            chat_stream::mcp_reconnect_line(&id, name)
        } else if matches!(action, "" | "status" | "list") {
            let id = pending.mcp.ask(&viewer.out, (request.to_string(), false));
            chat_stream::mcp_status_line(&id)
        } else {
            drop(pending);
            let error = format!("Unsupported MCP action: {action}");
            return send_text(&viewer.out, to_bytes(&json!({ "type": "mcp", "request": request, "ok": false, "error": error })));
        };
        drop(pending);
        self.write_chat_input(&line);
    }

    fn mcp_answered(&self, a: ControlAnswer) {
        let Some((out, (request, follow))) = lock(&self.pending).mcp.take(&a.id) else { return };
        if !a.error.is_empty() {
            return send_text(&out, to_bytes(&json!({ "type": "mcp", "request": request, "ok": false, "error": a.error })));
        }
        if follow {
            let id = lock(&self.pending).mcp.ask(&out, (request, false));
            return self.write_chat_input(&chat_stream::mcp_status_line(&id));
        }
        send_text(&out, chat_stream::claude_mcp_frame(&request, &a.answer));
    }

    fn claude_rewind(&self, viewer: &Asker, request: &str, message_id: &str, dry_run: bool) {
        let refuse = |error: &str| {
            send_text(
                &viewer.out,
                to_bytes(&json!({ "type": "rewound", "request": request, "ok": false, "dryRun": dry_run, "error": error })),
            )
        };
        if message_id.is_empty() {
            return refuse("No message id to rewind to.");
        }
        let status = self.state().record.agent_status.clone();
        if status == "busy" || status == "waiting" {
            return refuse("Stop the current turn before rewinding files.");
        }
        let id = lock(&self.pending).rewinds.ask(&viewer.out, (request.to_string(), dry_run));
        self.write_chat_input(&chat_stream::rewind_files_line(&id, message_id, dry_run));
    }

    fn rewound(&self, a: ControlAnswer) {
        let Some((out, (request, dry_run))) = lock(&self.pending).rewinds.take(&a.id) else { return };
        if !a.error.is_empty() {
            return send_text(
                &out,
                to_bytes(&json!({ "type": "rewound", "request": request, "ok": false, "dryRun": dry_run, "error": a.error })),
            );
        }
        let answer = &a.answer;
        let can_rewind = answer.get("canRewind") == Some(&Value::Bool(true));
        let err = text(answer, "error");
        let files: Vec<&str> = answer
            .get("filesChanged")
            .and_then(Value::as_array)
            .map(|fc| fc.iter().filter_map(Value::as_str).filter(|s| !s.is_empty()).collect())
            .unwrap_or_default();
        let int = |name: &str| {
            answer.get(name).and_then(Value::as_i64).filter(|n| i32::try_from(*n).is_ok()).unwrap_or(0)
        };
        let error = if !err.is_empty() {
            err
        } else if can_rewind {
            ""
        } else {
            "No file changes to rewind to this turn."
        };
        send_text(
            &out,
            to_bytes(&json!({
                "type": "rewound",
                "request": request,
                "ok": can_rewind && err.is_empty(),
                "dryRun": dry_run,
                "canRewind": can_rewind,
                "filesChanged": files,
                "insertions": int("insertions"),
                "deletions": int("deletions"),
                "error": error,
            })),
        );
    }

    fn claude_task_action(&self, viewer: &Asker, request: &str, action: &str, task_id: &str, tool_use_id: &str) {
        let mut pending = lock(&self.pending);
        let line = if action == "stop" && !task_id.is_empty() {
            let id = pending.tasks.ask(&viewer.out, (request.to_string(), action.to_string(), task_id.to_string()));
            chat_stream::stop_task_line(&id, task_id)
        } else if action == "background" {
            let id = pending.tasks.ask(&viewer.out, (request.to_string(), action.to_string(), tool_use_id.to_string()));
            chat_stream::background_tasks_line(&id, tool_use_id)
        } else if action == "output" && !task_id.is_empty() {
            let id = pending.tasks.ask(&viewer.out, (request.to_string(), action.to_string(), task_id.to_string()));
            chat_stream::get_task_output_line(&id, task_id)
        } else {
            drop(pending);
            return send_text(
                &viewer.out,
                to_bytes(&json!({ "type": "task_result", "request": request, "ok": false, "action": action, "taskId": task_id, "error": "Invalid task action." })),
            );
        };
        drop(pending);
        self.write_chat_input(&line);
    }

    fn task_control_answered(&self, a: ControlAnswer) {
        let Some((out, (request, action, task_id))) = lock(&self.pending).tasks.take(&a.id) else { return };
        if !a.error.is_empty() {
            return send_text(
                &out,
                to_bytes(&json!({ "type": "task_result", "request": request, "ok": false, "action": action, "taskId": task_id, "error": a.error })),
            );
        }
        let output = match text(&a.answer, "output") {
            "" => text(&a.answer, "content"),
            o => o,
        };
        send_text(
            &out,
            to_bytes(&json!({ "type": "task_result", "request": request, "ok": true, "action": action, "taskId": task_id, "output": output })),
        );
    }

    fn claude_set_cwd(&self, viewer: &Asker, request: &str, path: &str) {
        if path.is_empty() {
            return send_text(
                &viewer.out,
                to_bytes(&json!({ "type": "cwd_changed", "request": request, "ok": false, "error": "Usage: /cd <directory>" })),
            );
        }
        let id = lock(&self.pending).cwd.ask(&viewer.out, (request.to_string(), path.to_string()));
        self.write_chat_input(&chat_stream::set_cwd_line(&id, path));
    }

    fn cwd_answered(&self, a: ControlAnswer) {
        let Some((out, (request, path))) = lock(&self.pending).cwd.take(&a.id) else { return };
        if !a.error.is_empty() {
            return send_text(&out, to_bytes(&json!({ "type": "cwd_changed", "request": request, "ok": false, "error": a.error })));
        }
        let resolved = match text(&a.answer, "cwd") {
            "" => path,
            c => c.to_string(),
        };
        self.state().record.cwd = resolved.clone();
        self.write_record();
        send_text(&out, to_bytes(&json!({ "type": "cwd_changed", "request": request, "ok": true, "cwd": resolved })));
    }

    fn claude_btw(&self, viewer: &Asker, request: &str, question: &str, root: &Value) {
        if question.is_empty() {
            return send_text(
                &viewer.out,
                to_bytes(&json!({ "type": "btw_answer", "request": request, "ok": false, "question": question, "error": "Usage: /btw <question>" })),
            );
        }
        let history: Vec<(String, String)> = root
            .get("history")
            .and_then(Value::as_array)
            .map(|h| {
                h.iter()
                    .map(|e| (text(e, "question").to_string(), text(e, "response").to_string()))
                    .filter(|(q, r)| !q.is_empty() && !r.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        let id = lock(&self.pending).btw.ask(&viewer.out, (request.to_string(), question.to_string()));
        self.write_chat_input(&chat_stream::side_question_line(&id, question, &history));
    }

    fn btw_answered(&self, a: ControlAnswer) {
        let Some((out, (request, question))) = lock(&self.pending).btw.take(&a.id) else { return };
        if !a.error.is_empty() {
            return send_text(
                &out,
                to_bytes(&json!({ "type": "btw_answer", "request": request, "ok": false, "question": question, "error": a.error })),
            );
        }
        let err = text(&a.answer, "error");
        let mut resp = text(&a.answer, "response").to_string();
        let warn = a.answer.get("refusal_fallback").map(|rf| text(rf, "content")).unwrap_or("");
        if !warn.is_empty() {
            resp = if resp.is_empty() { warn.to_string() } else { format!("⚠ {warn}\n\n{resp}") };
        }
        let error = if !err.is_empty() {
            err
        } else if resp.is_empty() {
            "No answer returned."
        } else {
            ""
        };
        send_text(
            &out,
            to_bytes(&json!({
                "type": "btw_answer",
                "request": request,
                "ok": err.is_empty() && !resp.is_empty(),
                "question": question,
                "response": resp,
                "error": error,
            })),
        );
    }

    /// `{"type":"resume","request":"…","session":"…"}`: move this chat to another conversation in its
    /// folder. Carried out by ending the CLI, which the supervisor then starts again on the one picked.
    fn request_resume(&self, viewer: &Asker, request: &str, session: &str) {
        let dir = dir_of(&lock(&self.place).history_path);
        let path = chat_sessions::transcript_of(Path::new(&dir), session);
        let mut refusal = {
            let st = self.state();
            if self.spec.chat_resume_command.is_empty() {
                "This session cannot switch conversations. Restart it and try again."
            } else if path.is_none() {
                "That conversation is not in this folder."
            } else if session.eq_ignore_ascii_case(&st.record.session_id) {
                "That conversation is the one open here."
            } else if st.record.agent_status == "busy" || st.record.agent_status == "waiting" {
                "Stop the current turn first."
            } else {
                ""
            }
        };
        if refusal.is_empty() {
            let mut s = lock(&self.swap);
            if self.exited.load(Ordering::SeqCst) || self.kill_requested.load(Ordering::SeqCst) || s.swapping {
                refusal = "The session is already changing.";
            } else {
                s.swap_to = Some(session.to_string());
                s.swapping = true;
            }
        }
        if !refusal.is_empty() {
            return send_text(&viewer.out, refused_frame(request, refusal));
        }
        log(&format!("resume asked: {session}"));
        if let Some(pipe) = self.current_pipe() {
            pipe.kill_tree();
        }
    }

    // ---- hooks ----

    /// True when the hook came from an agy fanned out by the pane's agy rather than from the pane's agy itself.
    fn hook_from_child_agy(&self, peer_port: u16) -> bool {
        if peer_port == 0 {
            return false;
        }
        let mut peers = lock(&self.peers);
        let sender = tcp_peer::owning_pid(peer_port);
        if sender == 0 {
            if peers.logs < 3 {
                peers.logs += 1;
                log(&format!("hook from port {peer_port}: no owning process found"));
            }
            return false;
        }
        let fresh = |p: &Peers, within: Duration| p.at.is_some_and(|at| at.elapsed() <= within);
        // The sender is a curl that lives for milliseconds: a table that does not know it is stale, however recent.
        if !peers.table.as_ref().is_some_and(|t| t.contains_key(&sender)) || !fresh(&peers, Duration::from_secs(2)) {
            peers.table = Some(tcp_peer::build_process_table());
            peers.at = Some(Instant::now());
        }
        let child_pid = self.state().record.child_pid;
        let mut hops = hooks::agy_hops(peers.table.as_ref().unwrap_or(&HashMap::new()), sender, child_pid);
        if hops < 0 && !fresh(&peers, Duration::from_millis(50)) {
            // An ancestor the table does not know yet (a shell agy just opened): look once more at the present.
            peers.table = Some(tcp_peer::build_process_table());
            peers.at = Some(Instant::now());
            hops = hooks::agy_hops(peers.table.as_ref().unwrap_or(&HashMap::new()), sender, child_pid);
        }
        if peers.logs < 3 || hops != 1 {
            peers.logs += 1;
            let mut chain = Vec::new();
            let mut p = sender;
            if let Some(table) = peers.table.as_ref() {
                for _ in 0..12 {
                    let Some((parent, name)) = table.get(&p).filter(|_| p > 0) else { break };
                    chain.push(format!("{name}({p})"));
                    p = *parent;
                }
            }
            log(&format!(
                "hook from pid {sender}: {hops} agy between it and the pane {child_pid}; chain {}",
                chain.join(" < ")
            ));
        }
        hooks::from_child_agy(hops)
    }

    fn apply_hook(&self, root: &Value, event_from_query: &str, child_agy: bool) {
        let ev = event_name(root, event_from_query);
        if ev.is_empty() {
            return;
        }
        if hooks::from_subagent(root) || child_agy {
            let learned = {
                let mut st = self.state();
                st.record.hook_events += 1;
                let child = if child_agy { text(root, "conversationId") } else { "" };
                let known = st.record.child_conversations.iter().any(|c| c.eq_ignore_ascii_case(child));
                if !child.is_empty() && st.record.child_conversations.len() < MOST_CHILD_CONVERSATIONS && !known {
                    st.record.child_conversations.push(child.to_string());
                    true
                } else {
                    false
                }
            };
            if learned {
                self.write_record();
            }
            return;
        }
        let (status, tool) = {
            let mut st = self.state();
            let r = &mut st.record;
            r.hook_events += 1;
            // PostToolUse follows a PreToolUse that already said busy and names the tool.
            if ev != "PostToolUse" {
                r.last_event = ev.clone();
            }
            let turn_starts = matches!(ev.as_str(), "UserPromptSubmit" | "PreToolUse" | "PreInvocation")
                && matches!(r.agent_status.as_str(), "idle" | "scheduled" | "waiting" | "");
            if ev == "SessionStart" || turn_starts {
                r.pending = false;
            }
            if ev == "PreToolUse" && hooks::defers(root) {
                r.pending = true;
            }
            if ev == "PreToolUse" && hooks::stops_loop(root) {
                r.pending = false;
            }
            let mut status = hooks::status_for(&ev, root, r.pending);
            if ev == "SessionStart" && r.agent_status == "busy" {
                status = None;
            }
            // StatusAt is when the status last changed, not when a hook last spoke.
            if let Some(status) = status
                && status != r.agent_status
            {
                r.agent_status = status.to_string();
                r.status_at = Some(Utc::now());
            }
            if r.status_at.is_none() {
                r.status_at = Some(Utc::now());
            }
            if ev == "PreToolUse"
                && let Some(tool) = root.get("tool_name").and_then(Value::as_str)
            {
                r.last_tool = tool.to_string();
            }
            // Always the latest: /resume or /clear inside the session switches it to another conversation.
            // Claude and Codex say `session_id` and `transcript_path`; agy says `conversationId` and `transcriptPath`.
            for value in [text(root, "session_id"), text(root, "conversationId")] {
                if !value.is_empty() {
                    r.session_id = value.to_string();
                }
            }
            for value in [text(root, "transcript_path"), text(root, "transcriptPath")] {
                if !value.is_empty() {
                    r.transcript_path = value.to_string();
                }
            }
            let model = text(root, "modelName");
            if !model.is_empty() {
                r.model = model.to_string();
            }
            (r.agent_status.clone(), r.last_tool.clone())
        };
        self.write_record();
        self.broadcast_text(to_bytes(&json!({ "type": "hook", "event": ev, "status": status, "tool": tool })));
    }

    /// The record goes to disk only when its content changed: the app rescans on every write.
    fn write_record(&self) {
        let mut st = self.state();
        let json = match serde_json::to_string_pretty(&st.record) {
            Ok(json) => json,
            Err(e) => return log(&format!("record: {e}")),
        };
        if !record_gate::changed(&json, &mut st.last_written) {
            return;
        }
        if record_gate::write_default(&self.record_path, &json) {
            return;
        }
        // Not on disk: forgotten as written, so the next change writes it.
        st.last_written = None;
        log("record: could not be written; will be written with the next change");
    }
}

fn spawn_named<F: FnOnce() + Send + 'static>(name: &str, f: F) -> thread::JoinHandle<()> {
    thread::Builder::new().name(name.to_string()).spawn(f).expect("a host thread could not be started")
}

async fn accept_loop(host: Arc<Host>, listener: TcpListener) {
    while let Ok((tcp, peer)) = listener.accept().await {
        host.connections.fetch_add(1, Ordering::SeqCst);
        let connection = Connection(host.clone());
        tokio::spawn(async move {
            let host = connection.0.clone();
            serve_client(host, tcp, peer.port()).await;
            drop(connection);
        });
    }
}

async fn read_head(s: &mut TcpStream) -> Option<(String, Vec<u8>)> {
    let mut buf = vec![0u8; HEAD_MOST];
    let mut len = 0;
    while len < buf.len() {
        let n = s.read(&mut buf[len..]).await.ok()?;
        if n == 0 {
            return None;
        }
        len += n;
        if let Some(at) = buf[..len].windows(4).position(|w| w == b"\r\n\r\n") {
            return Some((String::from_utf8_lossy(&buf[..at]).into_owned(), buf[at + 4..len].to_vec()));
        }
    }
    None
}

async fn serve_client(host: Arc<Host>, mut tcp: TcpStream, peer_port: u16) {
    let _ = tcp.set_nodelay(true);
    let Some((head, leftover)) = read_head(&mut tcp).await else { return };
    let lines: Vec<&str> = head.split("\r\n").collect();
    let request: Vec<&str> = lines[0].split(' ').collect();
    if request.len() < 2 {
        return;
    }
    let path = request[1].to_string();
    if request[0] == "POST" {
        return serve_hook(&host, &mut tcp, &lines, &path, leftover, peer_port).await;
    }
    if request[0] != "GET" {
        return;
    }
    let mut key = None;
    for l in &lines[1..] {
        if l.len() >= 18 && l[..18].eq_ignore_ascii_case("Sec-WebSocket-Key:") {
            key = Some(l[18..].trim().to_string());
        }
    }
    let Some(key) = key else { return };
    let query = parse_query(&path);
    if query.get("token") != Some(&host.token) {
        let _ = tcp.write_all(b"HTTP/1.1 403 Forbidden\r\nConnection: close\r\n\r\n").await;
        return;
    }
    let after = query.get("after").and_then(|a| a.parse::<i64>().ok()).unwrap_or(0);
    let accept = derive_accept_key(key.as_bytes());
    let upgrade = format!(
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
    );
    if tcp.write_all(upgrade.as_bytes()).await.is_err() {
        return;
    }
    let ws = WebSocketStream::from_partially_read(tcp, leftover, Role::Server, None).await;

    let (out, mut outgoing) = unbounded_channel::<Out>();
    let asker = Asker { out: out.clone(), tag: Uuid::new_v4().simple().to_string() };
    let viewer = Viewer {
        id: host.next_viewer.fetch_add(1, Ordering::SeqCst),
        out: out.clone(),
        passive: query.get("passive").is_some_and(|p| p == "1"),
        tag: asker.tag.clone(),
    };
    let id = viewer.id;
    host.attach(viewer, after);
    if host.exited.load(Ordering::SeqCst) {
        send_text(&out, exit_frame(host.exit_code.load(Ordering::SeqCst)));
        let _ = out.send(Out::Close);
    }

    let (mut sink, mut incoming) = ws.split();
    let send = tokio::spawn(async move {
        let mut keep_alive = tokio::time::interval_at(tokio::time::Instant::now() + KEEP_ALIVE, KEEP_ALIVE);
        loop {
            let message = tokio::select! {
                item = outgoing.recv() => match item {
                    Some(Out::Text(data)) => Message::text(String::from_utf8(data).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())),
                    Some(Out::Binary(data)) => Message::binary(data),
                    Some(Out::Close) | None => {
                        let _ = sink.send(Message::Close(Some(CloseFrame { code: CloseCode::Normal, reason: "exit".into() }))).await;
                        break;
                    }
                },
                // As .NET's KeepAliveInterval: an unsolicited pong, which asks nothing of the viewer.
                _ = keep_alive.tick() => Message::Pong(Default::default()),
            };
            if sink.send(message).await.is_err() {
                break;
            }
        }
    });

    while let Some(message) = incoming.next().await {
        let payload = match message {
            Ok(Message::Text(t)) => t.as_bytes().to_vec(),
            Ok(Message::Binary(b)) => b.to_vec(),
            Ok(Message::Close(_)) | Err(_) => break,
            Ok(_) => continue,
        };
        let h = host.clone();
        tokio::task::block_in_place(|| h.handle_message(&payload, &asker));
    }
    host.viewers().list.retain(|v| v.id != id);
    let _ = out.send(Out::Close);
    let _ = send.await;
}

/// `POST /hook?token=…` from `SessionDeck.exe --hook` (or agy's curl): one CLI hook event as JSON.
async fn serve_hook(host: &Arc<Host>, tcp: &mut TcpStream, lines: &[&str], path: &str, leftover: Vec<u8>, peer_port: u16) {
    let query = parse_query(path);
    if !path.starts_with("/hook") || query.get("token") != Some(&host.token) {
        let _ = tcp.write_all(b"HTTP/1.1 403 Forbidden\r\nConnection: close\r\n\r\n").await;
        return;
    }
    let mut length: i64 = 0;
    for l in &lines[1..] {
        if l.len() >= 15 && l[..15].eq_ignore_ascii_case("Content-Length:") {
            length = l[15..].trim().parse::<i32>().map_or(0, i64::from);
        }
    }
    let length = length.clamp(0, HOOK_BODY_MOST as i64) as usize;
    let mut body = vec![0u8; length];
    let mut have = leftover.len().min(length);
    body[..have].copy_from_slice(&leftover[..have]);
    while have < length {
        match tcp.read(&mut body[have..]).await {
            Ok(0) | Err(_) => break,
            Ok(n) => have += n,
        }
    }
    body.truncate(have);
    let h = host.clone();
    let path = path.to_string();
    tokio::task::block_in_place(move || match serde_json::from_slice::<Value>(&body) {
        Ok(root) if root.is_object() => {
            // Who sent it is decided while curl still holds its socket, before anything else is read.
            let child_agy = root.get("conversationId").is_some() && h.hook_from_child_agy(peer_port);
            h.apply_hook(&root, &event_from_path(&path), child_agy);
        }
        Ok(_) => log("hook: the body is not a JSON object"),
        Err(e) => log(&format!("hook: {e}")),
    });
    let _ = tcp.write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n").await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ready_is_one_line_on_a_handle_that_stays_open_for_the_spawner() {
        use std::io::Read;
        use windows::Win32::{Foundation::HANDLE, System::Pipes::CreatePipe};
        let (mut read, mut write) = (HANDLE::default(), HANDLE::default());
        unsafe { CreatePipe(&mut read, &mut write, None, 0) }.unwrap();
        write_ready(write.0 as usize);
        write_ready(write.0 as usize);
        drop(unsafe { File::from_raw_handle(write.0) });
        let mut said = String::new();
        unsafe { File::from_raw_handle(read.0) }.read_to_string(&mut said).unwrap();
        assert_eq!(said, "ready\r\nready\r\n");
    }

    #[test]
    fn the_host_answers_terminal_queries_unless_a_viewer_that_can_is_attached() {
        assert!(host_answers_queries(Vec::<bool>::new()));
        assert!(host_answers_queries([true]));
        assert!(host_answers_queries([true, true]));
        assert!(!host_answers_queries([false]));
        assert!(!host_answers_queries([true, false]));
    }

    #[test]
    fn a_snapshot_carries_the_pty_size_and_a_resize_announces_the_new_one() {
        let snap: Value = serde_json::from_str(&terminal_snapshot_json(10, 20, "t", 132, 40)).unwrap();
        assert_eq!(snap["type"], "snapshot");
        assert_eq!((snap["start"].as_i64(), snap["end"].as_i64()), (Some(10), Some(20)));
        assert_eq!((snap["cols"].as_i64(), snap["rows"].as_i64()), (Some(132), Some(40)));
        assert_eq!(snap["earlier"], false);
        assert_eq!((snap["epoch"].as_i64(), snap["cut"].as_bool()), (Some(0), Some(false)));
        let moved: Value = serde_json::from_str(&snapshot_json(500, 500, "t", 0, 0, "chat", 4, "s2", false, 2, true)).unwrap();
        assert_eq!((moved["epoch"].as_i64(), moved["cut"].as_bool(), moved["session"].as_str()), (Some(2), Some(true), Some("s2")));
        let chat: Value = serde_json::from_str(&snapshot_json(0, 0, "t", 0, 0, "chat", 3, "s1", true, 0, false)).unwrap();
        assert_eq!(
            (chat["kind"].as_str(), chat["chat"].as_i64(), chat["session"].as_str(), chat["earlier"].as_bool()),
            (Some("chat"), Some(3), Some("s1"), Some(true))
        );
        assert_eq!(size_json(80, 24), r#"{"type":"size","cols":80,"rows":24}"#);
    }

    #[test]
    fn a_snapshot_names_its_fields_in_the_order_the_csharp_host_wrote_them() {
        assert_eq!(
            terminal_snapshot_json(1, 2, "t", 3, 4),
            r#"{"type":"snapshot","start":1,"end":2,"title":"t","cols":3,"rows":4,"kind":"","chat":0,"session":"","earlier":false,"epoch":0,"cut":false}"#
        );
    }

    #[test]
    fn the_event_is_read_from_the_path_when_the_forwarder_put_it_there() {
        for (path, expected) in
            [("/hook/Stop?token=X", "Stop"), ("/hook/PreInvocation", "PreInvocation"), ("/hook?token=X", ""), ("/hook", "")]
        {
            assert_eq!(event_from_path(path), expected, "{path}");
        }
        assert_eq!(event_from_path("/hook/Stop/?token=X"), "Stop");
    }

    #[test]
    fn the_event_comes_from_the_body_when_it_names_one_and_from_the_query_otherwise() {
        let j = |s: &str| serde_json::from_str::<Value>(s).unwrap();
        assert_eq!(event_name(&j(r#"{"hook_event_name": "Stop"}"#), "PreInvocation"), "Stop");
        assert_eq!(event_name(&j(r#"{"conversationId": "x"}"#), "PreInvocation"), "PreInvocation");
        assert_eq!(event_name(&j(r#"{"hook_event_name": ""}"#), ""), "");
        assert_eq!(event_name(&j(r#"{"hook_event_name": 5}"#), "Stop"), "Stop");
    }

    #[test]
    fn each_provider_is_routed_by_its_own_variable_and_an_unset_one_is_none() {
        let env = |name: &str| match name {
            "ANTHROPIC_BASE_URL" => Some(" http://127.0.0.1:8317 ".to_string()),
            "OPENAI_BASE_URL" => Some("   ".to_string()),
            "CLOUD_CODE_URL" => Some("https://cloud.example".to_string()),
            _ => None,
        };
        assert_eq!(routing_env_for("Claude", env).as_deref(), Some("ANTHROPIC_BASE_URL=http://127.0.0.1:8317"));
        assert_eq!(routing_env_for("Agy", env).as_deref(), Some("CLOUD_CODE_URL=https://cloud.example"));
        assert_eq!(routing_env_for("Codex", env), None);
        assert_eq!(routing_env_for("OpenCode", env), None);
        assert_eq!(routing_env_for("Shell", env), None);
        assert_eq!(routing_env_for("Claude", |_| None), None);
        assert_eq!(
            (routing_var_for("Agy"), routing_var_for("Claude"), routing_var_for("Codex"), routing_var_for("Shell")),
            ("CLOUD_CODE_URL", "ANTHROPIC_BASE_URL", "OPENAI_BASE_URL", "")
        );
    }

    #[test]
    fn a_query_is_decoded_as_uri_unescape_data_string_does() {
        let q = parse_query("/attach?token=AB%2FC&after=12&passive=1&flag&plus=a+b&bad=%zz&utf=%C3%A9");
        assert_eq!(q["token"], "AB/C");
        assert_eq!(q["after"], "12");
        assert_eq!(q["passive"], "1");
        assert_eq!(q["flag"], "");
        assert_eq!(q["plus"], "a+b");
        assert_eq!(q["bad"], "%zz");
        assert_eq!(q["utf"], "é");
        assert!(parse_query("/attach").is_empty());
    }

    #[test]
    fn titles_are_read_from_osc_0_and_2_across_chunks_and_others_are_not() {
        let mut osc = OscTitles::default();
        assert_eq!(osc.feed(b"text\x1b]0; first \x07more"), vec!["first".to_string()]);
        assert!(osc.feed(b"\x1b]2;sec").is_empty());
        assert_eq!(osc.feed(b"ond\x1b\\"), vec!["second".to_string()]);
        assert!(osc.feed(b"\x1b]8;;http://x\x07").is_empty());
        assert_eq!(osc.feed(b"\x1b]0;\xe2\x9c\xb3 local chess\x07"), vec!["\u{2733} local chess".to_string()]);
        let long = [b"\x1b]0;".as_slice(), &[b'a'; 600], b"\x07"].concat();
        assert_eq!(osc.feed(&long)[0].len(), 510);
    }

    #[test]
    fn a_log_line_is_stamped_in_the_round_trip_form_dotnet_wrote() {
        use chrono::TimeZone;
        let zone = chrono::FixedOffset::west_opt(6 * 3600).unwrap();
        let at = zone.with_ymd_and_hms(2026, 12, 20, 19, 24, 11).unwrap() + chrono::Duration::nanoseconds(707_461_799);
        assert_eq!(round_trip_stamp(at), "2026-12-20T19:24:11.7074617-06:00");
        assert_eq!(round_trip_stamp(zone.with_ymd_and_hms(2026, 1, 2, 3, 4, 5).unwrap()), "2026-01-02T03:04:05.0000000-06:00");
    }

    #[test]
    fn a_token_is_sixteen_random_bytes_in_upper_hex() {
        let (a, b) = (new_token(), new_token());
        assert_eq!(a.len(), 32);
        assert!(a.chars().all(|c| c.is_ascii_digit() || c.is_ascii_uppercase()));
        assert_ne!(a, b);
    }

    #[test]
    fn the_hook_counter_is_not_part_of_the_file_and_the_record_round_trips_in_pascal_case() {
        let r = HostRecord {
            id: "h1".into(),
            hook_events: 5,
            exit_code: Some(0xC000_013A),
            routing_env: Some(String::new()),
            protocol: HostRecord::CURRENT_PROTOCOL,
            child_conversations: vec!["c1".into()],
            ..HostRecord::default()
        };
        let json = serde_json::to_string_pretty(&r).unwrap();
        assert!(!json.contains("HookEvents"), "{json}");
        for field in ["\"Id\": \"h1\"", "\"ExitCode\": 3221225786", "\"RoutingEnv\": \"\"", "\"Protocol\": 4", "\"ChildConversations\""] {
            assert!(json.contains(field), "{field} in {json}");
        }
        let back: HostRecord = serde_json::from_str(&json).unwrap();
        assert_eq!(back, HostRecord { hook_events: 0, ..r });
        assert!(back.was_killed() && back.has_exited());

        let written_by_dotnet: HostRecord = serde_json::from_str(
            r#"{"Id":"h2","StartedAt":"2026-12-20T10:11:12.1234567Z","StatusAt":"2026-12-20T10:11:13.7654321Z","ExitedAt":null}"#,
        )
        .unwrap();
        assert_eq!(written_by_dotnet.started_at.timestamp_subsec_nanos(), 123_456_700);
        assert_eq!(written_by_dotnet.status_at.map(|t| t.timestamp_subsec_nanos()), Some(765_432_100));
    }

    #[test]
    fn a_session_is_still_one_to_bring_back_when_its_console_was_closed_under_it() {
        let killed = |code: Option<u32>| HostRecord { exit_code: code, ..HostRecord::default() }.was_killed();
        assert!(killed(Some(0x4001_0004)));
        assert!(killed(Some(0xC000_013A)));
        assert!(killed(Some(0xC000_013B)));
        assert!(!killed(Some(0)));
        assert!(!killed(Some(1)));
        assert!(!killed(None));
    }
}
