//! `WS /desktop/events`: the daemon's state changes, pushed onto an `async_channel` with reconnects.

use std::path::PathBuf;
use std::time::Duration;

use futures_util::StreamExt;
use sd_protocol::{IncomingDesktopEvent, parse_desktop_event};
use tokio::runtime::Handle;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message;

use crate::discover::{DaemonEndpoint, read_gateway_record};
use crate::rest::build_url;

pub const EVENTS_MIN_BACKOFF: Duration = Duration::from_millis(500);
pub const EVENTS_MAX_BACKOFF: Duration = Duration::from_secs(10);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, PartialEq)]
pub enum DaemonStreamEvent {
    Connected,
    /// Said once when a connection ends or the first attempt fails, not again for each retry that fails.
    Disconnected(String),
    Event(Box<IncomingDesktopEvent>),
}

/// Where each connection attempt finds the daemon.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EndpointSource {
    Fixed(DaemonEndpoint),
    /// Re-read `gateway.json` before every attempt, so a daemon replaced by an update (new port and token) is
    /// followed.
    DataDir(PathBuf),
}

impl EndpointSource {
    fn endpoint(&self) -> Option<DaemonEndpoint> {
        match self {
            EndpointSource::Fixed(endpoint) => Some(endpoint.clone()),
            EndpointSource::DataDir(dir) => read_gateway_record(dir).ok().flatten().as_ref().and_then(DaemonEndpoint::from_record),
        }
    }
}

/// The running subscription. Dropping it cancels the task.
#[derive(Debug)]
pub struct DaemonEventStream {
    stop: watch::Sender<bool>,
    task: JoinHandle<()>,
}

impl DaemonEventStream {
    pub fn start(handle: &Handle, source: EndpointSource, events: async_channel::Sender<DaemonStreamEvent>) -> Self {
        let (stop, stop_rx) = watch::channel(false);
        let task = handle.spawn(run(source, events, stop_rx));
        Self { stop, task }
    }

    /// Ends the subscription, closing the socket politely if one is open.
    pub fn stop(&self) {
        self.stop.send_replace(true);
    }

    pub fn is_finished(&self) -> bool {
        self.task.is_finished()
    }
}

impl Drop for DaemonEventStream {
    fn drop(&mut self) {
        self.stop.send_replace(true);
        self.task.abort();
    }
}

enum End {
    Stopped,
    ReceiverGone,
    Dropped { connected: bool, reason: String },
}

async fn stopped(stop: &mut watch::Receiver<bool>) {
    let _ = stop.wait_for(|s| *s).await;
}

/// Sends unless stopped first, so `stop()` is not held up by a full bounded channel.
async fn emit(events: &async_channel::Sender<DaemonStreamEvent>, event: DaemonStreamEvent, stop: &mut watch::Receiver<bool>) -> Result<(), End> {
    tokio::select! {
        biased;
        _ = stopped(stop) => Err(End::Stopped),
        sent = events.send(event) => sent.map_err(|_| End::ReceiverGone),
    }
}

async fn run(source: EndpointSource, events: async_channel::Sender<DaemonStreamEvent>, mut stop: watch::Receiver<bool>) {
    let mut backoff = EVENTS_MIN_BACKOFF;
    let mut reported_down = false;
    loop {
        let end = match source.endpoint() {
            Some(endpoint) => session(&endpoint, &events, &mut stop).await,
            None => End::Dropped { connected: false, reason: "gateway.json names no daemon".into() },
        };
        match end {
            End::Stopped | End::ReceiverGone => return,
            End::Dropped { connected, reason } => {
                if connected {
                    backoff = EVENTS_MIN_BACKOFF;
                    reported_down = false;
                }
                if !reported_down {
                    if emit(&events, DaemonStreamEvent::Disconnected(reason), &mut stop).await.is_err() {
                        return;
                    }
                    reported_down = true;
                }
            }
        }
        tokio::select! {
            biased;
            _ = stopped(&mut stop) => return,
            _ = tokio::time::sleep(backoff) => {}
        }
        backoff = (backoff * 2).min(EVENTS_MAX_BACKOFF);
    }
}

async fn session(endpoint: &DaemonEndpoint, events: &async_channel::Sender<DaemonStreamEvent>, stop: &mut watch::Receiver<bool>) -> End {
    // No Origin header: the daemon refuses any upgrade that carries one, as a browser page would.
    let url = build_url(&format!("ws://127.0.0.1:{}", endpoint.port), &["desktop", "events"], &[("adminToken", &endpoint.admin_token)]);
    let mut ws = tokio::select! {
        biased;
        _ = stopped(stop) => return End::Stopped,
        attempt = tokio::time::timeout(CONNECT_TIMEOUT, connect_async(url)) => match attempt {
            Ok(Ok((ws, _))) => ws,
            Ok(Err(e)) => return End::Dropped { connected: false, reason: e.to_string() },
            Err(_) => return End::Dropped { connected: false, reason: "timed out connecting".into() },
        },
    };
    if let Err(end) = emit(events, DaemonStreamEvent::Connected, stop).await {
        return end;
    }
    loop {
        tokio::select! {
            biased;
            _ = stopped(stop) => {
                let _ = ws.close(None).await;
                return End::Stopped;
            }
            message = ws.next() => match message {
                Some(Ok(Message::Text(text))) => {
                    // A frame that does not parse is dropped: the daemon resends the same frames on every
                    // connect, so reconnecting over one would loop.
                    if let Ok(event) = parse_desktop_event(text.as_str())
                        && let Err(end) = emit(events, DaemonStreamEvent::Event(Box::new(event)), stop).await
                    {
                        if matches!(end, End::Stopped) {
                            let _ = ws.close(None).await;
                        }
                        return end;
                    }
                }
                Some(Ok(Message::Close(frame))) => {
                    let reason = frame.map(|f| f.reason.to_string()).filter(|r| !r.is_empty()).unwrap_or_else(|| "closed by daemon".into());
                    return End::Dropped { connected: true, reason };
                }
                Some(Ok(_)) => {}
                Some(Err(e)) => return End::Dropped { connected: true, reason: e.to_string() },
                None => return End::Dropped { connected: true, reason: "connection closed".into() },
            },
        }
    }
}
