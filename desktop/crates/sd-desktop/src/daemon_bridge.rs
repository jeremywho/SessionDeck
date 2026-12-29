//! The live link to the daemon and to every host: one small Tokio runtime, the daemon's REST routes and event
//! stream feeding [`DaemonInbound`], and the hosts' attach sockets handed to the panes.

use std::future::Future;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError, RwLock};
use std::time::Duration;

use sd_client::{
    ClientError, DaemonClient, DaemonEndpoint, DaemonEventStream, DaemonStreamEvent, EndpointSource, HostEvent, HostPool,
    HostSender, ensure_daemon, read_gateway_record,
};
use sd_protocol::{
    HibernatedTranscript, IncomingDesktopEvent, McpMutateRequest, McpSnapshot, SwarmBoardSnapshot, SwarmMemberTranscript,
};
use tokio::runtime::{Handle, Runtime};

use crate::app::{DaemonConnector, DaemonLink};
use crate::state::{DaemonInbound, DaemonRequest};

pub const RUNTIME_THREADS: usize = 2;
pub const RUNTIME_NAME: &str = "sd-desktop-runtime";
const FIND_MIN_BACKOFF: Duration = Duration::from_millis(500);
const FIND_MAX_BACKOFF: Duration = Duration::from_secs(10);
/// How long the event stream may stay down before the daemon is looked for, and started, again.
const LOOK_AGAIN_AFTER: Duration = Duration::from_secs(8);
const STALE_CHECK_EVERY: Duration = Duration::from_secs(15);

static RUNTIME: OnceLock<Runtime> = OnceLock::new();

/// The process's one runtime for daemon and host I/O, kept for the life of the process.
pub fn runtime_handle() -> std::io::Result<Handle> {
    if let Some(runtime) = RUNTIME.get() {
        return Ok(runtime.handle().clone());
    }
    let runtime =
        tokio::runtime::Builder::new_multi_thread().worker_threads(RUNTIME_THREADS).thread_name(RUNTIME_NAME).enable_all().build()?;
    Ok(RUNTIME.get_or_init(|| runtime).handle().clone())
}

/// Launches the desktop against the live daemon, starting one when none answers.
pub fn run_live() {
    crate::panic_log::install();
    let handle = match runtime_handle() {
        Ok(handle) => handle,
        Err(e) => {
            eprintln!("Session Deck: could not start the I/O runtime: {e}");
            crate::app::run_with_daemon(None);
            return;
        }
    };
    let bridge = LiveBridgeHandle::new(handle);
    let data_dir = crate::platform::resolve_data_dir();
    let connector: DaemonConnector = {
        let bridge = bridge.clone();
        Box::new(move |link| connect(link, bridge, data_dir))
    };
    crate::app::run_with(Some(connector), Some(bridge));
}

/// A reply from the daemon about one host, so a pane that has moved on can tell it is not for it.
#[derive(Debug)]
pub struct Tagged<T> {
    pub host_id: String,
    pub result: Result<T, ClientError>,
}

/// What the panes share with the bridge: the runtime, the daemon client of the moment, and the host sockets.
#[derive(Clone)]
pub struct LiveBridgeHandle {
    handle: Handle,
    client: Arc<RwLock<Option<DaemonClient>>>,
    hosts: Arc<Mutex<HostPool>>,
}

impl LiveBridgeHandle {
    pub fn new(handle: Handle) -> Self {
        let hosts = Arc::new(Mutex::new(HostPool::new(handle.clone())));
        Self { handle, client: Arc::new(RwLock::new(None)), hosts }
    }

    pub fn handle(&self) -> &Handle {
        &self.handle
    }

    pub fn client(&self) -> Option<DaemonClient> {
        self.client.read().unwrap_or_else(PoisonError::into_inner).clone()
    }

    pub fn set_client(&self, client: Option<DaemonClient>) {
        *self.client.write().unwrap_or_else(PoisonError::into_inner) = client;
    }

    pub fn endpoint(&self) -> Option<DaemonEndpoint> {
        self.client().map(|c| c.endpoint().clone())
    }

    pub fn attach(&self, host_id: &str, port: u16, token: &str, events: async_channel::Sender<HostEvent>) -> HostSender {
        self.hosts.lock().unwrap_or_else(PoisonError::into_inner).attach(host_id, port, token, events)
    }

    pub fn detach(&self, host_id: &str) -> bool {
        self.hosts.lock().unwrap_or_else(PoisonError::into_inner).detach(host_id)
    }

    pub fn is_attached(&self, host_id: &str) -> bool {
        self.hosts.lock().unwrap_or_else(PoisonError::into_inner).contains(host_id)
    }

    pub fn swarm_board(&self, host_id: String, etag: Option<String>) -> impl Future<Output = Tagged<SwarmBoardSnapshot>> + Send + 'static {
        self.call(host_id, move |client, host| async move { client.swarm_board(&host, etag.as_deref()).await })
    }

    pub fn swarm_member(
        &self,
        host_id: String,
        conversation: String,
        etag: Option<String>,
    ) -> impl Future<Output = Tagged<SwarmMemberTranscript>> + Send + 'static {
        self.call(host_id, move |client, host| async move { client.swarm_member(&host, &conversation, etag.as_deref()).await })
    }

    pub fn mcp_snapshot(&self, host_id: String, probe: bool) -> impl Future<Output = Tagged<McpSnapshot>> + Send + 'static {
        self.call(host_id, move |client, host| async move { client.mcp_snapshot(&host, probe).await })
    }

    pub fn mcp_mutate(
        &self,
        host_id: String,
        request: McpMutateRequest,
        probe: bool,
    ) -> impl Future<Output = Tagged<McpSnapshot>> + Send + 'static {
        self.call(host_id, move |client, host| async move { client.mcp_mutate(&host, &request, probe).await })
    }

    pub fn hibernated_transcript(&self, host_id: String) -> impl Future<Output = Tagged<HibernatedTranscript>> + Send + 'static {
        self.call(host_id, move |client, host| async move { client.hibernated_transcript(&host).await })
    }

    /// Runs a daemon call on the runtime; the returned future can be awaited from any executor.
    fn call<T, F, Fut>(&self, host_id: String, f: F) -> impl Future<Output = Tagged<T>> + Send + 'static
    where
        T: Send + 'static,
        F: FnOnce(DaemonClient, String) -> Fut + Send + 'static,
        Fut: Future<Output = Result<T, ClientError>> + Send + 'static,
    {
        let client = self.client();
        let host = host_id.clone();
        let join = self.handle.spawn(async move {
            match client {
                Some(client) => f(client, host).await,
                None => Err(not_connected()),
            }
        });
        async move {
            let result = join.await.unwrap_or_else(|e| Err(ClientError::DaemonUnavailable(e.to_string())));
            Tagged { host_id, result }
        }
    }
}

fn not_connected() -> ClientError {
    ClientError::DaemonUnavailable("not connected to the Session Deck service".into())
}

/// Wires a [`DaemonLink`] to the daemon for `data_dir`, starting the daemon when none answers.
pub fn connect(link: DaemonLink, bridge: LiveBridgeHandle, data_dir: PathBuf) {
    let dir = data_dir.clone();
    connect_with(link, bridge, data_dir, move || {
        let dir = dir.clone();
        async move { ensure_daemon(&dir, None).await }
    });
}

/// [`connect`] with the way to find (or start) the daemon given, so it can be tested without starting one.
pub fn connect_with<F, Fut>(link: DaemonLink, bridge: LiveBridgeHandle, data_dir: PathBuf, find: F)
where
    F: Fn() -> Fut + Send + Sync + 'static,
    Fut: Future<Output = sd_client::Result<DaemonEndpoint>> + Send + 'static,
{
    let DaemonLink { requests, inbound, daemon_pid } = link;
    let handle = bridge.handle().clone();
    handle.spawn(pump_requests(requests, inbound.clone(), bridge.clone()));
    handle.spawn(supervise(inbound, daemon_pid, bridge, data_dir, find));
}

struct Supervisor<F> {
    inbound: async_channel::Sender<DaemonInbound>,
    daemon_pid: Arc<AtomicU32>,
    bridge: LiveBridgeHandle,
    find: F,
}

impl<F, Fut> Supervisor<F>
where
    F: Fn() -> Fut,
    Fut: Future<Output = sd_client::Result<DaemonEndpoint>>,
{
    async fn send(&self, message: DaemonInbound) -> bool {
        self.inbound.send(message).await.is_ok()
    }

    /// Makes `endpoint` the daemon of the moment: its pid for `AllowSetForegroundWindow`, and a client for it.
    fn adopt(&self, endpoint: DaemonEndpoint) -> bool {
        if self.bridge.endpoint().as_ref() == Some(&endpoint) {
            return true;
        }
        let pid = endpoint.pid;
        match DaemonClient::new(endpoint) {
            Ok(client) => {
                self.daemon_pid.store(pid, Ordering::Relaxed);
                self.bridge.set_client(Some(client));
                true
            }
            Err(_) => false,
        }
    }

    /// Looks until a daemon answers, saying the first failure once. `false` when the app has gone.
    async fn find_daemon(&self) -> bool {
        let mut backoff = FIND_MIN_BACKOFF;
        let mut said = false;
        loop {
            match (self.find)().await {
                Ok(endpoint) => {
                    if self.adopt(endpoint) {
                        return true;
                    }
                }
                Err(e) => {
                    if !said && !self.send(DaemonInbound::Failed { request: "Connect".into(), error: e.to_string() }).await {
                        return false;
                    }
                    said = true;
                }
            }
            if self.inbound.is_closed() {
                return false;
            }
            tokio::time::sleep(backoff).await;
            backoff = (backoff * 2).min(FIND_MAX_BACKOFF);
        }
    }

    /// `Connected(true)` and the full state, or the reason it could not be read. `Some(loaded)`, or `None` when
    /// the app has gone.
    async fn hydrate(&self) -> Option<bool> {
        let Some(client) = self.bridge.client() else { return Some(false) };
        match client.snapshot().await {
            Ok(snapshot) => (self.send(DaemonInbound::Connected(true)).await
                && self.send(DaemonInbound::Snapshot(Box::new(snapshot))).await)
                .then_some(true),
            Err(e) => self.send(DaemonInbound::Failed { request: "Load sessions".into(), error: e.to_string() }).await.then_some(false),
        }
    }
}

/// What the event stream's `Connected` calls for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnConnect {
    /// The snapshot read just before the stream started is current.
    SayConnected,
    /// Read the full state again: after a reconnect, or while no snapshot has been read at all.
    Hydrate,
}

pub fn on_connect(first_connect: bool, hydrated: bool) -> OnConnect {
    if first_connect && hydrated { OnConnect::SayConnected } else { OnConnect::Hydrate }
}

async fn supervise<F, Fut>(
    inbound: async_channel::Sender<DaemonInbound>,
    daemon_pid: Arc<AtomicU32>,
    bridge: LiveBridgeHandle,
    data_dir: PathBuf,
    find: F,
) where
    F: Fn() -> Fut,
    Fut: Future<Output = sd_client::Result<DaemonEndpoint>>,
{
    let sup = Supervisor { inbound, daemon_pid, bridge, find };
    if !sup.find_daemon().await {
        return;
    }
    let Some(mut hydrated) = sup.hydrate().await else { return };
    let (tx, rx) = async_channel::unbounded();
    let _stream = DaemonEventStream::start(&Handle::current(), EndpointSource::DataDir(data_dir.clone()), tx);
    let mut first_connect = true;
    let mut down = false;
    loop {
        let next = if down {
            match tokio::time::timeout(LOOK_AGAIN_AFTER, rx.recv()).await {
                Ok(next) => next,
                Err(_) => {
                    // Still down: the daemon may have exited for good, so find (or start) one; the stream follows
                    // whatever gateway.json then names.
                    if let Ok(endpoint) = (sup.find)().await {
                        sup.adopt(endpoint);
                    }
                    continue;
                }
            }
        } else {
            match tokio::time::timeout(STALE_CHECK_EVERY, rx.recv()).await {
                Ok(next) => next,
                Err(_) => {
                    if sd_client::discover::is_live_daemon_stale(&data_dir, None)
                        && let Ok(endpoint) = (sup.find)().await
                    {
                        sup.adopt(endpoint);
                    }
                    continue;
                }
            }
        };
        let Ok(event) = next else { return };
        let alive = match event {
            DaemonStreamEvent::Connected => {
                down = false;
                if let Some(endpoint) = read_gateway_record(&data_dir).ok().flatten().as_ref().and_then(DaemonEndpoint::from_record) {
                    sup.adopt(endpoint);
                }
                match on_connect(std::mem::take(&mut first_connect), hydrated) {
                    OnConnect::SayConnected => sup.send(DaemonInbound::Connected(true)).await,
                    OnConnect::Hydrate => match sup.hydrate().await {
                        Some(loaded) => {
                            hydrated |= loaded;
                            true
                        }
                        None => false,
                    },
                }
            }
            DaemonStreamEvent::Disconnected(_) => {
                first_connect = false;
                down = true;
                sup.send(DaemonInbound::Connected(false)).await
            }
            DaemonStreamEvent::Event(event) => match *event {
                IncomingDesktopEvent::Known(event) => sup.send(DaemonInbound::Event(Box::new(event))).await,
                IncomingDesktopEvent::Unknown { .. } => true,
            },
        };
        if !alive {
            return;
        }
    }
}

async fn pump_requests(requests: async_channel::Receiver<DaemonRequest>, inbound: async_channel::Sender<DaemonInbound>, bridge: LiveBridgeHandle) {
    while let Ok(request) = requests.recv().await {
        let label = request_label(&request);
        let quiet = is_quiet(&request);
        let Some(client) = bridge.client() else {
            if !quiet && inbound.send(unanswered(request, &not_connected())).await.is_err() {
                return;
            }
            continue;
        };
        if is_slow(&request) {
            let inbound = inbound.clone();
            tokio::spawn(async move {
                if let Some(message) = outcome(label, quiet, dispatch(&client, request).await) {
                    let _ = inbound.send(message).await;
                }
            });
        } else if let Some(message) = outcome(label, quiet, dispatch(&client, request).await)
            && inbound.send(message).await.is_err()
        {
            return;
        }
    }
}

fn failed(label: &str, error: &ClientError) -> DaemonInbound {
    DaemonInbound::Failed { request: label.to_string(), error: error.to_string() }
}

/// A request that never reached the daemon. A revoke says which device, so the app can put it back.
fn unanswered(request: DaemonRequest, error: &ClientError) -> DaemonInbound {
    match request {
        DaemonRequest::RevokeDevice(device_id) => DaemonInbound::Revoked { device_id, error: Some(error.to_string()) },
        DaemonRequest::WakeSession { host_id, .. } => DaemonInbound::WakeFailed { host_id, error: error.to_string() },
        other => failed(request_label(&other), error),
    }
}

/// A 404 means the device is already gone, which is what was asked for.
fn revoked(device_id: String, result: Result<(), ClientError>) -> DaemonInbound {
    let error = match result {
        Err(e) if e.status() != Some(404) => Some(e.to_string()),
        _ => None,
    };
    DaemonInbound::Revoked { device_id, error }
}

fn outcome(label: &str, quiet: bool, result: Result<Option<DaemonInbound>, ClientError>) -> Option<DaemonInbound> {
    match result {
        Ok(message) => message,
        Err(_) if quiet => None,
        Err(e) => Some(failed(label, &e)),
    }
}

/// The footer's name for a request that failed.
pub fn request_label(request: &DaemonRequest) -> &'static str {
    match request {
        DaemonRequest::StartSession(_) => "Start session",
        DaemonRequest::RestartSession { .. } => "Restart session",
        DaemonRequest::HibernateSession(_) => "Hibernate session",
        DaemonRequest::WakeSession { .. } => "Wake session",
        DaemonRequest::RenameHibernatedSession { .. } => "Rename session",
        DaemonRequest::HibernateIdle => "Hibernate idle sessions",
        DaemonRequest::EndSession(_) => "End session",
        DaemonRequest::RemoveSession(_) => "Remove session",
        DaemonRequest::Adopt(_) => "Open in deck",
        DaemonRequest::McpAuth(_) => "MCP sign-in",
        DaemonRequest::MarkRead(_) => "Mark read",
        DaemonRequest::MarkAllRead => "Mark all read",
        DaemonRequest::PutGroups(_) => "Save groups",
        DaemonRequest::PutLayout(_) => "Save layout",
        DaemonRequest::PatchSettings(_) => "Save settings",
        DaemonRequest::Visibility(_) => "Report visibility",
        DaemonRequest::RefreshPrs => "Refresh pull requests",
        DaemonRequest::TogglePrSection(_) => "Pull request section",
        DaemonRequest::TogglePrSeries(_) => "Pull request series",
        DaemonRequest::OpenLink(_) => "Open link",
        DaemonRequest::FocusExternal(_) => "Focus terminal",
        DaemonRequest::IssuePairCode => "Pairing code",
        DaemonRequest::ListDevices => "Paired devices",
        DaemonRequest::RevokeDevice(_) => "Revoke device",
        DaemonRequest::AllowFirewall(_) => "Firewall rule",
    }
}

/// Requests that can wait on a host starting, a restart or a UAC prompt run beside the others, which stay in
/// order (two layout saves must not land the wrong way round).
pub fn is_slow(request: &DaemonRequest) -> bool {
    matches!(
        request,
        DaemonRequest::StartSession(_)
            | DaemonRequest::RestartSession { .. }
            | DaemonRequest::HibernateSession(_)
            | DaemonRequest::WakeSession { .. }
            | DaemonRequest::HibernateIdle
            | DaemonRequest::Adopt(_)
            | DaemonRequest::McpAuth(_)
            | DaemonRequest::AllowFirewall(_)
            | DaemonRequest::FocusExternal(_)
            | DaemonRequest::OpenLink(_)
            | DaemonRequest::IssuePairCode
    )
}

/// Background reports whose failure is not the person's business. A device list that cannot be read leaves the one
/// the snapshot and the event stream keep.
pub fn is_quiet(request: &DaemonRequest) -> bool {
    matches!(request, DaemonRequest::Visibility(_) | DaemonRequest::ListDevices)
}

/// One request against the daemon, and what the app should hear back.
pub async fn dispatch(client: &DaemonClient, request: DaemonRequest) -> Result<Option<DaemonInbound>, ClientError> {
    use DaemonInbound as In;
    use DaemonRequest as R;
    Ok(match request {
        R::StartSession(req) => Some(In::Launched(client.start_session(&req).await?)),
        R::RestartSession { host_id, .. } => Some(In::Restarted(client.restart_session(&host_id).await?)),
        R::HibernateSession(host_id) => client.hibernate_session(&host_id).await.map(|()| None)?,
        R::WakeSession { host_id, prompt } => match client.wake_session(&host_id, &prompt).await {
            Ok(result) => Some(In::Restarted(result)),
            Err(e) => Some(In::WakeFailed { host_id, error: e.to_string() }),
        },
        R::RenameHibernatedSession { host_id, name } => {
            client.rename_hibernated_session(&host_id, &name).await.map(|_| None)?
        }
        R::HibernateIdle => Some(In::HibernatedIdle(client.hibernate_idle().await?.count)),
        R::EndSession(host_id) => client.end_session(&host_id).await.map(|()| None)?,
        R::RemoveSession(host_id) => client.remove_session(&host_id).await.map(|()| None)?,
        R::Adopt(req) => Some(In::Launched(client.adopt(&req).await?)),
        R::McpAuth(req) => Some(In::Launched(client.spawn_mcp_auth(&req.host_id, &req.server).await?)),
        R::MarkRead(session_id) => client.mark_read(&session_id).await.map(|()| None)?,
        R::MarkAllRead => client.mark_all_read().await.map(|_| None)?,
        R::PutGroups(groups) => Some(In::Groups(client.update_groups(groups).await?)),
        R::PutLayout(layout) => client.update_layout(&layout).await.map(|()| None)?,
        R::PatchSettings(patch) => Some(In::Settings(Box::new(client.patch_settings(&patch).await?))),
        R::Visibility(req) => client.set_visibility(&req).await.map(|()| None)?,
        R::RefreshPrs => client.refresh_prs().await.map(|()| None)?,
        R::TogglePrSection(name) => Some(In::PrBoard(client.toggle_pr_section(&name).await?)),
        R::TogglePrSeries(key) => Some(In::PrBoard(client.toggle_pr_series(&key).await?)),
        R::OpenLink(uri) => {
            let result = client.open_link(&uri).await?;
            (!result.opened).then(|| In::Failed {
                request: "Open link".into(),
                error: if result.action.is_empty() { "the link was not opened".into() } else { format!("not opened ({})", result.action) },
            })
        }
        R::FocusExternal(session_id) => (!client.focus_external(&session_id).await?)
            .then(|| In::Failed { request: "Focus terminal".into(), error: "its terminal window was not found".into() }),
        R::IssuePairCode => Some(In::PairCode(client.issue_pair_code().await?)),
        R::ListDevices => Some(In::Devices(client.devices().await?)),
        R::RevokeDevice(device_id) => {
            let result = client.revoke_device(&device_id).await;
            Some(revoked(device_id, result))
        }
        R::AllowFirewall(port) => Some(In::Firewall(client.allow_firewall(port).await?)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use sd_protocol::{AdoptRequest, DesktopStartRequest, VisibilityRequest};
    use std::sync::atomic::AtomicUsize;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    const WAIT: Duration = Duration::from_secs(5);

    #[derive(Debug, Clone)]
    struct Seen {
        method: String,
        path: String,
        body: String,
    }

    type Answer = Arc<dyn Fn(&Seen) -> (u16, String) + Send + Sync>;

    /// A loopback HTTP/1.1 server answering one request per connection, as the daemon's `MiniHttp` does.
    async fn mock(answer: impl Fn(&Seen) -> (u16, String) + Send + Sync + 'static) -> (u16, Arc<Mutex<Vec<Seen>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        let answer: Answer = Arc::new(answer);
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let (answer, log) = (answer.clone(), log.clone());
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 4096];
                    let head_end = loop {
                        let n = stream.read(&mut chunk).await.unwrap_or(0);
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                        if let Some(at) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break at + 4;
                        }
                    };
                    let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
                    let length = head
                        .lines()
                        .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap_or(0)))
                        .unwrap_or(0);
                    while buf.len() < head_end + length {
                        let n = stream.read(&mut chunk).await.unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                    }
                    let mut first = head.lines().next().unwrap_or("").split(' ');
                    let seen = Seen {
                        method: first.next().unwrap_or("").to_string(),
                        path: first.next().unwrap_or("").split('?').next().unwrap_or("").to_string(),
                        body: String::from_utf8_lossy(&buf[head_end..]).to_string(),
                    };
                    let (status, body) = answer(&seen);
                    log.lock().unwrap().push(seen);
                    let reply = format!(
                        "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(reply.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        (port, seen)
    }

    fn endpoint(port: u16) -> DaemonEndpoint {
        DaemonEndpoint { port, admin_token: "tok".into(), pid: 4242 }
    }

    #[test]
    fn every_request_has_a_label_and_only_waiting_requests_run_beside_the_rest() {
        let all = [
            DaemonRequest::StartSession(DesktopStartRequest::default()),
            DaemonRequest::RestartSession { host_id: "h".into(), force: false },
            DaemonRequest::EndSession("h".into()),
            DaemonRequest::RemoveSession("h".into()),
            DaemonRequest::Adopt(AdoptRequest::default()),
            DaemonRequest::McpAuth(Default::default()),
            DaemonRequest::MarkRead("s".into()),
            DaemonRequest::MarkAllRead,
            DaemonRequest::PutGroups(vec![]),
            DaemonRequest::PutLayout(Default::default()),
            DaemonRequest::PatchSettings(Box::default()),
            DaemonRequest::Visibility(VisibilityRequest::default()),
            DaemonRequest::RefreshPrs,
            DaemonRequest::TogglePrSection("Live".into()),
            DaemonRequest::TogglePrSeries("k".into()),
            DaemonRequest::OpenLink("u".into()),
            DaemonRequest::FocusExternal("s".into()),
            DaemonRequest::IssuePairCode,
            DaemonRequest::ListDevices,
            DaemonRequest::RevokeDevice("d".into()),
            DaemonRequest::AllowFirewall(None),
        ];
        let labels: std::collections::HashSet<&str> = all.iter().map(request_label).collect();
        assert_eq!(labels.len(), all.len(), "labels tell requests apart");
        assert!(!is_slow(&DaemonRequest::PutLayout(Default::default())), "layout saves stay in order");
        assert!(!is_slow(&DaemonRequest::PutGroups(vec![])));
        assert!(is_slow(&DaemonRequest::AllowFirewall(None)), "a UAC prompt must not hold up the rest");
        assert!(is_slow(&DaemonRequest::RestartSession { host_id: "h".into(), force: true }));
        assert!(is_quiet(&DaemonRequest::Visibility(VisibilityRequest::default())));
        assert!(is_quiet(&DaemonRequest::ListDevices), "a refresh that fails keeps the list there is");
        assert!(!is_quiet(&DaemonRequest::EndSession("h".into())));
        assert!(!is_quiet(&DaemonRequest::RevokeDevice("d".into())));
    }

    #[test]
    fn devices_are_listed_and_a_revoke_always_says_which_device_and_how_it_went() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let (port, seen) = mock(|s| match (s.method.as_str(), s.path.as_str()) {
                ("GET", "/desktop/devices") => {
                    (200, r#"{"devices":[{"id":"d1","name":"iPhone","pairedAtUtc":"2026-12-01T00:00:00Z","lastSeenUtc":"2026-12-18T08:00:00Z"}]}"#.into())
                }
                ("DELETE", "/devices/d1") => (204, String::new()),
                ("DELETE", "/devices/gone") => (404, String::new()),
                ("DELETE", "/devices/d2") => (500, r#"{"error":"disk full"}"#.into()),
                _ => (418, String::new()),
            })
            .await;
            let client = DaemonClient::new(endpoint(port)).unwrap();

            match dispatch(&client, DaemonRequest::ListDevices).await.unwrap() {
                Some(DaemonInbound::Devices(devices)) => assert_eq!((devices[0].id.as_str(), devices[0].name.as_str()), ("d1", "iPhone")),
                other => panic!("devices: {other:?}"),
            }
            assert_eq!(
                dispatch(&client, DaemonRequest::RevokeDevice("d1".into())).await.unwrap(),
                Some(DaemonInbound::Revoked { device_id: "d1".into(), error: None })
            );
            assert_eq!(
                dispatch(&client, DaemonRequest::RevokeDevice("gone".into())).await.unwrap(),
                Some(DaemonInbound::Revoked { device_id: "gone".into(), error: None }),
                "a device already gone is what was asked for"
            );
            assert_eq!(
                dispatch(&client, DaemonRequest::RevokeDevice("d2".into())).await.unwrap(),
                Some(DaemonInbound::Revoked { device_id: "d2".into(), error: Some("daemon answered 500: disk full".into()) })
            );
            let paths: Vec<String> = seen.lock().unwrap().iter().map(|s| format!("{} {}", s.method, s.path)).collect();
            assert_eq!(paths, ["GET /desktop/devices", "DELETE /devices/d1", "DELETE /devices/gone", "DELETE /devices/d2"]);
        });

        assert_eq!(
            unanswered(DaemonRequest::RevokeDevice("d3".into()), &not_connected()),
            DaemonInbound::Revoked { device_id: "d3".into(), error: Some(not_connected().to_string()) },
            "with no daemon the device is still named, so it can be put back"
        );
        assert_eq!(
            unanswered(DaemonRequest::IssuePairCode, &not_connected()),
            DaemonInbound::Failed { request: "Pairing code".into(), error: not_connected().to_string() }
        );
    }

    #[test]
    fn a_snapshot_that_failed_is_read_again_on_the_next_connect() {
        assert_eq!(on_connect(true, true), OnConnect::SayConnected, "the snapshot read at start is current");
        assert_eq!(on_connect(true, false), OnConnect::Hydrate, "a bare Connected would clear the error with nothing loaded");
        assert_eq!(on_connect(false, true), OnConnect::Hydrate, "a reconnect reads everything again");
        assert_eq!(on_connect(false, false), OnConnect::Hydrate);
    }

    #[test]
    fn requests_map_to_their_routes_and_replies() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let (port, seen) = mock(|s| match (s.method.as_str(), s.path.as_str()) {
                ("POST", "/desktop/sessions") => (201, r#"{"hostId":"h7","port":4200,"token":"t","kind":"chat","provider":"Agy"}"#.into()),
                ("POST", "/desktop/sessions/adopt") => (201, r#"{"hostId":"h8","port":4201,"token":"t","kind":"terminal"}"#.into()),
                ("PUT", "/desktop/groups") => (200, r#"{"groups":[{"name":"Work"}]}"#.into()),
                ("PUT", "/desktop/layout") => (204, String::new()),
                ("POST", "/desktop/sessions/h1/restart") => (409, r#"{"error":"session is busy"}"#.into()),
                ("POST", "/desktop/focus-external") => (200, r#"{"focused":false}"#.into()),
                _ => (404, String::new()),
            })
            .await;
            let client = DaemonClient::new(endpoint(port)).unwrap();

            let start = DesktopStartRequest { provider: "Agy".into(), chat: true, ..Default::default() };
            match dispatch(&client, DaemonRequest::StartSession(start)).await.unwrap() {
                Some(DaemonInbound::Launched(r)) => assert_eq!((r.host_id.as_str(), r.port), ("h7", 4200)),
                other => panic!("start: {other:?}"),
            }
            let adopt = AdoptRequest { session_id: "s9".into(), chat: true, pid: 77, ..Default::default() };
            assert!(matches!(dispatch(&client, DaemonRequest::Adopt(adopt)).await.unwrap(), Some(DaemonInbound::Launched(r)) if r.host_id == "h8"));
            match dispatch(&client, DaemonRequest::PutGroups(vec![])).await.unwrap() {
                Some(DaemonInbound::Groups(g)) => assert_eq!(g[0].name, "Work"),
                other => panic!("groups: {other:?}"),
            }
            assert_eq!(dispatch(&client, DaemonRequest::PutLayout(Default::default())).await.unwrap(), None);

            let refused = dispatch(&client, DaemonRequest::RestartSession { host_id: "h1".into(), force: false }).await.unwrap_err();
            assert_eq!(refused.status(), Some(409));
            assert_eq!(
                outcome("Restart session", false, Err(refused)),
                Some(DaemonInbound::Failed { request: "Restart session".into(), error: "daemon answered 409: session is busy".into() })
            );
            assert!(matches!(
                dispatch(&client, DaemonRequest::FocusExternal("s".into())).await.unwrap(),
                Some(DaemonInbound::Failed { request, .. }) if request == "Focus terminal"
            ));
            assert_eq!(outcome("Report visibility", true, Err(not_connected())), None, "quiet requests fail silently");

            let log = seen.lock().unwrap();
            let adopted = log.iter().find(|s| s.path == "/desktop/sessions/adopt").unwrap();
            let body: serde_json::Value = serde_json::from_str(&adopted.body).unwrap();
            assert_eq!((body["sessionId"].as_str(), body["chat"].as_bool(), body["pid"].as_i64()), (Some("s9"), Some(true), Some(77)));
        });
    }

    fn link() -> (DaemonLink, async_channel::Sender<DaemonRequest>, async_channel::Receiver<DaemonInbound>) {
        let (req_tx, req_rx) = async_channel::unbounded();
        let (in_tx, in_rx) = async_channel::unbounded();
        (DaemonLink { requests: req_rx, inbound: in_tx, daemon_pid: Arc::new(AtomicU32::new(0)) }, req_tx, in_rx)
    }

    async fn next(rx: &async_channel::Receiver<DaemonInbound>) -> DaemonInbound {
        tokio::time::timeout(WAIT, rx.recv()).await.expect("inbound in time").expect("inbound open")
    }

    #[test]
    fn the_bridge_retries_until_a_daemon_answers_then_hydrates_and_serves_requests() {
        let handle = runtime_handle().unwrap();
        let bridge = LiveBridgeHandle::new(handle.clone());
        handle.block_on(async {
            let (port, seen) = mock(|s| match (s.method.as_str(), s.path.as_str()) {
                ("GET", "/desktop/snapshot") => (200, r#"{"sessions":[{"hostId":"h1","sessionId":"s1","name":"alpha"}]}"#.into()),
                ("POST", "/desktop/read") => (204, String::new()),
                _ => (404, String::new()),
            })
            .await;
            let dir = tempfile::tempdir().unwrap();
            let (link, requests, inbound) = link();
            let pid = link.daemon_pid.clone();
            let tries = Arc::new(AtomicUsize::new(0));
            let counted = tries.clone();
            connect_with(link, bridge.clone(), dir.path().to_path_buf(), move || {
                let attempt = counted.fetch_add(1, Ordering::SeqCst);
                async move {
                    if attempt == 0 { Err(ClientError::DaemonUnavailable("not yet".into())) } else { Ok(endpoint(port)) }
                }
            });

            assert!(matches!(next(&inbound).await, DaemonInbound::Failed { request, error } if request == "Connect" && error.contains("not yet")));
            assert_eq!(next(&inbound).await, DaemonInbound::Connected(true));
            match next(&inbound).await {
                DaemonInbound::Snapshot(s) => assert_eq!(s.sessions[0].host_id, "h1"),
                other => panic!("expected the snapshot, got {other:?}"),
            }
            assert_eq!(pid.load(Ordering::Relaxed), 4242, "the daemon's pid is known before any focus request");
            assert_eq!(bridge.endpoint().map(|e| e.port), Some(port));
            assert_eq!(tries.load(Ordering::SeqCst), 2);

            requests.send(DaemonRequest::MarkRead("s1".into())).await.unwrap();
            requests.send(DaemonRequest::EndSession("gone".into())).await.unwrap();
            loop {
                match next(&inbound).await {
                    DaemonInbound::Failed { request, .. } if request == "End session" => break,
                    // The event stream finds no gateway.json in the test folder and says so.
                    DaemonInbound::Connected(false) => {}
                    other => panic!("expected the refused end, got {other:?}"),
                }
            }
            let paths: Vec<String> = seen.lock().unwrap().iter().map(|s| format!("{} {}", s.method, s.path)).collect();
            assert!(paths.contains(&"POST /desktop/read".to_string()), "{paths:?}");
        });
    }

    #[test]
    fn replies_about_a_host_are_tagged_with_it_and_say_when_there_is_no_daemon() {
        let handle = runtime_handle().unwrap();
        let bridge = LiveBridgeHandle::new(handle.clone());
        handle.block_on(async {
            let reply = bridge.swarm_board("h1".into(), None).await;
            assert_eq!(reply.host_id, "h1");
            assert!(matches!(reply.result, Err(ClientError::DaemonUnavailable(_))));

            let (port, _) = mock(|s| match s.path.as_str() {
                "/sessions/h2/swarm/member" => (404, String::new()),
                "/sessions/h2/mcp" => (200, r#"{"servers":[]}"#.into()),
                _ => (500, "boom".into()),
            })
            .await;
            bridge.set_client(Some(DaemonClient::new(endpoint(port)).unwrap()));
            let member = bridge.swarm_member("h2".into(), "c1".into(), None).await;
            assert_eq!((member.host_id.as_str(), member.result.unwrap_err().status()), ("h2", Some(404)));
            let mcp = bridge.mcp_snapshot("h2".into(), true).await;
            assert!(mcp.result.is_ok(), "{:?}", mcp.result);
        });
    }
}
