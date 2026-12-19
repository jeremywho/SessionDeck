mod common;

use std::time::Duration;

use common::{Accepted, assert_no_accept, next_accept, recv, ws_server};
use futures_util::{SinkExt, StreamExt};
use sd_client::{HostConnection, HostEvent, HostPool, HostStreamEvent};
use serde_json::{Value, json};
use tokio::runtime::Handle;
use tokio_tungstenite::tungstenite::Message;

const QUIET: Duration = Duration::from_millis(1200);

async fn event(rx: &async_channel::Receiver<HostEvent>) -> HostStreamEvent {
    let e = recv(rx).await;
    assert_eq!(e.host_id, "h1");
    e.event
}

async fn send_text(server: &mut Accepted, json: &str) {
    server.ws.send(Message::text(json)).await.unwrap();
}

async fn send_bytes(server: &mut Accepted, bytes: &[u8]) {
    server.ws.send(Message::binary(bytes.to_vec())).await.unwrap();
}

async fn client_frame(server: &mut Accepted) -> Value {
    loop {
        match tokio::time::timeout(common::WAIT, server.ws.next()).await.expect("nothing from the client") {
            Some(Ok(Message::Text(t))) => return serde_json::from_str(t.as_str()).unwrap(),
            Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
            other => panic!("expected a text frame, got {other:?}"),
        }
    }
}

/// The task ended without another event: it held the only sender, so the channel closes empty.
async fn assert_ends_silently(rx: &async_channel::Receiver<HostEvent>) {
    match tokio::time::timeout(common::WAIT, rx.recv()).await.expect("channel still open") {
        Err(_) => {}
        Ok(e) => panic!("unexpected event after close: {e:?}"),
    }
}

async fn wait_finished(connection: &HostConnection) {
    tokio::time::timeout(common::WAIT, async {
        while !connection.is_finished() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("connection task still running");
}

#[tokio::test]
async fn attaches_tracks_the_ring_offset_writes_and_resumes_after_it() {
    let (port, mut accepts) = ws_server(false).await;
    let (tx, rx) = async_channel::unbounded();
    let connection = HostConnection::connect(&Handle::current(), "h1", port, "tok", 0, tx);
    let sender = connection.sender();

    let mut first = next_accept(&mut accepts).await;
    assert_eq!(first.uri, "/attach?token=tok&after=0");
    assert!(!first.uri.contains("passive"));
    assert_eq!(first.origin, None);
    assert_eq!(event(&rx).await, HostStreamEvent::Connected);

    let snapshot = r#"{"type":"snapshot","start":0,"end":5,"title":"pwsh","cols":120,"rows":30,"kind":"","chat":0,"session":"","earlier":false,"epoch":0,"cut":false}"#;
    send_text(&mut first, snapshot).await;
    send_bytes(&mut first, b"hello").await;
    send_text(&mut first, r#"{"type":"size","cols":100,"rows":40}"#).await;
    send_bytes(&mut first, b"abc").await;

    assert_eq!(event(&rx).await, HostStreamEvent::TextFrame(snapshot.into()));
    assert_eq!(event(&rx).await, HostStreamEvent::BinaryData(b"hello".to_vec()));
    assert_eq!(event(&rx).await, HostStreamEvent::TextFrame(r#"{"type":"size","cols":100,"rows":40}"#.into()));
    assert_eq!(event(&rx).await, HostStreamEvent::BinaryData(b"abc".to_vec()));
    assert_eq!(connection.after(), 8, "start 0 plus the 5 + 3 bytes delivered; text frames are not in the ring");

    assert!(sender.send_input("ls\r"));
    assert!(sender.send_resize(120, 40));
    assert!(sender.send_kill());
    assert!(sender.send_raw_json(r#"{"type":"history","request":"r1","before":0}"#.into()));
    assert_eq!(client_frame(&mut first).await, json!({ "type": "input", "data": "ls\r" }));
    assert_eq!(client_frame(&mut first).await, json!({ "type": "resize", "cols": 120, "rows": 40 }));
    assert_eq!(client_frame(&mut first).await, json!({ "type": "kill" }));
    assert_eq!(client_frame(&mut first).await, json!({ "type": "history", "request": "r1", "before": 0 }));

    drop(first);
    assert!(matches!(event(&rx).await, HostStreamEvent::Disconnected { .. }));

    let mut second = next_accept(&mut accepts).await;
    assert_eq!(second.uri, "/attach?token=tok&after=8");
    assert_eq!(event(&rx).await, HostStreamEvent::Connected);
    // An up-to-date viewer gets a snapshot with start == end and no data frame.
    send_text(&mut second, r#"{"type":"snapshot","start":8,"end":8,"title":"pwsh","cols":120,"rows":30}"#).await;
    send_bytes(&mut second, b"more").await;
    assert!(matches!(event(&rx).await, HostStreamEvent::TextFrame(_)));
    assert_eq!(event(&rx).await, HostStreamEvent::BinaryData(b"more".to_vec()));
    assert_eq!(connection.after(), 12);
}

#[tokio::test]
async fn every_snapshot_resets_the_offset_to_its_start() {
    let (port, mut accepts) = ws_server(false).await;
    let (tx, rx) = async_channel::unbounded();
    let connection = HostConnection::connect(&Handle::current(), "h1", port, "tok", 100, tx);

    let mut first = next_accept(&mut accepts).await;
    assert_eq!(first.uri, "/attach?token=tok&after=100");
    assert_eq!(event(&rx).await, HostStreamEvent::Connected);
    // The ring no longer reaches back to 100: the host clamps and says where it starts.
    send_text(&mut first, r#"{"type":"snapshot","start":140,"end":150,"kind":"chat","chat":11,"epoch":1}"#).await;
    send_bytes(&mut first, b"0123456789").await;
    event(&rx).await;
    event(&rx).await;
    assert_eq!(connection.after(), 150);

    // A chat moved to another conversation: the ring was emptied and sequence numbers go on.
    send_text(&mut first, r#"{"type":"snapshot","start":150,"end":150,"kind":"chat","chat":11,"epoch":2}"#).await;
    send_bytes(&mut first, b"{\"type\":\"user\"}\n").await;
    event(&rx).await;
    event(&rx).await;
    assert_eq!(connection.after(), 166);

    drop(first);
    let second = next_accept(&mut accepts).await;
    assert_eq!(second.uri, "/attach?token=tok&after=166");
}

#[tokio::test]
async fn an_exit_frame_is_delivered_and_ends_the_connection() {
    let (port, mut accepts) = ws_server(false).await;
    let (tx, rx) = async_channel::unbounded();
    let connection = HostConnection::connect(&Handle::current(), "h1", port, "tok", 0, tx);
    let sender = connection.sender();

    let mut server = next_accept(&mut accepts).await;
    assert_eq!(event(&rx).await, HostStreamEvent::Connected);
    send_text(&mut server, r#"{"type":"snapshot","start":0,"end":0}"#).await;
    send_text(&mut server, r#"{"type":"exit","code":3}"#).await;
    event(&rx).await;
    assert_eq!(event(&rx).await, HostStreamEvent::TextFrame(r#"{"type":"exit","code":3}"#.into()));
    assert_eq!(event(&rx).await, HostStreamEvent::Disconnected { reason: "exit".into() });

    wait_finished(&connection).await;
    assert!(!sender.send_input("x"), "a stopped connection must refuse writes");
    assert_no_accept(&mut accepts, QUIET).await;
}

#[tokio::test]
async fn close_stops_the_connection_and_its_reconnects() {
    let (port, mut accepts) = ws_server(false).await;
    let (tx, rx) = async_channel::unbounded();
    let connection = HostConnection::connect(&Handle::current(), "h1", port, "tok", 0, tx);
    let sender = connection.sender();

    let mut server = next_accept(&mut accepts).await;
    assert_eq!(event(&rx).await, HostStreamEvent::Connected);
    sender.close();
    let closing = tokio::time::timeout(common::WAIT, server.ws.next()).await.expect("socket not closed");
    assert!(matches!(closing, Some(Ok(Message::Close(_))) | None));
    assert_ends_silently(&rx).await;
    wait_finished(&connection).await;
    assert!(sender.is_closed());
    assert!(!connection.sender().send_kill());
    assert_no_accept(&mut accepts, QUIET).await;
}

#[tokio::test]
async fn close_during_backoff_stops_the_retry() {
    let (port, mut accepts) = ws_server(false).await;
    let (tx, rx) = async_channel::unbounded();
    let connection = HostConnection::connect(&Handle::current(), "h1", port, "tok", 0, tx);

    let server = next_accept(&mut accepts).await;
    assert_eq!(event(&rx).await, HostStreamEvent::Connected);
    drop(server);
    assert!(matches!(event(&rx).await, HostStreamEvent::Disconnected { .. }));
    connection.close();
    assert_ends_silently(&rx).await;
    wait_finished(&connection).await;
    assert_no_accept(&mut accepts, QUIET).await;
}

#[tokio::test]
async fn what_is_sent_while_down_goes_out_after_the_reconnect() {
    let (port, mut accepts) = ws_server(false).await;
    let (tx, rx) = async_channel::unbounded();
    let connection = HostConnection::connect(&Handle::current(), "h1", port, "tok", 0, tx);
    let sender = connection.sender();

    let server = next_accept(&mut accepts).await;
    assert_eq!(event(&rx).await, HostStreamEvent::Connected);
    drop(server);
    assert!(matches!(event(&rx).await, HostStreamEvent::Disconnected { .. }));
    assert!(sender.send_input("typed while down"));

    let mut again = next_accept(&mut accepts).await;
    assert_eq!(event(&rx).await, HostStreamEvent::Connected);
    assert_eq!(client_frame(&mut again).await, json!({ "type": "input", "data": "typed while down" }));
}

#[tokio::test]
async fn a_refused_token_is_not_retried() {
    let (port, mut accepts) = ws_server(true).await;
    let (tx, rx) = async_channel::unbounded();
    let connection = HostConnection::connect(&Handle::current(), "h1", port, "wrong", 0, tx);
    match event(&rx).await {
        HostStreamEvent::Disconnected { reason } => assert!(reason.contains("403"), "{reason}"),
        other => panic!("{other:?}"),
    }
    wait_finished(&connection).await;
    assert_no_accept(&mut accepts, QUIET).await;
}

#[tokio::test]
async fn pool_reuses_detaches_and_replaces_connections() {
    let (port, mut accepts) = ws_server(false).await;
    let (tx, rx) = async_channel::unbounded();
    let mut pool = HostPool::new(Handle::current());
    assert!(pool.is_empty());

    let sender = pool.attach("h1", port, "tok", tx.clone());
    let mut server = next_accept(&mut accepts).await;
    assert_eq!(server.uri, "/attach?token=tok&after=0");
    assert_eq!(event(&rx).await, HostStreamEvent::Connected);

    let again = pool.attach("h1", port, "tok", tx.clone());
    assert_eq!(pool.len(), 1);
    assert_no_accept(&mut accepts, Duration::from_millis(300)).await;
    assert!(again.send_input("same socket"));
    assert_eq!(client_frame(&mut server).await, json!({ "type": "input", "data": "same socket" }));
    assert!(pool.sender("h1").is_some_and(|s| s.send_kill()));
    assert_eq!(client_frame(&mut server).await, json!({ "type": "kill" }));

    // A new token for the same host id (a restart in place) replaces the connection.
    let replaced = pool.attach("h1", port, "tok2", tx.clone());
    assert!(sender.is_closed());
    let second = next_accept(&mut accepts).await;
    assert_eq!(second.uri, "/attach?token=tok2&after=0");
    // Only the new connection speaks: the replaced one says nothing a pane could mistake for the new one.
    assert_eq!(event(&rx).await, HostStreamEvent::Connected);
    assert_eq!(pool.len(), 1);

    assert!(pool.detach("h1"));
    assert!(!pool.detach("h1"));
    assert!(replaced.is_closed());
    assert!(pool.sender("h1").is_none());
    let second_end = tokio::time::timeout(common::WAIT, async { let mut s = second; s.ws.next().await }).await.expect("detached socket left open");
    assert!(!matches!(second_end, Some(Ok(Message::Text(_)))));
    assert!(rx.is_empty(), "a detached connection spoke: {:?}", rx.try_recv());

    pool.attach("h1", port, "tok", tx.clone());
    pool.attach("h2", port, "tok", tx);
    next_accept(&mut accepts).await;
    next_accept(&mut accepts).await;
    let mut names: Vec<&str> = pool.host_ids().collect();
    names.sort_unstable();
    assert_eq!(names, ["h1", "h2"]);
    pool.detach_all();
    assert!(pool.is_empty());
    assert_no_accept(&mut accepts, QUIET).await;
}
