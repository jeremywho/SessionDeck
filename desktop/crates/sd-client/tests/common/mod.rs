#![allow(dead_code)]

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};

pub const WAIT: Duration = Duration::from_secs(5);

/// One request the mock HTTP server read. Header names are lowercase.
#[derive(Debug, Clone)]
pub struct Recorded {
    pub method: String,
    pub target: String,
    pub headers: HashMap<String, String>,
    pub body: String,
}

impl Recorded {
    pub fn path(&self) -> &str {
        self.target.split('?').next().unwrap_or("")
    }

    pub fn query(&self) -> &str {
        self.target.split_once('?').map_or("", |(_, q)| q)
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(&name.to_ascii_lowercase()).map(String::as_str)
    }

    pub fn json(&self) -> serde_json::Value {
        serde_json::from_str(&self.body).unwrap_or(serde_json::Value::Null)
    }
}

pub type Handler = Arc<dyn Fn(&Recorded) -> (u16, Option<String>) + Send + Sync>;

/// A loopback HTTP/1.1 server that answers like `MiniHttp`: one request per connection, `Connection: close`.
pub struct MockHttp {
    pub port: u16,
    pub requests: Arc<Mutex<Vec<Recorded>>>,
}

impl MockHttp {
    pub async fn start(handler: impl Fn(&Recorded) -> (u16, Option<String>) + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let handler: Handler = Arc::new(handler);
        let log = requests.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let handler = handler.clone();
                let log = log.clone();
                tokio::spawn(async move {
                    let _ = serve(stream, handler, log).await;
                });
            }
        });
        Self { port, requests }
    }

    pub fn taken(&self) -> Vec<Recorded> {
        std::mem::take(&mut *self.requests.lock().unwrap())
    }

    pub fn last(&self) -> Recorded {
        self.requests.lock().unwrap().last().cloned().expect("no request recorded")
    }
}

async fn serve(mut stream: TcpStream, handler: Handler, log: Arc<Mutex<Vec<Recorded>>>) -> std::io::Result<()> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let head_end = loop {
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            return Ok(());
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(at) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break at;
        }
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
    let mut lines = head.split("\r\n");
    let mut first = lines.next().unwrap_or("").split(' ');
    let method = first.next().unwrap_or("").to_owned();
    let target = first.next().unwrap_or("").to_owned();
    let headers: HashMap<String, String> = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_owned()))
        .collect();
    let length: usize = headers.get("content-length").and_then(|v| v.parse().ok()).unwrap_or(0);
    let mut body = buf[head_end + 4..].to_vec();
    while body.len() < length {
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..n]);
    }
    let recorded = Recorded { method, target, headers, body: String::from_utf8_lossy(&body).into_owned() };
    let (status, json) = handler(&recorded);
    log.lock().unwrap().push(recorded);
    let reason = match status {
        200 => "OK",
        201 => "Created",
        202 => "Accepted",
        204 => "No Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        409 => "Conflict",
        _ => "Error",
    };
    let response = match json {
        Some(json) => format!(
            "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{json}",
            json.len()
        ),
        None => format!("HTTP/1.1 {status} {reason}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"),
    };
    stream.write_all(response.as_bytes()).await?;
    stream.shutdown().await
}

/// One WebSocket upgrade the mock server accepted, with what the client sent in its handshake.
pub struct Accepted {
    pub uri: String,
    pub origin: Option<String>,
    pub ws: WebSocketStream<TcpStream>,
}

impl Accepted {
    pub fn query(&self) -> HashMap<String, String> {
        self.uri
            .split_once('?')
            .map_or("", |(_, q)| q)
            .split('&')
            .filter_map(|p| p.split_once('='))
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
            .collect()
    }
}

/// A loopback WebSocket server handing each accepted socket to the test. With `refuse`, every upgrade is answered
/// `403`, as a host answers a wrong token.
pub async fn ws_server(refuse: bool) -> (u16, mpsc::UnboundedReceiver<Accepted>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let tx = tx.clone();
            tokio::spawn(async move {
                let mut seen: Option<(String, Option<String>)> = None;
                let callback = |req: &Request, resp: Response| -> Result<Response, ErrorResponse> {
                    let origin = req.headers().get("origin").map(|v| v.to_str().unwrap_or("").to_owned());
                    seen = Some((req.uri().to_string(), origin));
                    if refuse {
                        let mut refusal = ErrorResponse::new(None);
                        *refusal.status_mut() = tokio_tungstenite::tungstenite::http::StatusCode::FORBIDDEN;
                        Err(refusal)
                    } else {
                        Ok(resp)
                    }
                };
                let accepted = tokio_tungstenite::accept_hdr_async(stream, callback).await;
                if let Ok(ws) = accepted
                    && let Some((uri, origin)) = seen
                {
                    let _ = tx.send(Accepted { uri, origin, ws });
                }
            });
        }
    });
    (port, rx)
}

pub async fn next_accept(rx: &mut mpsc::UnboundedReceiver<Accepted>) -> Accepted {
    tokio::time::timeout(WAIT, rx.recv()).await.expect("no connection within the wait").expect("server gone")
}

/// No connection arrives for `quiet`: the client is not reconnecting.
pub async fn assert_no_accept(rx: &mut mpsc::UnboundedReceiver<Accepted>, quiet: Duration) {
    if let Ok(Some(a)) = tokio::time::timeout(quiet, rx.recv()).await {
        panic!("unexpected reconnect to {}", a.uri);
    }
}

pub async fn recv<T>(rx: &async_channel::Receiver<T>) -> T {
    tokio::time::timeout(WAIT, rx.recv()).await.expect("no event within the wait").expect("channel closed")
}
