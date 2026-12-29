//! The daemon's loopback REST routes (`/desktop/*`, `/devices/*`, `/sessions/*/swarm`, `/sessions/*/mcp`).

use std::time::Duration;

use reqwest::{Method, StatusCode};
use sd_protocol::{
    AdoptRequest, Board, DeckLayout, DesktopSnapshot, DesktopStartRequest, DeviceInfo, DevicesEnvelope, ErrorResponse,
    FirewallRequest, FirewallResult, FocusExternalRequest, FocusExternalResponse, GroupsEnvelope, HibernateIdleResponse,
    HibernatedTranscript, HostLaunchResult, HostRestartResult, McpAuthRequest, McpMutateRequest, McpSnapshot, OpenLinkRequest,
    OpenLinkResult, PairCodeResponse, PrBoardResponse, ProfilesResult, ReadAllResponse, ReadRequest, SessionGroup, Settings,
    SettingsPatch, SwarmBoardSnapshot, SwarmMemberTranscript, ToggleSectionRequest, ToggleSeriesRequest, VisibilityRequest,
    WakeRequest,
};
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::discover::DaemonEndpoint;
use crate::error::{ClientError, Result};

pub const ADMIN_TOKEN_HEADER: &str = "X-Admin-Token";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);
/// Restart waits for the replacement host and for a scan to find it.
const RESTART_TIMEOUT: Duration = Duration::from_secs(90);
/// The firewall rule runs elevated, so the request waits on a UAC prompt.
const FIREWALL_TIMEOUT: Duration = Duration::from_secs(300);
/// A probe starts every configured MCP server to list its tools.
const MCP_PROBE_TIMEOUT: Duration = Duration::from_secs(120);
/// A gateway change restarts the phone listener and relay before the daemon answers.
const SETTINGS_TIMEOUT: Duration = Duration::from_secs(60);

/// A client for one daemon. Cheap to clone; clones share the connection pool.
#[derive(Debug, Clone)]
pub struct DaemonClient {
    http: reqwest::Client,
    endpoint: DaemonEndpoint,
}

impl DaemonClient {
    pub fn new(endpoint: DaemonEndpoint) -> Result<Self> {
        let http = reqwest::Client::builder().no_proxy().connect_timeout(CONNECT_TIMEOUT).timeout(DEFAULT_TIMEOUT).build()?;
        Ok(Self { http, endpoint })
    }

    pub fn endpoint(&self) -> &DaemonEndpoint {
        &self.endpoint
    }

    // ---------------- /desktop/* ----------------

    pub async fn snapshot(&self) -> Result<DesktopSnapshot> {
        self.json(Method::GET, &["desktop", "snapshot"], &[], NO_BODY, None).await
    }

    pub async fn start_session(&self, request: &DesktopStartRequest) -> Result<HostLaunchResult> {
        self.json(Method::POST, &["desktop", "sessions"], &[], Some(request), None).await
    }

    pub async fn restart_session(&self, host_id: &str) -> Result<HostRestartResult> {
        self.json(Method::POST, &["desktop", "sessions", host_id, "restart"], &[], NO_BODY, Some(RESTART_TIMEOUT)).await
    }

    pub async fn hibernate_session(&self, host_id: &str) -> Result<()> {
        self.send(Method::POST, &["desktop", "sessions", host_id, "hibernate"], &[], NO_BODY, Some(RESTART_TIMEOUT))
            .await
            .map(drop)
    }

    pub async fn wake_session(&self, host_id: &str, prompt: &str) -> Result<HostRestartResult> {
        let body = WakeRequest { prompt: prompt.to_owned() };
        self.json(Method::POST, &["desktop", "sessions", host_id, "wake"], &[], Some(&body), Some(RESTART_TIMEOUT)).await
    }

    pub async fn hibernate_idle(&self) -> Result<HibernateIdleResponse> {
        self.json(Method::POST, &["desktop", "sessions", "hibernate-idle"], &[], NO_BODY, Some(Duration::from_secs(180))).await
    }

    pub async fn rename_hibernated_session(&self, host_id: &str, name: &str) -> Result<String> {
        #[derive(serde::Serialize)]
        struct Body<'a> {
            name: &'a str,
        }
        #[derive(serde::Deserialize)]
        struct Resp {
            name: String,
        }
        let r: Resp = self.json(Method::POST, &["desktop", "sessions", host_id, "rename"], &[], Some(&Body { name }), None).await?;
        Ok(r.name)
    }

    pub async fn hibernated_transcript(&self, host_id: &str) -> Result<HibernatedTranscript> {
        self.json(Method::GET, &["desktop", "sessions", host_id, "transcript"], &[], NO_BODY, None).await
    }

    pub async fn end_session(&self, host_id: &str) -> Result<()> {
        self.empty(Method::POST, &["desktop", "sessions", host_id, "end"], &[], NO_BODY).await
    }

    pub async fn remove_session(&self, host_id: &str) -> Result<()> {
        self.empty(Method::DELETE, &["desktop", "sessions", host_id], &[], NO_BODY).await
    }

    pub async fn adopt_session(&self, session_id: &str, chat: bool) -> Result<HostLaunchResult> {
        self.adopt(&AdoptRequest { session_id: session_id.to_owned(), chat, ..Default::default() }).await
    }

    pub async fn adopt(&self, request: &AdoptRequest) -> Result<HostLaunchResult> {
        self.json(Method::POST, &["desktop", "sessions", "adopt"], &[], Some(request), None).await
    }

    pub async fn spawn_mcp_auth(&self, host_id: &str, server: &str) -> Result<HostLaunchResult> {
        let body = McpAuthRequest { host_id: host_id.to_owned(), server: server.to_owned() };
        self.json(Method::POST, &["desktop", "sessions", "mcp-auth"], &[], Some(&body), None).await
    }

    pub async fn mark_read(&self, session_id: &str) -> Result<()> {
        let body = ReadRequest { session_id: session_id.to_owned() };
        self.empty(Method::POST, &["desktop", "read"], &[], Some(&body)).await
    }

    pub async fn mark_all_read(&self) -> Result<ReadAllResponse> {
        self.json(Method::POST, &["desktop", "read-all"], &[], NO_BODY, None).await
    }

    pub async fn update_groups(&self, groups: Vec<SessionGroup>) -> Result<Vec<SessionGroup>> {
        let body = GroupsEnvelope { groups };
        let answer: GroupsEnvelope = self.json(Method::PUT, &["desktop", "groups"], &[], Some(&body), None).await?;
        Ok(answer.groups)
    }

    pub async fn update_layout(&self, layout: &DeckLayout) -> Result<()> {
        self.empty(Method::PUT, &["desktop", "layout"], &[], Some(layout)).await
    }

    pub async fn patch_settings(&self, patch: &SettingsPatch) -> Result<Settings> {
        self.json(Method::PATCH, &["desktop", "settings"], &[], Some(patch), Some(SETTINGS_TIMEOUT)).await
    }

    pub async fn set_visibility(&self, request: &VisibilityRequest) -> Result<()> {
        self.empty(Method::POST, &["desktop", "visibility"], &[], Some(request)).await
    }

    pub async fn refresh_prs(&self) -> Result<()> {
        self.empty(Method::POST, &["desktop", "prs", "refresh"], &[], NO_BODY).await
    }

    pub async fn toggle_pr_section(&self, name: &str) -> Result<Board> {
        let body = ToggleSectionRequest { name: name.to_owned() };
        let answer: PrBoardResponse = self.json(Method::POST, &["desktop", "prs", "toggle-section"], &[], Some(&body), None).await?;
        Ok(answer.board)
    }

    pub async fn toggle_pr_series(&self, key: &str) -> Result<Board> {
        let body = ToggleSeriesRequest { key: key.to_owned() };
        let answer: PrBoardResponse = self.json(Method::POST, &["desktop", "prs", "toggle-series"], &[], Some(&body), None).await?;
        Ok(answer.board)
    }

    pub async fn open_link(&self, uri: &str) -> Result<OpenLinkResult> {
        let body = OpenLinkRequest { uri: uri.to_owned() };
        self.json(Method::POST, &["desktop", "open-link"], &[], Some(&body), None).await
    }

    pub async fn focus_external(&self, session_id: &str) -> Result<bool> {
        let body = FocusExternalRequest { session_id: session_id.to_owned() };
        let answer: FocusExternalResponse = self.json(Method::POST, &["desktop", "focus-external"], &[], Some(&body), None).await?;
        Ok(answer.focused)
    }

    pub async fn list_profiles(&self) -> Result<ProfilesResult> {
        self.json(Method::GET, &["desktop", "profiles"], &[], NO_BODY, None).await
    }

    pub async fn issue_pair_code(&self) -> Result<PairCodeResponse> {
        self.json(Method::POST, &["desktop", "pair-code"], &[], NO_BODY, None).await
    }

    pub async fn devices(&self) -> Result<Vec<DeviceInfo>> {
        let answer: DevicesEnvelope = self.json(Method::GET, &["desktop", "devices"], &[], NO_BODY, None).await?;
        Ok(answer.devices)
    }

    pub async fn allow_firewall(&self, port: Option<u16>) -> Result<FirewallResult> {
        let body = FirewallRequest { port };
        self.json(Method::POST, &["desktop", "firewall"], &[], Some(&body), Some(FIREWALL_TIMEOUT)).await
    }

    // ---------------- shared session routes ----------------

    pub async fn revoke_device(&self, device_id: &str) -> Result<()> {
        self.empty(Method::DELETE, &["devices", device_id], &[], NO_BODY).await
    }

    pub async fn swarm_board(&self, host_id: &str, etag: Option<&str>) -> Result<SwarmBoardSnapshot> {
        let query: Vec<(&str, &str)> = etag.map(|e| ("etag", e)).into_iter().collect();
        self.json(Method::GET, &["sessions", host_id, "swarm"], &query, NO_BODY, None).await
    }

    pub async fn swarm_member(&self, host_id: &str, conversation: &str, etag: Option<&str>) -> Result<SwarmMemberTranscript> {
        let mut query = vec![("conversation", conversation)];
        query.extend(etag.map(|e| ("etag", e)));
        self.json(Method::GET, &["sessions", host_id, "swarm", "member"], &query, NO_BODY, None).await
    }

    pub async fn mcp_snapshot(&self, host_id: &str, probe: bool) -> Result<McpSnapshot> {
        let query = [("probe", if probe { "1" } else { "0" })];
        self.json(Method::GET, &["sessions", host_id, "mcp"], &query, NO_BODY, Some(mcp_timeout(probe))).await
    }

    pub async fn mcp_mutate(&self, host_id: &str, request: &McpMutateRequest, probe: bool) -> Result<McpSnapshot> {
        let query = [("probe", if probe { "1" } else { "0" })];
        self.json(Method::POST, &["sessions", host_id, "mcp"], &query, Some(request), Some(mcp_timeout(probe))).await
    }

    // ---------------- transport ----------------

    /// `http://127.0.0.1:<port>/<segments...>?<query>`, each segment and value percent-encoded.
    pub fn url(&self, segments: &[&str], query: &[(&str, &str)]) -> String {
        build_url(&self.endpoint.http_base(), segments, query)
    }

    async fn send<B: Serialize + ?Sized>(
        &self,
        method: Method,
        segments: &[&str],
        query: &[(&str, &str)],
        body: Option<&B>,
        timeout: Option<Duration>,
    ) -> Result<reqwest::Response> {
        let mut request = self.http.request(method, self.url(segments, query)).header(ADMIN_TOKEN_HEADER, &self.endpoint.admin_token);
        if let Some(body) = body {
            request = request.json(body);
        }
        if let Some(timeout) = timeout {
            request = request.timeout(timeout);
        }
        let response = request.send().await?;
        if response.status().is_success() {
            return Ok(response);
        }
        let status = response.status();
        let text = response.text().await.unwrap_or_default();
        Err(ClientError::Http { status: status.as_u16(), message: refusal_message(status, &text) })
    }

    async fn json<T: DeserializeOwned, B: Serialize + ?Sized>(
        &self,
        method: Method,
        segments: &[&str],
        query: &[(&str, &str)],
        body: Option<&B>,
        timeout: Option<Duration>,
    ) -> Result<T> {
        let response = self.send(method, segments, query, body, timeout).await?;
        let bytes = response.bytes().await?;
        Ok(serde_json::from_slice(&bytes)?)
    }

    async fn empty<B: Serialize + ?Sized>(&self, method: Method, segments: &[&str], query: &[(&str, &str)], body: Option<&B>) -> Result<()> {
        self.send(method, segments, query, body, None).await.map(drop)
    }
}

const NO_BODY: Option<&()> = None;

fn mcp_timeout(probe: bool) -> Duration {
    if probe { MCP_PROBE_TIMEOUT } else { DEFAULT_TIMEOUT }
}

/// The daemon's `{error}` when it sent one; bare refusals (401, 404, 405) carry no body.
fn refusal_message(status: StatusCode, body: &str) -> String {
    if let Ok(ErrorResponse { error }) = serde_json::from_str::<ErrorResponse>(body)
        && !error.is_empty()
    {
        return error;
    }
    let body = body.trim();
    if !body.is_empty() {
        return body.to_owned();
    }
    status.canonical_reason().unwrap_or("request failed").to_owned()
}

pub(crate) fn build_url(base: &str, segments: &[&str], query: &[(&str, &str)]) -> String {
    let mut url = base.trim_end_matches('/').to_owned();
    for segment in segments {
        url.push('/');
        url.push_str(&percent_encode(segment));
    }
    for (i, (key, value)) in query.iter().enumerate() {
        url.push(if i == 0 { '?' } else { '&' });
        url.push_str(&percent_encode(key));
        url.push('=');
        url.push_str(&percent_encode(value));
    }
    url
}

/// RFC 3986 percent-encoding of everything but unreserved characters. Not form encoding: the daemon decodes
/// with `Uri.UnescapeDataString`, which leaves `+` as a plus.
pub(crate) fn percent_encode(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls_are_percent_encoded_not_form_encoded() {
        assert_eq!(
            build_url("http://127.0.0.1:5", &["sessions", "a1", "swarm", "member"], &[("conversation", "a b+c"), ("etag", "12:p")]),
            "http://127.0.0.1:5/sessions/a1/swarm/member?conversation=a%20b%2Bc&etag=12%3Ap"
        );
        assert_eq!(build_url("http://h/", &["desktop", "snapshot"], &[]), "http://h/desktop/snapshot");
    }

    #[test]
    fn refusal_message_prefers_error_then_body_then_reason() {
        assert_eq!(refusal_message(StatusCode::BAD_REQUEST, r#"{"error":"provider is required"}"#), "provider is required");
        assert_eq!(refusal_message(StatusCode::BAD_REQUEST, r#"{"error":""}"#), r#"{"error":""}"#);
        assert_eq!(refusal_message(StatusCode::INTERNAL_SERVER_ERROR, "boom"), "boom");
        assert_eq!(refusal_message(StatusCode::NOT_FOUND, ""), "Not Found");
    }
}
