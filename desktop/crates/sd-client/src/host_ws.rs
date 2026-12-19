//! Direct loopback WebSockets to `--host` processes (`ws://127.0.0.1:<port>/attach?token=..&after=..`).

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::json;
use tokio::runtime::Handle;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::{self, Message};

use crate::rest::build_url;

pub const HOST_MIN_BACKOFF: Duration = Duration::from_millis(500);
pub const HOST_MAX_BACKOFF: Duration = Duration::from_secs(15);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostStreamEvent {
    Connected,
    /// Said once when a connection ends or the first attempt fails, and once more when the connection stops for
    /// good (`exit`, `closed`, or a refused token).
    Disconnected { reason: String },
    /// A text frame from the host, as sent (`snapshot`, `live`, `catalog`, `settings`, `title`, `size`, `exit`, ...).
    TextFrame(String),
    /// Terminal output, or a chat's durable JSONL, starting where the last byte delivered left off.
    BinaryData(Vec<u8>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostEvent {
    pub host_id: String,
    pub event: HostStreamEvent,
}

/// A cheap, cloneable handle for writing to one host. What is sent while the socket is down goes out once it is
/// back.
#[derive(Debug, Clone)]
pub struct HostSender {
    out: mpsc::UnboundedSender<String>,
    closed: Arc<watch::Sender<bool>>,
}

impl HostSender {
    /// Queues a frame. `false` once the connection is closed or has stopped for good.
    pub fn send_raw_json(&self, json: String) -> bool {
        !self.is_closed() && self.out.send(json).is_ok()
    }

    pub fn send_input(&self, data: &str) -> bool {
        self.send_raw_json(json!({ "type": "input", "data": data }).to_string())
    }

    pub fn send_resize(&self, cols: u16, rows: u16) -> bool {
        self.send_raw_json(json!({ "type": "resize", "cols": cols, "rows": rows }).to_string())
    }

    pub fn send_kill(&self) -> bool {
        self.send_raw_json(json!({ "type": "kill" }).to_string())
    }

    /// Closes the socket and stops reconnecting. Every clone sees it.
    pub fn close(&self) {
        self.closed.send_replace(true);
    }

    pub fn is_closed(&self) -> bool {
        *self.closed.borrow() || self.out.is_closed()
    }
}

/// One host's attach, reconnecting with backoff and resuming after the last byte delivered. Dropping it closes the
/// connection.
#[derive(Debug)]
pub struct HostConnection {
    host_id: String,
    port: u16,
    token: String,
    sender: HostSender,
    after: Arc<AtomicU64>,
    task: JoinHandle<()>,
}

impl HostConnection {
    /// Attaches as an active viewer (no `passive=1`: the desktop may resize and kill), asking for what follows
    /// byte `after` of the host's ring.
    pub fn connect(
        handle: &Handle,
        host_id: impl Into<String>,
        port: u16,
        token: impl Into<String>,
        after: u64,
        events: async_channel::Sender<HostEvent>,
    ) -> Self {
        let host_id = host_id.into();
        let token = token.into();
        let (out_tx, out_rx) = mpsc::unbounded_channel();
        let (closed_tx, closed_rx) = watch::channel(false);
        let after = Arc::new(AtomicU64::new(after));
        let run = Run {
            host_id: host_id.clone(),
            port,
            token: token.clone(),
            after: after.clone(),
            events,
            out: out_rx,
            closed: closed_rx,
            pending: None,
        };
        let task = handle.spawn(run.run());
        Self { host_id, port, token, sender: HostSender { out: out_tx, closed: Arc::new(closed_tx) }, after, task }
    }

    pub fn host_id(&self) -> &str {
        &self.host_id
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn sender(&self) -> HostSender {
        self.sender.clone()
    }

    /// The ring offset the next attach asks to resume after.
    pub fn after(&self) -> u64 {
        self.after.load(Ordering::Acquire)
    }

    pub fn close(&self) {
        self.sender.close();
    }

    /// The task has ended: closed, the host exited, or the receiver went away.
    pub fn is_finished(&self) -> bool {
        self.task.is_finished()
    }
}

impl Drop for HostConnection {
    fn drop(&mut self) {
        self.sender.close();
    }
}

enum End {
    Closed,
    ReceiverGone,
    Exited,
    Refused(String),
    Dropped { connected: bool, reason: String },
}

enum Peek {
    Snapshot(u64),
    Exit,
    Other,
}

#[derive(Deserialize)]
struct FrameHead<'a> {
    #[serde(rename = "type", borrow, default)]
    kind: Option<Cow<'a, str>>,
    #[serde(default)]
    start: Option<u64>,
}

fn peek(text: &str) -> Peek {
    let Ok(head) = serde_json::from_str::<FrameHead>(text) else {
        return Peek::Other;
    };
    match head.kind.as_deref() {
        Some("snapshot") => head.start.map_or(Peek::Other, Peek::Snapshot),
        Some("exit") => Peek::Exit,
        _ => Peek::Other,
    }
}

async fn closed(closed: &mut watch::Receiver<bool>) {
    let _ = closed.wait_for(|c| *c).await;
}

struct Run {
    host_id: String,
    port: u16,
    token: String,
    after: Arc<AtomicU64>,
    events: async_channel::Sender<HostEvent>,
    out: mpsc::UnboundedReceiver<String>,
    closed: watch::Receiver<bool>,
    /// A frame whose send failed when the socket dropped, sent first on the next connection.
    pending: Option<String>,
}

impl Run {
    async fn run(mut self) {
        let mut backoff = HOST_MIN_BACKOFF;
        let mut reported_down = false;
        loop {
            let reason = match self.session().await {
                End::ReceiverGone => return,
                End::Closed => {
                    let _ = self.events.try_send(self.event(HostStreamEvent::Disconnected { reason: "closed".into() }));
                    return;
                }
                End::Exited => {
                    let _ = self.emit(HostStreamEvent::Disconnected { reason: "exit".into() }).await;
                    return;
                }
                End::Refused(reason) => {
                    let _ = self.emit(HostStreamEvent::Disconnected { reason }).await;
                    return;
                }
                End::Dropped { connected, reason } => {
                    if connected {
                        backoff = HOST_MIN_BACKOFF;
                        reported_down = false;
                    }
                    reason
                }
            };
            if !reported_down {
                if self.emit(HostStreamEvent::Disconnected { reason }).await.is_err() {
                    return;
                }
                reported_down = true;
            }
            tokio::select! {
                biased;
                _ = closed(&mut self.closed) => {
                    let _ = self.events.try_send(self.event(HostStreamEvent::Disconnected { reason: "closed".into() }));
                    return;
                }
                _ = tokio::time::sleep(backoff) => {}
            }
            backoff = (backoff * 2).min(HOST_MAX_BACKOFF);
        }
    }

    fn event(&self, event: HostStreamEvent) -> HostEvent {
        HostEvent { host_id: self.host_id.clone(), event }
    }

    async fn emit(&mut self, event: HostStreamEvent) -> Result<(), End> {
        let event = self.event(event);
        tokio::select! {
            biased;
            _ = closed(&mut self.closed) => Err(End::Closed),
            sent = self.events.send(event) => sent.map_err(|_| End::ReceiverGone),
        }
    }

    async fn session(&mut self) -> End {
        let after = self.after.load(Ordering::Acquire).to_string();
        let url = build_url(&format!("ws://127.0.0.1:{}", self.port), &["attach"], &[("token", &self.token), ("after", &after)]);
        let mut ws = tokio::select! {
            biased;
            _ = closed(&mut self.closed) => return End::Closed,
            attempt = tokio::time::timeout(CONNECT_TIMEOUT, connect_async(url)) => match attempt {
                Ok(Ok((ws, _))) => ws,
                // A host's token never changes, so a refused one will be refused again.
                Ok(Err(tungstenite::Error::Http(response))) if response.status().is_client_error() => {
                    return End::Refused(format!("host refused the attach: {}", response.status()));
                }
                Ok(Err(e)) => return End::Dropped { connected: false, reason: e.to_string() },
                Err(_) => return End::Dropped { connected: false, reason: "timed out connecting".into() },
            },
        };
        if let Err(end) = self.emit(HostStreamEvent::Connected).await {
            return end;
        }
        if let Some(json) = self.pending.take()
            && let Err(e) = ws.send(Message::text(json.clone())).await
        {
            self.pending = Some(json);
            return End::Dropped { connected: true, reason: e.to_string() };
        }
        loop {
            tokio::select! {
                biased;
                _ = closed(&mut self.closed) => {
                    let _ = ws.close(None).await;
                    return End::Closed;
                }
                out = self.out.recv() => match out {
                    Some(json) => {
                        if let Err(e) = ws.send(Message::text(json.clone())).await {
                            self.pending = Some(json);
                            return End::Dropped { connected: true, reason: e.to_string() };
                        }
                    }
                    None => {
                        let _ = ws.close(None).await;
                        return End::Closed;
                    }
                },
                message = ws.next() => match message {
                    Some(Ok(Message::Text(text))) => {
                        let text = text.as_str().to_owned();
                        let head = peek(&text);
                        // Every snapshot, at attach or on a chat's new epoch, says where the bytes after it start.
                        if let Peek::Snapshot(start) = head {
                            self.after.store(start, Ordering::Release);
                        }
                        if let Err(end) = self.emit(HostStreamEvent::TextFrame(text)).await {
                            return end;
                        }
                        if let Peek::Exit = head {
                            let _ = ws.close(None).await;
                            return End::Exited;
                        }
                    }
                    Some(Ok(Message::Binary(bytes))) => {
                        self.after.fetch_add(bytes.len() as u64, Ordering::AcqRel);
                        if let Err(end) = self.emit(HostStreamEvent::BinaryData(Vec::from(bytes))).await {
                            return end;
                        }
                    }
                    Some(Ok(Message::Close(_))) | None => return End::Dropped { connected: true, reason: "closed by host".into() },
                    Some(Ok(_)) => {}
                    Some(Err(e)) => return End::Dropped { connected: true, reason: e.to_string() },
                },
            }
        }
    }
}

/// The desktop's live host connections, keyed by host id.
#[derive(Debug)]
pub struct HostPool {
    handle: Handle,
    connections: HashMap<String, HostConnection>,
}

impl HostPool {
    pub fn new(handle: Handle) -> Self {
        Self { handle, connections: HashMap::new() }
    }

    /// The sender for `host_id`, attaching from the start of its ring unless a connection to the same port and
    /// token is still running.
    pub fn attach(&mut self, host_id: &str, port: u16, token: &str, events: async_channel::Sender<HostEvent>) -> HostSender {
        if let Some(existing) = self.connections.get(host_id)
            && existing.port == port
            && existing.token == token
            && !existing.is_finished()
        {
            return existing.sender();
        }
        self.detach(host_id);
        let connection = HostConnection::connect(&self.handle, host_id, port, token, 0, events);
        let sender = connection.sender();
        self.connections.insert(host_id.to_owned(), connection);
        sender
    }

    pub fn detach(&mut self, host_id: &str) -> bool {
        self.connections.remove(host_id).is_some()
    }

    pub fn detach_all(&mut self) {
        self.connections.clear();
    }

    pub fn sender(&self, host_id: &str) -> Option<HostSender> {
        self.connections.get(host_id).map(HostConnection::sender)
    }

    pub fn connection(&self, host_id: &str) -> Option<&HostConnection> {
        self.connections.get(host_id)
    }

    pub fn contains(&self, host_id: &str) -> bool {
        self.connections.contains_key(host_id)
    }

    pub fn len(&self) -> usize {
        self.connections.len()
    }

    pub fn is_empty(&self) -> bool {
        self.connections.is_empty()
    }

    pub fn host_ids(&self) -> impl Iterator<Item = &str> {
        self.connections.keys().map(String::as_str)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn peek_reads_snapshot_start_and_exit() {
        assert!(matches!(peek(r#"{"type":"snapshot","start":42,"end":50,"title":"t","cols":80,"rows":24}"#), Peek::Snapshot(42)));
        assert!(matches!(peek(r#"{"type":"exit","code":0}"#), Peek::Exit));
        assert!(matches!(peek(r#"{"type":"live","line":{"type":"stream_event"}}"#), Peek::Other));
        assert!(matches!(peek(r#"{"type":"snapshot"}"#), Peek::Other));
        assert!(matches!(peek("not json"), Peek::Other));
    }
}
