//! A phone's view of one host (`Gateway/AttachRelay.cs`): the host's attach stream relayed both ways. The phone may
//! type and make the read-only chat requests; a `resize` would redraw the desktop pane and a `kill` would end the
//! session, so only `input` and the chat requests are forwarded and every other message is dropped where it arrives.

use std::sync::Arc;
use std::time::Duration;

use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt, StreamExt};
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio::sync::Mutex;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

use sd_host::HostRecord;
use sd_host::chat_stream::KIND as CHAT_KIND;

use crate::mini_http::{Cancel, escape};

/// Initial chat snapshots sent to phones are capped so opening a 4 MB session stays fast over slow links; older
/// turns page in through `history`.
pub const DEFAULT_MAX_CHAT_SNAPSHOT_BYTES: usize = 256 * 1024;

const KEEP_ALIVE: Duration = Duration::from_secs(30);
const CLOSE_WAIT: Duration = Duration::from_secs(2);

type HostSocket = WebSocketStream<MaybeTlsStream<TcpStream>>;
type Sink<S> = Arc<Mutex<SplitSink<WebSocketStream<S>, Message>>>;

struct PendingSnapshot {
    header: Vec<u8>,
    start: i64,
    end: i64,
    expected_len: usize,
}

/// Phones attach as passive viewers: the page answers no terminal queries, so the host keeps answering them.
pub fn host_uri(host: &HostRecord, after: i64) -> String {
    format!("ws://127.0.0.1:{}/attach?token={}&after={}&passive=1", host.port, escape(&host.token), after.max(0))
}

/// Relays until either side closes or `cancel` fires. When the host cannot be reached the phone is closed with
/// 1001 `host unreachable` and the error is returned.
pub async fn run<S>(phone: WebSocketStream<S>, host: &HostRecord, after: i64, cancel: &Cancel) -> Result<(), String>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    run_with_limit(phone, host, after, cancel, DEFAULT_MAX_CHAT_SNAPSHOT_BYTES).await
}

pub async fn run_with_limit<S>(
    mut phone: WebSocketStream<S>,
    host: &HostRecord,
    after: i64,
    cancel: &Cancel,
    max_chat_snapshot_bytes: usize,
) -> Result<(), String>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let connect = tokio_tungstenite::connect_async(host_uri(host, after));
    let host_ws: HostSocket = tokio::select! {
        r = connect => match r {
            Ok((ws, _)) => ws,
            Err(e) => {
                close_socket(&mut phone, 1001, "host unreachable").await;
                return Err(e.to_string());
            }
        },
        _ = cancel.cancelled() => {
            let (code, reason) = cancel.close_frame().unwrap_or((1000, "relay ended".into()));
            close_socket(&mut phone, code, &reason).await;
            return Ok(());
        }
    };

    let (phone_tx, phone_rx) = phone.split();
    let (host_tx, host_rx) = host_ws.split();
    let phone_tx: Sink<S> = Arc::new(Mutex::new(phone_tx));
    let host_tx: Sink<MaybeTlsStream<TcpStream>> = Arc::new(Mutex::new(host_tx));

    let mut to_phone =
        tokio::spawn(pump_host_to_phone(host_rx, phone_tx.clone(), after.max(0), max_chat_snapshot_bytes, cancel.clone()));
    let mut to_host = tokio::spawn(pump_phone_to_host(phone_rx, host_tx.clone(), cancel.clone()));
    let first_done_is_phone = tokio::select! {
        _ = &mut to_phone => true,
        _ = &mut to_host => false,
    };

    let (code, reason) = cancel.close_frame().unwrap_or((1000, "relay ended".into()));
    close_sink(&phone_tx, code, &reason).await;
    close_sink(&host_tx, 1000, "relay ended").await;
    let rest = if first_done_is_phone { &mut to_host } else { &mut to_phone };
    if tokio::time::timeout(CLOSE_WAIT, &mut *rest).await.is_err() {
        rest.abort();
    }
    Ok(())
}

/// Whether a message from the phone may reach the host: a well-formed `input` or a chat request; never `resize` or `kill`.
pub fn allowed_toward_host(message: &[u8], is_text: bool) -> bool {
    if !is_text {
        return false;
    }
    let Ok(Value::Object(doc)) = serde_json::from_slice::<Value>(message) else { return false };
    let Some(Value::String(t)) = doc.get("type") else { return false };
    match t.as_str() {
        "history" | "sessions" | "resume" | "rename" | "commands" => true,
        "mcp" | "fork" | "rewind" | "task_action" | "set_cwd" | "btw" => true,
        "input" => matches!(doc.get("data"), Some(Value::String(_))),
        _ => false,
    }
}

async fn pump_host_to_phone<S>(
    mut from: SplitStream<HostSocket>,
    to: Sink<S>,
    requested_after: i64,
    max_chat_snapshot_bytes: usize,
    cancel: Cancel,
) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let mut pending: Option<PendingSnapshot> = None;
    let mut keep_alive = tokio::time::interval_at(tokio::time::Instant::now() + KEEP_ALIVE, KEEP_ALIVE);
    loop {
        let next = tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            _ = keep_alive.tick() => {
                if to.lock().await.send(Message::Pong(Default::default())).await.is_err() { break; }
                continue;
            }
            next = from.next() => next,
        };
        let (bytes, is_text) = match next {
            Some(Ok(Message::Text(t))) => (t.as_bytes().to_vec(), true),
            Some(Ok(Message::Binary(b))) => (b.to_vec(), false),
            Some(Ok(Message::Ping(_) | Message::Pong(_) | Message::Frame(_))) => continue,
            Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
        };

        if let Some(p) = pending.take() {
            if !is_text && bytes.len() == p.expected_len {
                let (header, body) = trim_chat_snapshot(&p.header, p.start, p.end, &bytes, max_chat_snapshot_bytes);
                let mut sink = to.lock().await;
                if sink.send(text_message(&header)).await.is_err() || sink.send(Message::binary(body.to_vec())).await.is_err() {
                    return;
                }
                continue;
            }
            if to.lock().await.send(text_message(&p.header)).await.is_err() {
                return;
            }
        }

        if is_text
            && max_chat_snapshot_bytes > 0
            && let Some(parsed) = parse_trimmable_chat_snapshot(&bytes, requested_after, max_chat_snapshot_bytes)
        {
            pending = Some(parsed);
            continue;
        }

        let message = if is_text { text_message(&bytes) } else { Message::binary(bytes) };
        if to.lock().await.send(message).await.is_err() {
            return;
        }
    }
    if let Some(p) = pending
        && !cancel.is_cancelled()
    {
        let _ = to.lock().await.send(text_message(&p.header)).await;
    }
}

async fn pump_phone_to_host<S>(mut from: SplitStream<WebSocketStream<S>>, to: Sink<MaybeTlsStream<TcpStream>>, cancel: Cancel)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    loop {
        let next = tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            next = from.next() => next,
        };
        let message = match next {
            Some(Ok(Message::Text(t))) => {
                if !allowed_toward_host(t.as_bytes(), true) {
                    continue;
                }
                Message::Text(t)
            }
            Some(Ok(Message::Binary(_) | Message::Ping(_) | Message::Pong(_) | Message::Frame(_))) => continue,
            Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
        };
        if to.lock().await.send(message).await.is_err() {
            return;
        }
    }
}

fn text_message(bytes: &[u8]) -> Message {
    Message::text(String::from_utf8_lossy(bytes).into_owned())
}

fn parse_trimmable_chat_snapshot(header: &[u8], requested_after: i64, max_bytes: usize) -> Option<PendingSnapshot> {
    if header.first() != Some(&b'{') {
        return None;
    }
    let Ok(Value::Object(root)) = serde_json::from_slice::<Value>(header) else { return None };
    if root.get("type").and_then(Value::as_str) != Some("snapshot") || root.get("kind").and_then(Value::as_str) != Some(CHAT_KIND) {
        return None;
    }
    let start = root.get("start").and_then(Value::as_i64)?;
    let end = root.get("end").and_then(Value::as_i64)?;
    if requested_after > 0 && start == requested_after {
        return None;
    }
    let len = end.checked_sub(start)?;
    if len <= max_bytes as i64 || len > i32::MAX as i64 {
        return None;
    }
    Some(PendingSnapshot { header: header.to_vec(), start, end, expected_len: len as usize })
}

/// Trims a chat snapshot body to at most `max_bytes`, starting on a line boundary at a top-level message a viewer
/// can page back from, and rewrites the header's `start` so the sequence stays exact.
pub fn trim_chat_snapshot<'a>(header: &[u8], orig_start: i64, orig_end: i64, data: &'a [u8], max_bytes: usize) -> (Vec<u8>, &'a [u8]) {
    let whole = (header.to_vec(), data);
    if max_bytes == 0 || data.len() <= max_bytes {
        return whole;
    }
    let target = data.len() - max_bytes;
    let mut start_idx = match index_of(data, b'\n', target) {
        Some(nl) if nl + 1 < data.len() => nl + 1,
        _ => last_index_of(data, b'\n', target).map_or(0, |p| p + 1),
    };

    if start_idx > 0 && !has_history_anchor(&data[start_idx..]) {
        let mut probe = start_idx;
        while probe > 0 {
            let line_end = probe - 1;
            let line_start = if line_end > 0 { last_index_of(data, b'\n', line_end - 1).map_or(0, |p| p + 1) } else { 0 };
            if is_history_anchor(&data[line_start..line_end]) {
                start_idx = line_start;
                break;
            }
            probe = line_start;
            if probe == 0 {
                start_idx = 0;
            }
        }
    }

    if start_idx == 0 {
        return whole;
    }
    let trimmed_len = data.len() - start_idx;
    let new_start = orig_end - trimmed_len as i64;
    if new_start <= orig_start {
        return whole;
    }
    let Ok(Value::Object(mut obj)) = serde_json::from_slice::<Value>(header) else { return whole };
    obj.insert("start".into(), Value::from(new_start));
    obj.insert("earlier".into(), Value::Bool(true));
    obj.insert("cut".into(), Value::Bool(false));
    match serde_json::to_vec(&Value::Object(obj)) {
        Ok(h) => (h, &data[start_idx..]),
        Err(_) => whole,
    }
}

fn index_of(data: &[u8], b: u8, from: usize) -> Option<usize> {
    data.get(from..)?.iter().position(|&x| x == b).map(|p| p + from)
}

fn last_index_of(data: &[u8], b: u8, from_inclusive: usize) -> Option<usize> {
    let end = from_inclusive.checked_add(1)?.min(data.len());
    data[..end].iter().rposition(|&x| x == b)
}

fn has_history_anchor(slice: &[u8]) -> bool {
    slice.split(|&b| b == b'\n').any(|line| !line.is_empty() && is_history_anchor(line))
}

fn is_history_anchor(mut line: &[u8]) -> bool {
    while let Some((&last, rest)) = line.split_last() {
        if matches!(last, b'\r' | b' ' | b'\t') {
            line = rest;
        } else {
            break;
        }
    }
    if line.len() < 2 || line[0] != b'{' {
        return false;
    }
    let Some(Ok(Value::Object(root))) = serde_json::Deserializer::from_slice(line).into_iter::<Value>().next() else {
        return false;
    };
    if !matches!(root.get("type").and_then(Value::as_str), Some("user" | "assistant")) {
        return false;
    }
    if root.get("parent_tool_use_id").and_then(Value::as_str).is_some_and(|p| !p.is_empty()) {
        return false;
    }
    if root.get("partial") == Some(&Value::Bool(true)) {
        return false;
    }
    if root.get("uuid").and_then(Value::as_str).is_some_and(|u| !u.is_empty()) {
        return true;
    }
    matches!(root.get("at"), Some(Value::Number(_)))
}

fn close_message(code: u16, reason: &str) -> Message {
    Message::Close(Some(CloseFrame { code: CloseCode::from(code), reason: reason.to_string().into() }))
}

async fn close_sink<S>(sink: &Sink<S>, code: u16, reason: &str)
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let _ = tokio::time::timeout(CLOSE_WAIT, async {
        let mut s = sink.lock().await;
        let _ = s.send(close_message(code, reason)).await;
    })
    .await;
}

/// Sends a close frame if the socket is still open; never fails and never waits more than two seconds.
pub async fn close_socket<S>(ws: &mut WebSocketStream<S>, code: u16, reason: &str)
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let _ = tokio::time::timeout(CLOSE_WAIT, ws.send(close_message(code, reason))).await;
}

#[cfg(test)]
pub(crate) mod fake_host {
    use std::sync::Arc;
    use std::sync::Mutex as StdMutex;

    use futures_util::{SinkExt, StreamExt};
    use tokio::net::{TcpListener, TcpStream};
    use tokio::sync::{Notify, mpsc};
    use tokio_tungstenite::WebSocketStream;
    use tokio_tungstenite::tungstenite::Message;
    use tokio_tungstenite::tungstenite::protocol::Role;

    use sd_host::HostRecord;

    use crate::mini_http;

    /// Frames the host sends on attach, in order: `true` for text, `false` for binary.
    pub type Script = Vec<(bool, Vec<u8>)>;

    /// A stand-in for a host's attach server: records what it is asked, sends what the test scripted.
    pub struct FakeHost {
        pub record: HostRecord,
        pub received: Arc<StdMutex<Vec<String>>>,
        pub target: Arc<StdMutex<Option<String>>>,
        pub connected: Arc<Notify>,
        pub client_closed: Arc<Notify>,
        script: Arc<StdMutex<Script>>,
        close_tx: mpsc::UnboundedSender<()>,
        listener: Option<TcpListener>,
        close_rx: Option<mpsc::UnboundedReceiver<()>>,
    }

    impl FakeHost {
        pub async fn new() -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let record = HostRecord {
                id: "fakehost0001".into(),
                session_id: "fake-session".into(),
                provider: "Claude".into(),
                protocol: 4,
                port,
                token: "FAKETOKEN".into(),
                host_pid: std::process::id(),
                ..Default::default()
            };
            let (close_tx, close_rx) = mpsc::unbounded_channel();
            let first = sd_host::host_program::terminal_snapshot_json(0, 0, "fake", 120, 30).into_bytes();
            Self {
                record,
                received: Default::default(),
                target: Default::default(),
                connected: Arc::new(Notify::new()),
                client_closed: Arc::new(Notify::new()),
                script: Arc::new(StdMutex::new(vec![(true, first)])),
                close_tx,
                listener: Some(listener),
                close_rx: Some(close_rx),
            }
        }

        pub fn set_script(&self, script: Script) {
            *self.script.lock().unwrap() = script;
        }

        pub fn push_script(&self, text: bool, data: Vec<u8>) {
            self.script.lock().unwrap().push((text, data));
        }

        pub fn received(&self) -> Vec<String> {
            self.received.lock().unwrap().clone()
        }

        pub fn close(&self) {
            let _ = self.close_tx.send(());
        }

        /// Starts accepting the one connection the test makes. Call once the record and script are final.
        pub fn start(&mut self) {
            let listener = self.listener.take().expect("started once");
            let mut close_rx = self.close_rx.take().expect("started once");
            let token = self.record.token.clone();
            let (received, target, connected, closed, script) =
                (self.received.clone(), self.target.clone(), self.connected.clone(), self.client_closed.clone(), self.script.clone());
            tokio::spawn(async move {
                let Ok((mut tcp, _)) = listener.accept().await else { return };
                let Some(r) = mini_http::read_request(&mut tcp).await else { return };
                *target.lock().unwrap() = Some(r.target.clone());
                if r.query.get("token") != Some(&token) {
                    let _ = mini_http::write_status(&mut tcp, 403, "Forbidden", "").await;
                    return;
                }
                let _ = mini_http::write_upgrade(&mut tcp, r.websocket_key()).await;
                let mut ws: WebSocketStream<TcpStream> = WebSocketStream::from_partially_read(tcp, r.leftover, Role::Server, None).await;
                connected.notify_one();
                let frames = script.lock().unwrap().clone();
                for (text, data) in frames {
                    let m = if text { Message::text(String::from_utf8(data).unwrap()) } else { Message::binary(data) };
                    if ws.send(m).await.is_err() {
                        closed.notify_one();
                        return;
                    }
                }
                loop {
                    tokio::select! {
                        m = ws.next() => match m {
                            Some(Ok(Message::Text(t))) => received.lock().unwrap().push(t.to_string()),
                            Some(Ok(Message::Binary(b))) => received.lock().unwrap().push(String::from_utf8_lossy(&b).into_owned()),
                            Some(Ok(_)) => {}
                            _ => break,
                        },
                        Some(()) = close_rx.recv() => {
                            let _ = ws.close(None).await;
                        }
                    }
                }
                closed.notify_one();
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use futures_util::{SinkExt, StreamExt};
    use tokio::net::{TcpListener, TcpStream};
    use tokio_tungstenite::tungstenite::Message;
    use tokio_tungstenite::tungstenite::protocol::Role;
    use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

    use super::fake_host::FakeHost;
    use super::*;
    use crate::mini_http;

    type Phone = WebSocketStream<MaybeTlsStream<TcpStream>>;

    async fn phone_pair() -> (WebSocketStream<TcpStream>, Phone) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://127.0.0.1:{}/", listener.local_addr().unwrap().port());
        let connect = tokio::spawn(async move { tokio_tungstenite::connect_async(url).await.unwrap().0 });
        let (mut tcp, _) = listener.accept().await.unwrap();
        let r = mini_http::read_request(&mut tcp).await.unwrap();
        mini_http::write_upgrade(&mut tcp, r.websocket_key()).await.unwrap();
        let server = WebSocketStream::from_partially_read(tcp, r.leftover, Role::Server, None).await;
        (server, connect.await.unwrap())
    }

    async fn receive(ws: &mut Phone) -> Message {
        loop {
            match tokio::time::timeout(Duration::from_secs(10), ws.next()).await.expect("a frame in time") {
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
                Some(Ok(m)) => return m,
                other => return Message::Close(other.and_then(|r| r.err()).map(|_| CloseFrame { code: CloseCode::Abnormal, reason: "".into() })),
            }
        }
    }

    async fn send(ws: &mut Phone, text: &str) {
        ws.send(Message::text(text.to_string())).await.unwrap();
    }

    async fn wait_for(cond: impl Fn() -> bool, ms: u64) {
        let deadline = tokio::time::Instant::now() + Duration::from_millis(ms);
        while !cond() && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    async fn connected(host: &FakeHost) {
        tokio::time::timeout(Duration::from_secs(10), host.connected.notified()).await.expect("host connected");
    }

    #[tokio::test]
    async fn only_input_reaches_the_host() {
        let mut host = FakeHost::new().await;
        host.start();
        let (server, mut phone) = phone_pair().await;
        let cancel = Cancel::new();
        let record = host.record.clone();
        let c = cancel.clone();
        let relay = tokio::spawn(async move { run(server, &record, 0, &c).await });
        connected(&host).await;
        assert!(matches!(receive(&mut phone).await, Message::Text(_)));

        send(&mut phone, r#"{"type":"resize","cols":10,"rows":5}"#).await;
        send(&mut phone, r#"{"type":"kill"}"#).await;
        send(&mut phone, "not json").await;
        phone.send(Message::binary(vec![1u8, 2, 3])).await.unwrap();
        send(&mut phone, r#"{"type":"input","data":"ls\r"}"#).await;
        send(&mut phone, r#"{"type":"input"}"#).await;
        wait_for(|| !host.received().is_empty(), 5000).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(host.received(), vec![r#"{"type":"input","data":"ls\r"}"#.to_string()]);

        phone.close(None).await.unwrap();
        tokio::time::timeout(Duration::from_secs(10), relay).await.unwrap().unwrap().unwrap();
    }

    #[tokio::test]
    async fn the_after_sequence_is_passed_to_the_host_and_frames_come_back_in_order() {
        let mut host = FakeHost::new().await;
        host.push_script(false, vec![65, 66]);
        host.push_script(false, vec![67]);
        host.start();
        let (server, mut phone) = phone_pair().await;
        let cancel = Cancel::new();
        let record = host.record.clone();
        let c = cancel.clone();
        let relay = tokio::spawn(async move { run(server, &record, 4096, &c).await });

        connected(&host).await;
        let target = host.target.lock().unwrap().clone().unwrap();
        assert!(target.starts_with("/attach?token=FAKETOKEN&after=4096"), "{target}");
        assert!(target.contains("&passive=1"));

        match receive(&mut phone).await {
            Message::Text(t) => assert!(t.contains("\"cols\":120")),
            other => panic!("{other:?}"),
        }
        assert_eq!(receive(&mut phone).await, Message::binary(vec![65u8, 66]));
        assert_eq!(receive(&mut phone).await, Message::binary(vec![67u8]));

        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(10), relay).await.unwrap().unwrap().unwrap();
    }

    #[tokio::test]
    async fn closing_either_side_closes_the_other() {
        {
            let mut host = FakeHost::new().await;
            host.start();
            let (server, mut phone) = phone_pair().await;
            let record = host.record.clone();
            let relay = tokio::spawn(async move { run(server, &record, 0, &Cancel::new()).await });
            connected(&host).await;
            phone.close(None).await.unwrap();
            tokio::time::timeout(Duration::from_secs(5), host.client_closed.notified()).await.expect("host saw the close");
            tokio::time::timeout(Duration::from_secs(10), relay).await.unwrap().unwrap().unwrap();
        }
        {
            let mut host = FakeHost::new().await;
            host.start();
            let (server, mut phone) = phone_pair().await;
            let record = host.record.clone();
            let relay = tokio::spawn(async move { run(server, &record, 0, &Cancel::new()).await });
            connected(&host).await;
            receive(&mut phone).await;
            host.close();
            assert!(matches!(receive(&mut phone).await, Message::Close(_)));
            tokio::time::timeout(Duration::from_secs(10), relay).await.unwrap().unwrap().unwrap();
        }
    }

    #[test]
    fn the_filter_lets_through_only_what_is_typed_and_the_chat_requests() {
        let cases: &[(&str, bool)] = &[
            (r#"{"type":"input","data":"x"}"#, true),
            (r#"{"type":"input","data":""}"#, true),
            (r#"{"type":"input"}"#, false),
            (r#"{"type":"resize","cols":1,"rows":1}"#, false),
            (r#"{"type":"kill"}"#, false),
            (r#"{"type":"history","request":"q1","before":120}"#, true),
            (r#"{"type":"history","request":"q2","uuid":"abc-1"}"#, true),
            (r#"{"type":"sessions","request":"q3"}"#, true),
            (r#"{"type":"resume","request":"q4","session":"11111111-1111-4111-8111-111111111111"}"#, true),
            (r#"{"type":"rename","request":"n1","name":"named from a phone"}"#, true),
            (r#"{"type":"commands","request":"c1"}"#, true),
            (r#"{"type":"mcp","request":"m1","action":"list"}"#, true),
            (r#"{"type":"fork","request":"f1","messageId":"msg-1","turnId":"t-1"}"#, true),
            (r#"{"type":"rewind","request":"r1","messageId":"msg-1","dryRun":true}"#, true),
            (r#"{"type":"task_action","request":"k1","action":"stop","taskId":"task-1"}"#, true),
            (r#"{"type":"set_cwd","request":"d1","path":"C:\\Repos"}"#, true),
            (r#"{"type":"btw","request":"b1","question":"what changed?"}"#, true),
            (r#"{"type":"MCP"}"#, false),
            (r#"{"type":"btw "}"#, false),
            (r#"{"type":"resize","cols":80,"rows":24}"#, false),
            (r#"{"type":"kill","request":"x"}"#, false),
            (r#"{"type":"input","data":7}"#, false),
            (r#"{"type":"input","data":null}"#, false),
            (r#"{"type":"btw""#, false),
            (r#"{"kind":"btw"}"#, false),
            (r#""btw""#, false),
            ("", false),
            (r#"{"type":7}"#, false),
            ("[]", false),
            ("nope", false),
        ];
        for (message, allowed) in cases {
            assert_eq!(allowed_toward_host(message.as_bytes(), true), *allowed, "{message}");
        }
    }

    #[test]
    fn a_binary_frame_never_reaches_the_host_whatever_it_holds() {
        for message in [r#"{"type":"input","data":"x"}"#, r#"{"type":"btw","request":"b1","question":"q"}"#, r#"{"type":"fork","request":"f1"}"#] {
            assert!(!allowed_toward_host(message.as_bytes(), false));
        }
    }

    #[tokio::test]
    async fn rev11_chat_requests_reach_the_host_while_resize_and_kill_do_not() {
        let mut host = FakeHost::new().await;
        host.start();
        let (server, mut phone) = phone_pair().await;
        let record = host.record.clone();
        let relay = tokio::spawn(async move { run(server, &record, 0, &Cancel::new()).await });
        connected(&host).await;
        receive(&mut phone).await;

        let allowed = [
            r#"{"type":"mcp","request":"m1"}"#,
            r#"{"type":"fork","request":"f1","messageId":"a"}"#,
            r#"{"type":"rewind","request":"r1","messageId":"a","dryRun":true}"#,
            r#"{"type":"task_action","request":"k1","action":"stop","taskId":"t"}"#,
            r#"{"type":"set_cwd","request":"d1","path":"C:\\x"}"#,
            r#"{"type":"btw","request":"b1","question":"q"}"#,
        ];
        send(&mut phone, r#"{"type":"resize","cols":10,"rows":5}"#).await;
        for m in allowed {
            send(&mut phone, m).await;
        }
        send(&mut phone, r#"{"type":"kill"}"#).await;
        phone.send(Message::binary(br#"{"type":"btw","request":"bin"}"#.to_vec())).await.unwrap();
        send(&mut phone, r#"{"type":"input","data":"end"}"#).await;

        wait_for(|| host.received().len() > allowed.len(), 5000).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        let mut expected: Vec<String> = allowed.iter().map(|s| s.to_string()).collect();
        expected.push(r#"{"type":"input","data":"end"}"#.into());
        assert_eq!(host.received(), expected);

        phone.close(None).await.unwrap();
        tokio::time::timeout(Duration::from_secs(10), relay).await.unwrap().unwrap().unwrap();
    }

    fn header_value(header: &[u8]) -> Value {
        serde_json::from_slice(header).unwrap()
    }

    #[test]
    fn large_chat_snapshot_trims_to_clean_line_boundary_with_history_anchor_and_exact_seq() {
        let mut sb = String::new();
        for i in 0..20 {
            sb.push_str(&format!(
                "{{\"type\":\"assistant\",\"uuid\":\"msg-{i}\",\"message\":{{\"role\":\"assistant\",\"content\":[{{\"type\":\"text\",\"text\":\"{}\"}}]}}}}\n",
                "x".repeat(80)
            ));
        }
        let full = sb.as_bytes();
        let (orig_start, orig_end) = (1000i64, 1000 + full.len() as i64);
        let header = format!(
            "{{\"type\":\"snapshot\",\"start\":{orig_start},\"end\":{orig_end},\"kind\":\"chat\",\"chat\":10,\"earlier\":false,\"epoch\":1,\"cut\":false}}"
        );
        let (out_header, out_body) = trim_chat_snapshot(header.as_bytes(), orig_start, orig_end, full, 400);
        let doc = header_value(&out_header);
        assert_eq!(doc["end"].as_i64(), Some(orig_end));
        assert_eq!(doc["start"].as_i64(), Some(orig_end - out_body.len() as i64));
        assert!(!out_body.is_empty() && out_body.len() <= 400);
        assert_eq!(doc["earlier"], Value::Bool(true));
        assert_eq!(doc["cut"], Value::Bool(false));
        let text = String::from_utf8_lossy(out_body);
        assert!(text.starts_with("{\"type\":\"assistant\",\"uuid\":\"msg-"));
        let last = text.split("\"uuid\":\"").last().unwrap().split('"').next().unwrap();
        assert_eq!(last, "msg-19");
    }

    #[test]
    fn trimming_expands_past_subagent_tail_to_include_a_top_level_anchor() {
        let mut sb = String::new();
        sb.push_str("{\"type\":\"user\",\"uuid\":\"top-1\",\"message\":{\"role\":\"user\",\"content\":\"old\"}}\n");
        sb.push_str("{\"type\":\"assistant\",\"uuid\":\"top-2\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"tool_use\",\"id\":\"call-1\",\"name\":\"Agent\"}]}}\n");
        for i in 0..6 {
            sb.push_str(&format!(
                "{{\"type\":\"assistant\",\"uuid\":\"sub-{i}\",\"parent_tool_use_id\":\"call-1\",\"message\":{{\"role\":\"assistant\",\"content\":[{{\"type\":\"text\",\"text\":\"{}\"}}]}}}}\n",
                "y".repeat(60)
            ));
        }
        let full = sb.as_bytes();
        let orig_end = full.len() as i64;
        let header = format!("{{\"type\":\"snapshot\",\"start\":0,\"end\":{orig_end},\"kind\":\"chat\",\"chat\":10,\"earlier\":false,\"epoch\":1,\"cut\":false}}");
        let (out_header, out_body) = trim_chat_snapshot(header.as_bytes(), 0, orig_end, full, 250);
        let text = String::from_utf8_lossy(out_body);
        assert!(text.starts_with("{\"type\":\"assistant\",\"uuid\":\"top-2\""), "{text}");
        assert!(!text.contains("\"top-1\""));
        let doc = header_value(&out_header);
        assert_eq!(doc["start"].as_i64(), Some(orig_end - out_body.len() as i64));
        assert_eq!(doc["earlier"], Value::Bool(true));
    }

    #[tokio::test]
    async fn large_initial_chat_snapshot_is_trimmed_over_relay_but_incremental_reconnect_is_not() {
        let mut sb = String::new();
        for i in 0..12 {
            sb.push_str(&format!(
                "{{\"type\":\"assistant\",\"uuid\":\"m-{i}\",\"message\":{{\"role\":\"assistant\",\"content\":[{{\"type\":\"text\",\"text\":\"{}\"}}]}}}}\n",
                "z".repeat(80)
            ));
        }
        let full = sb.into_bytes();
        let snapshot = format!(
            "{{\"type\":\"snapshot\",\"start\":500,\"end\":{},\"kind\":\"chat\",\"chat\":10,\"earlier\":false,\"epoch\":1,\"cut\":false}}",
            500 + full.len()
        );

        for (after, trimmed) in [(0i64, true), (500, false)] {
            let mut host = FakeHost::new().await;
            host.record.kind = CHAT_KIND.into();
            host.set_script(vec![(true, snapshot.clone().into_bytes()), (false, full.clone())]);
            host.start();
            let (server, mut phone) = phone_pair().await;
            let cancel = Cancel::new();
            let (record, c) = (host.record.clone(), cancel.clone());
            let relay = tokio::spawn(async move { run_with_limit(server, &record, after, &c, 350).await });

            let Message::Text(f1) = receive(&mut phone).await else { panic!("header first") };
            let Message::Binary(f2) = receive(&mut phone).await else { panic!("body second") };
            let doc: Value = serde_json::from_str(f1.as_str()).unwrap();
            if trimmed {
                assert!(!f2.is_empty() && f2.len() <= 350);
                assert_eq!(doc["start"].as_i64(), Some(500 + full.len() as i64 - f2.len() as i64));
                assert_eq!(doc["earlier"], Value::Bool(true));
            } else {
                assert_eq!(f2.len(), full.len());
                assert_eq!(doc["start"].as_i64(), Some(500));
                assert_eq!(doc["earlier"], Value::Bool(false));
            }
            cancel.cancel();
            tokio::time::timeout(Duration::from_secs(10), relay).await.unwrap().unwrap().unwrap();
        }
    }

    #[tokio::test]
    async fn an_unreachable_host_closes_the_phone_as_unreachable() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let record = HostRecord { port, token: "x".into(), protocol: 4, ..Default::default() };
        let (server, mut phone) = phone_pair().await;
        assert!(run(server, &record, 0, &Cancel::new()).await.is_err());
        match receive(&mut phone).await {
            Message::Close(Some(f)) => assert_eq!((u16::from(f.code), f.reason.as_str()), (1001, "host unreachable")),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn the_host_uri_escapes_the_token_and_never_asks_for_a_negative_sequence() {
        let record = HostRecord { port: 4100, token: "a b+c".into(), ..Default::default() };
        assert_eq!(host_uri(&record, -5), "ws://127.0.0.1:4100/attach?token=a%20b%2Bc&after=0&passive=1");
        assert_eq!(host_uri(&record, 7), "ws://127.0.0.1:4100/attach?token=a%20b%2Bc&after=7&passive=1");
    }
}
