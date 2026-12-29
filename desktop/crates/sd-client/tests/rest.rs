mod common;

use std::collections::BTreeMap;

use common::MockHttp;
use sd_client::{ClientError, DaemonClient, DaemonEndpoint};
use sd_protocol::{
    DeckColumn, DeckLayout, DesktopStartRequest, McpMutateRequest, McpScope, SessionGroup, SettingsPatch, VisibilityRequest,
};
use serde_json::json;

const TOKEN: &str = "9f2c1d0e8b7a6f5e4d3c2b1a09f8e7d6";

fn client(port: u16) -> DaemonClient {
    DaemonClient::new(DaemonEndpoint { port, admin_token: TOKEN.into(), pid: 1 }).unwrap()
}

const BOARD: &str = r#"{"status":"ok","error":"","warnings":[],"fetchedAt":"2026-12-18T09:00:00Z","staleAfterSeconds":150,"total":3,"sections":[{"name":"Live","count":3,"collapsed":true,"rows":[]}]}"#;

fn daemon(r: &common::Recorded) -> (u16, Option<String>) {
    let ok = |s: &str| (200, Some(s.to_owned()));
    match (r.method.as_str(), r.path()) {
        ("GET", "/desktop/snapshot") => ok(&format!(
            r#"{{"sessions":[{{"hostId":"a1b2c3d4","sessionId":"s1","provider":"Claude","kind":"chat","port":53111,"token":"tt","chatRevision":11}}],"external":[],"externalCount":2,"groups":[{{"name":"G","collapsed":false,"members":["s1"]}}],"deck":{{"columns":[],"focused":0}},"prs":{BOARD},"machine":null,"relay":null,"profiles":{{"hereticAvailable":true,"accounts":[]}},"folders":["C:\\Repos"],"devices":[]}}"#
        )),
        ("POST", "/desktop/sessions") if r.json()["provider"] == "" => (400, Some(r#"{"error":"provider is required"}"#.into())),
        ("POST", "/desktop/sessions") => (201, Some(r#"{"hostId":"h2","port":50001,"token":"t2","kind":"chat","provider":"Claude"}"#.into())),
        ("POST", "/desktop/sessions/h1/restart") => ok(r#"{"oldHostId":"h1","newHostId":"h9","port":50009,"token":"t9","kind":"","provider":"Codex"}"#),
        ("POST", "/desktop/sessions/h1/end") => (204, None),
        ("POST", "/desktop/sessions/gone/end") => (404, None),
        ("DELETE", "/desktop/sessions/h1") => (204, None),
        ("DELETE", "/desktop/sessions/live") => (409, Some(r#"{"error":"The session is still running; end it first."}"#.into())),
        ("POST", "/desktop/sessions/adopt") => (201, Some(r#"{"hostId":"h3","port":50003,"token":"t3","kind":"","provider":"Codex"}"#.into())),
        ("POST", "/desktop/sessions/mcp-auth") => (201, Some(r#"{"hostId":"h4","port":50004,"token":"t4","kind":"","provider":"Agy"}"#.into())),
        ("POST", "/desktop/read") => (204, None),
        ("POST", "/desktop/read-all") => ok(r#"{"count":4}"#),
        ("PUT", "/desktop/groups") => ok(&json!({ "groups": r.json()["groups"] }).to_string()),
        ("PUT", "/desktop/layout") => (204, None),
        ("PATCH", "/desktop/settings") => ok(r#"{"theme":"Light","zoom":1.25,"Experimental":{"on":true}}"#),
        ("POST", "/desktop/visibility") => (204, None),
        ("POST", "/desktop/prs/refresh") => (202, None),
        ("POST", "/desktop/prs/toggle-section") | ("POST", "/desktop/prs/toggle-series") => ok(&format!(r#"{{"board":{BOARD}}}"#)),
        ("POST", "/desktop/open-link") => ok(r#"{"action":"reveal","target":"C:\\x.exe","opened":true}"#),
        ("POST", "/desktop/focus-external") => ok(r#"{"focused":true}"#),
        ("GET", "/desktop/profiles") => ok(r#"{"hereticAvailable":false,"accounts":[{"name":"work","configDir":"C:\\w","label":"Work"}]}"#),
        ("POST", "/desktop/pair-code") => ok(r#"{"code":"ABCD2345","expiresAtUtc":"2026-12-18T09:05:00Z","qrPayload":null,"lanBase":null}"#),
        ("POST", "/desktop/firewall") => ok(r#"{"ok":false,"error":"cancelled"}"#),
        ("DELETE", "/devices/abc123") => (204, None),
        ("GET", "/sessions/h5/swarm") if r.query().contains("etag=") => ok(r#"{"exists":true,"unchanged":true,"etag":"12:p"}"#),
        ("GET", "/sessions/h5/swarm") => ok(r#"{"exists":true,"etag":"12","title":"Swarm","head":7,"totalPosts":7,"members":[],"posts":[]}"#),
        ("GET", "/sessions/h5/swarm/member") => ok(r#"{"unchanged":false,"etag":"m1","totalSteps":3,"shownSteps":3,"items":[]}"#),
        ("GET", "/sessions/h5/mcp") => ok(r#"{"cwd":"C:\\Repos","probed":false,"servers":[],"orphanedCaches":["old"]}"#),
        ("POST", "/sessions/h5/mcp") if r.json()["name"] == "missing" => (400, Some(r#"{"error":"no server named missing"}"#.into())),
        ("POST", "/sessions/h5/mcp") => ok(r#"{"cwd":"C:\\Repos","probed":true,"servers":[],"orphanedCaches":[]}"#),
        _ => (404, None),
    }
}

#[tokio::test]
async fn every_request_carries_the_admin_token_and_snapshot_parses() {
    let server = MockHttp::start(daemon).await;
    let c = client(server.port);
    let snapshot = c.snapshot().await.unwrap();
    assert_eq!(snapshot.sessions.len(), 1);
    assert_eq!(snapshot.sessions[0].host_id, "a1b2c3d4");
    assert_eq!(snapshot.sessions[0].port, 53111);
    assert_eq!(snapshot.external_count, 2);
    assert_eq!(snapshot.groups[0].members, vec!["s1".to_string()]);
    assert_eq!(snapshot.prs.total, 3);
    assert!(snapshot.profiles.heretic_available);
    assert_eq!(snapshot.folders, vec!["C:\\Repos".to_string()]);

    c.mark_all_read().await.unwrap();
    c.end_session("h1").await.unwrap();
    for r in server.taken() {
        assert_eq!(r.header("X-Admin-Token"), Some(TOKEN), "{} {} without the token", r.method, r.target);
        assert!(r.header("x-forwarded-for").is_none());
        assert_eq!(r.header("host"), Some(format!("127.0.0.1:{}", server.port).as_str()));
    }
}

#[tokio::test]
async fn session_routes() {
    let server = MockHttp::start(daemon).await;
    let c = client(server.port);

    let request = DesktopStartRequest { provider: "Claude".into(), cwd: "C:\\Repos".into(), chat: true, ..Default::default() };
    let launched = c.start_session(&request).await.unwrap();
    assert_eq!((launched.host_id.as_str(), launched.port, launched.kind.as_str()), ("h2", 50001, "chat"));
    let sent = server.last();
    assert_eq!(sent.header("content-type"), Some("application/json"));
    assert_eq!(sent.json()["provider"], "Claude");
    assert_eq!(sent.json()["chat"], true);

    let restarted = c.restart_session("h1").await.unwrap();
    assert_eq!((restarted.old_host_id.as_str(), restarted.new_host_id.as_str(), restarted.port), ("h1", "h9", 50009));
    assert_eq!(server.last().body, "");

    c.end_session("h1").await.unwrap();
    c.remove_session("h1").await.unwrap();
    assert_eq!(server.last().method, "DELETE");

    let adopted = c.adopt_session("019b-thread", true).await.unwrap();
    assert_eq!(adopted.host_id, "h3");
    assert_eq!(server.last().json(), json!({ "sessionId": "019b-thread", "chat": true }));

    let auth = c.spawn_mcp_auth("h5", "github").await.unwrap();
    assert_eq!(auth.provider, "Agy");
    assert_eq!(server.last().json(), json!({ "hostId": "h5", "server": "github" }));
}

#[tokio::test]
async fn refusals_become_http_errors_with_the_daemon_reason() {
    let server = MockHttp::start(daemon).await;
    let c = client(server.port);

    match c.start_session(&DesktopStartRequest::default()).await {
        Err(ClientError::Http { status: 400, message }) => assert_eq!(message, "provider is required"),
        other => panic!("{other:?}"),
    }
    match c.remove_session("live").await {
        Err(ClientError::Http { status: 409, message }) => assert_eq!(message, "The session is still running; end it first."),
        other => panic!("{other:?}"),
    }
    let bare = c.end_session("gone").await.unwrap_err();
    assert_eq!(bare.status(), Some(404));
    assert!(matches!(&bare, ClientError::Http { message, .. } if message == "Not Found"));

    let unreachable = client(1).snapshot().await.unwrap_err();
    assert!(matches!(unreachable, ClientError::Transport(_)), "{unreachable:?}");
    assert_eq!(unreachable.status(), None);
}

#[tokio::test]
async fn state_routes() {
    let server = MockHttp::start(daemon).await;
    let c = client(server.port);

    c.mark_read("s1").await.unwrap();
    assert_eq!(server.last().json(), json!({ "sessionId": "s1" }));

    assert_eq!(c.mark_all_read().await.unwrap().count, 4);

    let groups = vec![SessionGroup { name: "Repos".into(), collapsed: true, members: vec!["s1".into(), "h2".into()], ..Default::default() }];
    let answered = c.update_groups(groups.clone()).await.unwrap();
    assert_eq!(answered, groups);
    assert_eq!(server.last().json()["groups"][0]["name"], "Repos");

    let layout = DeckLayout {
        columns: vec![DeckColumn { hosts: vec!["a1".into()], active: "a1".into(), fraction: 1.0, ..Default::default() }],
        ..Default::default()
    };
    c.update_layout(&layout).await.unwrap();
    let sent = server.last();
    assert_eq!((sent.method.as_str(), sent.path()), ("PUT", "/desktop/layout"));
    assert_eq!(sent.json()["columns"][0]["active"], "a1");

    let settings = c.patch_settings(&SettingsPatch { theme: Some("Light".into()), ..Default::default() }).await.unwrap();
    assert_eq!(settings.theme, "Light");
    assert_eq!(settings.unknown["Experimental"], json!({ "on": true }));
    assert_eq!(server.last().json(), json!({ "theme": "Light" }));

    c.set_visibility(&VisibilityRequest { visible: true, focused: true, active_host_id: "a1".into(), has_pr_pane: true, ..Default::default() }).await.unwrap();
    assert_eq!(server.last().json(), json!({ "visible": true, "focused": true, "activeHostId": "a1", "hasPrPane": true }));
}

#[tokio::test]
async fn pr_and_action_routes() {
    let server = MockHttp::start(daemon).await;
    let c = client(server.port);

    c.refresh_prs().await.unwrap();

    let board = c.toggle_pr_section("Live").await.unwrap();
    assert_eq!(board.total, 3);
    assert!(board.sections[0].collapsed);
    assert_eq!(server.last().json(), json!({ "name": "Live" }));

    let board = c.toggle_pr_series("series:org/repo|Stack").await.unwrap();
    assert_eq!(board.status, "ok");
    assert_eq!(server.last().json(), json!({ "key": "series:org/repo|Stack" }));

    let opened = c.open_link("file:///C:/x.exe").await.unwrap();
    assert_eq!((opened.action.as_str(), opened.opened), ("reveal", true));
    assert_eq!(server.last().json(), json!({ "uri": "file:///C:/x.exe" }));

    assert!(c.focus_external("s7").await.unwrap());
    assert_eq!(server.last().json(), json!({ "sessionId": "s7" }));

    let profiles = c.list_profiles().await.unwrap();
    assert_eq!(profiles.accounts[0].config_dir, "C:\\w");

    let code = c.issue_pair_code().await.unwrap();
    assert_eq!(code.code, "ABCD2345");
    assert!(code.qr_payload.is_none());

    let firewall = c.allow_firewall(None).await.unwrap();
    assert_eq!((firewall.ok, firewall.error.as_str()), (false, "cancelled"));
    assert_eq!(server.last().json(), json!({}));
    c.allow_firewall(Some(7420)).await.unwrap();
    assert_eq!(server.last().json(), json!({ "port": 7420 }));

    c.revoke_device("abc123").await.unwrap();
    let sent = server.last();
    assert_eq!((sent.method.as_str(), sent.path()), ("DELETE", "/devices/abc123"));
}

#[tokio::test]
async fn swarm_and_mcp_routes() {
    let server = MockHttp::start(daemon).await;
    let c = client(server.port);

    let board = c.swarm_board("h5", None).await.unwrap();
    assert!(board.has_content());
    assert_eq!(board.total_posts, 7);
    assert_eq!(server.last().query(), "");

    let unchanged = c.swarm_board("h5", Some("12:p")).await.unwrap();
    assert!(unchanged.unchanged && !unchanged.has_content());
    assert_eq!(server.last().query(), "etag=12%3Ap");

    let member = c.swarm_member("h5", "0b341f64-fa57-447d-9714-69ffdcf01e2d", Some("m 0")).await.unwrap();
    assert_eq!(member.total_steps, 3);
    assert_eq!(server.last().query(), "conversation=0b341f64-fa57-447d-9714-69ffdcf01e2d&etag=m%200");

    let mcp = c.mcp_snapshot("h5", false).await.unwrap();
    assert_eq!(mcp.orphaned_caches, vec!["old".to_string()]);
    assert_eq!(server.last().query(), "probe=0");

    let toggle = McpMutateRequest::Toggle { name: "github".into(), scope: Some(McpScope::Global), disabled: true };
    let after = c.mcp_mutate("h5", &toggle, true).await.unwrap();
    assert!(after.probed);
    let sent = server.last();
    assert_eq!(sent.query(), "probe=1");
    assert_eq!(sent.json(), json!({ "action": "toggle", "name": "github", "scope": "global", "disabled": true }));

    let add = McpMutateRequest::Add {
        name: "missing".into(),
        scope: None,
        transport: None,
        url: String::new(),
        command: "npx".into(),
        args: vec![],
        timeout_seconds: None,
        headers: BTreeMap::new(),
        env: BTreeMap::new(),
    };
    match c.mcp_mutate("h5", &add, false).await {
        Err(ClientError::Http { status: 400, message }) => assert_eq!(message, "no server named missing"),
        other => panic!("{other:?}"),
    }
}
