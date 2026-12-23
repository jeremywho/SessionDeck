//! Just enough HTTP/1.1 for a loopback or LAN listener on a plain TCP socket (`Gateway/MiniHttp.cs`): read a
//! request head, parse its first line and query, answer, or finish a WebSocket handshake. No URL ACL, no admin
//! rights.

use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use chrono::{DateTime, Timelike, Utc};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::Notify;
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;

const MAX_HEAD: usize = 65536;
const HEAD_CHUNK: usize = 4096;
const BODY_CHUNK: usize = 16 * 1024;
pub const HEAD_TIMEOUT: Duration = Duration::from_secs(10);
pub const BODY_TIMEOUT: Duration = Duration::from_secs(15);
pub const WRITE_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Request {
    pub method: String,
    pub path: String,
    pub target: String,
    headers: Vec<(String, String)>,
    pub query: HashMap<String, String>,
    pub leftover: Vec<u8>,
}

impl Request {
    /// The last value sent under `name`, matched case-insensitively; empty when absent.
    pub fn header(&self, name: &str) -> &str {
        self.headers
            .iter()
            .rev()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
            .unwrap_or("")
    }

    pub fn headers(&self) -> &[(String, String)] {
        &self.headers
    }

    pub fn query_value(&self, name: &str) -> Option<&str> {
        self.query.get(name).map(String::as_str)
    }

    pub fn websocket_key(&self) -> &str {
        self.header("Sec-WebSocket-Key")
    }

    pub fn is_websocket_upgrade(&self) -> bool {
        !self.websocket_key().is_empty()
    }
}

/// The request head (up to the blank line) and whatever was read past it.
pub async fn read_head<S: AsyncRead + Unpin>(s: &mut S) -> Option<(String, Vec<u8>)> {
    read_head_timeout(s, HEAD_TIMEOUT, &Cancel::new()).await
}

pub async fn read_head_timeout<S: AsyncRead + Unpin>(s: &mut S, timeout: Duration, cancel: &Cancel) -> Option<(String, Vec<u8>)> {
    let deadline = tokio::time::Instant::now() + timeout;
    let mut buf = Vec::with_capacity(HEAD_CHUNK);
    let mut chunk = [0u8; HEAD_CHUNK];
    while buf.len() < MAX_HEAD {
        let want = (MAX_HEAD - buf.len()).min(chunk.len());
        let n = tokio::select! {
            biased;
            _ = cancel.cancelled() => return None,
            res = tokio::time::timeout_at(deadline, s.read(&mut chunk[..want])) => match res {
                Ok(Ok(n)) => n,
                _ => return None,
            },
        };
        if n == 0 {
            return None;
        }
        let scan_from = buf.len().saturating_sub(3);
        buf.extend_from_slice(&chunk[..n]);
        if let Some(rel) = find(&buf[scan_from..], b"\r\n\r\n") {
            let at = scan_from + rel;
            let head = buf[..at].iter().map(|&b| if b.is_ascii() { b as char } else { '?' }).collect();
            return Some((head, buf[at + 4..].to_vec()));
        }
    }
    None
}

pub async fn read_request<S: AsyncRead + Unpin>(s: &mut S) -> Option<Request> {
    read_request_timeout(s, HEAD_TIMEOUT, &Cancel::new()).await
}

pub async fn read_request_timeout<S: AsyncRead + Unpin>(s: &mut S, timeout: Duration, cancel: &Cancel) -> Option<Request> {
    let (head, leftover) = read_head_timeout(s, timeout, cancel).await?;
    parse(&head, leftover)
}

pub fn parse(head: &str, leftover: Vec<u8>) -> Option<Request> {
    let mut lines = head.split("\r\n");
    let first: Vec<&str> = lines.next()?.split(' ').collect();
    if first.len() < 2 {
        return None;
    }
    let mut headers = Vec::new();
    for l in lines {
        if let Some(colon) = l.find(':')
            && colon > 0
        {
            headers.push((l[..colon].trim().to_string(), l[colon + 1..].trim().to_string()));
        }
    }
    let target = first[1].to_string();
    let path = match target.find('?') {
        Some(q) => target[..q].to_string(),
        None => target.clone(),
    };
    Some(Request { method: first[0].to_string(), query: parse_query(&target), path, target, headers, leftover })
}

/// The query of a request target, each name and value percent-decoded (`+` stays a plus, as `Uri.UnescapeDataString` leaves it).
pub fn parse_query(target: &str) -> HashMap<String, String> {
    let mut d = HashMap::new();
    let Some(q) = target.find('?') else { return d };
    for part in target[q + 1..].split('&').filter(|p| !p.is_empty()) {
        match part.find('=') {
            None => {
                d.insert(unescape(part), String::new());
            }
            Some(eq) => {
                d.insert(unescape(&part[..eq]), unescape(&part[eq + 1..]));
            }
        }
    }
    d
}

/// Percent-decoding that leaves malformed escapes as they were.
pub fn unescape(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(h), Some(l)) = (hex(bytes[i + 1]), hex(bytes[i + 2]))
        {
            out.push(h << 4 | l);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

/// `Uri.EscapeDataString`: every byte outside the RFC 3986 unreserved set is percent-encoded.
pub fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for &b in s.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn hex(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

/// The body of a request whose head has been read: what came with the head plus the rest of `Content-Length`, capped.
pub async fn read_body<S: AsyncRead + Unpin>(s: &mut S, r: &Request, max_bytes: usize) -> Vec<u8> {
    read_body_timeout(s, r, max_bytes, BODY_TIMEOUT, &Cancel::new()).await.unwrap_or_default()
}

/// Incremental body read bounded by `max_bytes`, total wall-clock `timeout`, and `cancel`. Returns `None` on timeout,
/// cancellation, transport read error, or premature EOF so callers drop truncated requests instead of acting on partial payloads.
pub async fn read_body_timeout<S: AsyncRead + Unpin>(
    s: &mut S,
    r: &Request,
    max_bytes: usize,
    timeout: Duration,
    cancel: &Cancel,
) -> Option<Vec<u8>> {
    let length = r.header("Content-Length").trim().parse::<i64>().map(|l| l.clamp(0, max_bytes as i64) as usize).unwrap_or(0);
    let have = r.leftover.len().min(length);
    let mut body = Vec::with_capacity(have);
    body.extend_from_slice(&r.leftover[..have]);
    if body.len() >= length {
        return Some(body);
    }
    let deadline = tokio::time::Instant::now() + timeout;
    let mut chunk = [0u8; BODY_CHUNK];
    while body.len() < length {
        let want = (length - body.len()).min(chunk.len());
        let n = tokio::select! {
            biased;
            _ = cancel.cancelled() => return None,
            res = tokio::time::timeout_at(deadline, s.read(&mut chunk[..want])) => match res {
                Ok(Ok(n)) => n,
                _ => return None,
            },
        };
        if n == 0 {
            return None;
        }
        body.extend_from_slice(&chunk[..n]);
    }
    Some(body)
}

pub fn accept_key(key: &str) -> String {
    derive_accept_key(key.as_bytes())
}

pub async fn write_ascii<S: AsyncWrite + Unpin>(s: &mut S, text: &str) -> std::io::Result<()> {
    write_ascii_cancel(s, text, &Cancel::new()).await
}

pub async fn write_ascii_cancel<S: AsyncWrite + Unpin>(s: &mut S, text: &str, cancel: &Cancel) -> std::io::Result<()> {
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(std::io::Error::new(std::io::ErrorKind::Interrupted, "write cancelled")),
        res = tokio::time::timeout(WRITE_TIMEOUT, async {
            s.write_all(text.as_bytes()).await?;
            s.flush().await
        }) => res.map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "write timed out"))?,
    }
}

pub async fn write_status<S: AsyncWrite + Unpin>(s: &mut S, status: u16, reason: &str, extra_headers: &str) -> std::io::Result<()> {
    write_status_cancel(s, status, reason, extra_headers, &Cancel::new()).await
}

pub async fn write_status_cancel<S: AsyncWrite + Unpin>(s: &mut S, status: u16, reason: &str, extra_headers: &str, cancel: &Cancel) -> std::io::Result<()> {
    let text = if status == 304 {
        format!("HTTP/1.1 {status} {reason}\r\n{extra_headers}Connection: close\r\n\r\n")
    } else {
        format!("HTTP/1.1 {status} {reason}\r\n{extra_headers}Content-Length: 0\r\nConnection: close\r\n\r\n")
    };
    write_ascii_cancel(s, &text, cancel).await
}

pub async fn write_body<S: AsyncWrite + Unpin>(
    s: &mut S,
    status: u16,
    reason: &str,
    content_type: &str,
    body: &[u8],
    extra_headers: &str,
) -> std::io::Result<()> {
    write_body_cancel(s, status, reason, content_type, body, extra_headers, &Cancel::new()).await
}

pub async fn write_body_cancel<S: AsyncWrite + Unpin>(
    s: &mut S,
    status: u16,
    reason: &str,
    content_type: &str,
    body: &[u8],
    extra_headers: &str,
    cancel: &Cancel,
) -> std::io::Result<()> {
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\n{extra_headers}Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(std::io::Error::new(std::io::ErrorKind::Interrupted, "write cancelled")),
        res = tokio::time::timeout(WRITE_TIMEOUT, async {
            s.write_all(head.as_bytes()).await?;
            s.write_all(body).await?;
            s.flush().await
        }) => res.map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "write timed out"))?,
    }
}

pub async fn write_json<S: AsyncWrite + Unpin>(s: &mut S, status: u16, reason: &str, json: &str) -> std::io::Result<()> {
    write_json_cancel(s, status, reason, json, &Cancel::new()).await
}

pub async fn write_json_cancel<S: AsyncWrite + Unpin>(s: &mut S, status: u16, reason: &str, json: &str, cancel: &Cancel) -> std::io::Result<()> {
    write_body_cancel(s, status, reason, "application/json", json.as_bytes(), "", cancel).await
}

pub async fn write_upgrade<S: AsyncWrite + Unpin>(s: &mut S, key: &str) -> std::io::Result<()> {
    write_upgrade_cancel(s, key, &Cancel::new()).await
}

pub async fn write_upgrade_cancel<S: AsyncWrite + Unpin>(s: &mut S, key: &str, cancel: &Cancel) -> std::io::Result<()> {
    write_ascii_cancel(
        s,
        &format!(
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\n\r\n",
            accept_key(key)
        ),
        cancel,
    )
    .await
}

/// Equal bytes compared in time that does not depend on where they differ; an empty side never matches.
pub fn fixed_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.is_empty() || b.is_empty() || a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b) {
        diff |= x ^ y;
    }
    std::hint::black_box(diff) == 0
}

/// A UTC time as `System.Text.Json` writes a `DateTime`: up to seven fraction digits, trailing zeros dropped, then `Z`.
pub fn utc_text(at: DateTime<Utc>) -> String {
    let mut text = at.format("%Y-%m-%dT%H:%M:%S").to_string();
    let ticks = at.nanosecond() % 1_000_000_000 / 100;
    if ticks > 0 {
        let frac = format!("{ticks:07}");
        text.push('.');
        text.push_str(frac.trim_end_matches('0'));
    }
    text.push('Z');
    text
}

/// A cancellation signal shared by listeners, sockets and relays. A child is cancelled with its parent; a socket
/// cancelled with a close frame is closed with that code instead of a normal closure.
#[derive(Clone, Default)]
pub struct Cancel {
    inner: Arc<CancelInner>,
}

#[derive(Default)]
struct CancelInner {
    flag: AtomicBool,
    notify: Notify,
    close: Mutex<Option<(u16, String)>>,
    children: Mutex<Vec<Weak<CancelInner>>>,
}

impl Cancel {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn child(&self) -> Self {
        let child = Self::new();
        let mut children = self.inner.children.lock().unwrap_or_else(|e| e.into_inner());
        children.retain(|w| w.strong_count() > 0);
        children.push(Arc::downgrade(&child.inner));
        drop(children);
        if self.is_cancelled() {
            let frame = self.close_frame();
            cancel_inner(&child.inner, frame.as_ref());
        }
        child
    }

    pub fn is_cancelled(&self) -> bool {
        self.inner.flag.load(Ordering::SeqCst)
    }

    pub fn cancel(&self) {
        cancel_inner(&self.inner, None);
    }

    /// Cancel, asking whoever owns the socket to close it with `code` (the first close asked for wins).
    pub fn cancel_with_close(&self, code: u16, reason: &str) {
        let frame = (code, reason.to_string());
        cancel_inner(&self.inner, Some(&frame));
    }

    pub fn close_frame(&self) -> Option<(u16, String)> {
        self.inner.close.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn cancelled(&self) -> impl Future<Output = ()> + Send + 'static {
        let inner = self.inner.clone();
        async move {
            loop {
                let notified = inner.notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if inner.flag.load(Ordering::SeqCst) {
                    return;
                }
                notified.await;
            }
        }
    }
}

fn cancel_inner(inner: &Arc<CancelInner>, close: Option<&(u16, String)>) {
    if let Some(frame) = close {
        let mut slot = inner.close.lock().unwrap_or_else(|e| e.into_inner());
        if slot.is_none() {
            *slot = Some(frame.clone());
        }
    }
    if inner.flag.swap(true, Ordering::SeqCst) {
        return;
    }
    inner.notify.notify_waiters();
    let children: Vec<_> = inner.children.lock().unwrap_or_else(|e| e.into_inner()).drain(..).collect();
    for c in children.iter().filter_map(Weak::upgrade) {
        cancel_inner(&c, close);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn parses_method_path_query_and_headers_case_insensitively() {
        let r = parse("GET /sessions/abc/attach?token=a%2Bb&after=7&flag HTTP/1.1\r\nHost: x\r\nsec-websocket-key: k==\r\n", b"rest".to_vec()).unwrap();
        assert_eq!(r.method, "GET");
        assert_eq!(r.path, "/sessions/abc/attach");
        assert_eq!(r.target, "/sessions/abc/attach?token=a%2Bb&after=7&flag");
        assert_eq!(r.query["token"], "a+b");
        assert_eq!(r.query["after"], "7");
        assert_eq!(r.query["flag"], "");
        assert_eq!(r.header("SEC-WEBSOCKET-KEY"), "k==");
        assert!(r.is_websocket_upgrade());
        assert_eq!(r.header("Missing"), "");
        assert_eq!(r.leftover, b"rest");
        assert!(parse("GARBAGE", Vec::new()).is_none());
    }

    #[test]
    fn the_path_stays_raw_and_plus_is_not_a_space() {
        let r = parse("GET /mobile/..%2Fdeck.html?q=a+b HTTP/1.1", Vec::new()).unwrap();
        assert_eq!(r.path, "/mobile/..%2Fdeck.html");
        assert_eq!(r.query["q"], "a+b");
        assert_eq!(unescape("%zz%4"), "%zz%4");
        assert_eq!(escape("a b/c+d~"), "a%20b%2Fc%2Bd~");
    }

    #[test]
    fn accept_key_matches_rfc_6455() {
        assert_eq!(accept_key("dGhlIHNhbXBsZSBub25jZQ=="), "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=");
    }

    #[test]
    fn utc_text_matches_system_text_json() {
        let whole = Utc.with_ymd_and_hms(2026, 12, 18, 9, 0, 0).unwrap();
        assert_eq!(utc_text(whole), "2026-12-18T09:00:00Z");
        let frac = whole + chrono::Duration::nanoseconds(123_456_700);
        assert_eq!(utc_text(frac), "2026-12-18T09:00:00.1234567Z");
        let half = whole + chrono::Duration::milliseconds(500);
        assert_eq!(utc_text(half), "2026-12-18T09:00:00.5Z");
    }

    #[test]
    fn fixed_time_eq_never_matches_empty() {
        assert!(fixed_time_eq(b"abc", b"abc"));
        assert!(!fixed_time_eq(b"abc", b"abd"));
        assert!(!fixed_time_eq(b"", b""));
        assert!(!fixed_time_eq(b"ab", b"abc"));
    }

    #[tokio::test]
    async fn read_body_takes_the_leftover_then_the_stream_caps_and_rejects_premature_eof() {
        let r = parse("POST / HTTP/1.1\r\nContent-Length: 10", b"abc".to_vec()).unwrap();
        let mut rest: &[u8] = b"defghijklmnop";
        assert_eq!(read_body(&mut rest, &r, 1024).await, b"abcdefghij");
        let mut rest: &[u8] = b"defghijklmnop";
        assert_eq!(read_body(&mut rest, &r, 5).await, b"abcde");
        let short = parse("POST / HTTP/1.1\r\nContent-Length: 10", Vec::new()).unwrap();
        let mut rest: &[u8] = b"xy";
        assert!(read_body_timeout(&mut rest, &short, 1024, BODY_TIMEOUT, &Cancel::new()).await.is_none());
    }

    #[tokio::test]
    async fn read_request_splits_head_and_leftover() {
        let mut input: &[u8] = b"GET /health HTTP/1.1\r\nHost: h\r\n\r\nBODY";
        let r = read_request(&mut input).await.unwrap();
        assert_eq!(r.path, "/health");
        assert_eq!(r.leftover, b"BODY");
        let mut eof: &[u8] = b"GET / HTTP/1.1\r\n";
        assert!(read_request(&mut eof).await.is_none());
    }

    #[tokio::test]
    async fn a_child_is_cancelled_with_its_parent_and_keeps_its_close_frame() {
        let parent = Cancel::new();
        let child = parent.child();
        let waiting = tokio::spawn(child.cancelled());
        assert!(!child.is_cancelled());
        child.cancel_with_close(4401, "revoked");
        child.cancel_with_close(1001, "later");
        waiting.await.unwrap();
        assert_eq!(child.close_frame(), Some((4401, "revoked".to_string())));
        assert!(!parent.is_cancelled());

        let other = parent.child();
        parent.cancel();
        assert!(other.is_cancelled());
        assert!(parent.child().is_cancelled());
        tokio::time::timeout(std::time::Duration::from_secs(1), other.cancelled()).await.unwrap();
    }

    #[tokio::test]
    async fn read_head_and_body_enforce_timeout_cancel_and_incremental_allocation() {
        let (mut server, _client) = tokio::io::duplex(64);
        assert!(read_head_timeout(&mut server, Duration::from_millis(40), &Cancel::new()).await.is_none());

        let (mut server2, _client2) = tokio::io::duplex(64);
        let cancel = Cancel::new();
        let c = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            c.cancel();
        });
        assert!(read_head_timeout(&mut server2, Duration::from_secs(5), &cancel).await.is_none());

        // A stalled 30 MiB Content-Length header times out without allocating 30 MiB upfront.
        let r = parse("POST /share HTTP/1.1\r\nContent-Length: 31457280", Vec::new()).unwrap();
        let (mut server3, _client3) = tokio::io::duplex(64);
        assert!(read_body_timeout(&mut server3, &r, 30 * 1024 * 1024, Duration::from_millis(40), &Cancel::new()).await.is_none());
    }
}
