mod common;

use std::time::Duration;

use common::{assert_no_accept, next_accept, recv, ws_server};
use futures_util::{SinkExt, StreamExt};
use sd_client::{DaemonEndpoint, DaemonEventStream, DaemonStreamEvent, EndpointSource};
use sd_protocol::{DesktopEvent, IncomingDesktopEvent};
use tokio::runtime::Handle;
use tokio_tungstenite::tungstenite::Message;

fn endpoint(port: u16) -> DaemonEndpoint {
    DaemonEndpoint { port, admin_token: "tok123".into(), pid: 1 }
}

fn known(event: DaemonStreamEvent) -> DesktopEvent {
    match event {
        DaemonStreamEvent::Event(e) => match *e {
            IncomingDesktopEvent::Known(k) => k,
            other => panic!("expected a known event, got {other:?}"),
        },
        other => panic!("expected an event, got {other:?}"),
    }
}

#[tokio::test]
async fn connects_without_origin_and_delivers_parsed_events() {
    let (port, mut accepts) = ws_server(false).await;
    let (tx, rx) = async_channel::unbounded();
    let _stream = DaemonEventStream::start(&Handle::current(), EndpointSource::Fixed(endpoint(port)), tx);

    let mut server = next_accept(&mut accepts).await;
    assert_eq!(server.uri, "/desktop/events?adminToken=tok123");
    assert_eq!(server.origin, None);
    assert_eq!(recv(&rx).await, DaemonStreamEvent::Connected);

    for frame in [
        r#"{"type":"prsFetched","fetchedAt":"2026-12-18T09:01:00Z","error":""}"#,
        r#"{"type":"toast","message":"Update ready"}"#,
        r#"{"type":"usage","usage":"not an object"}"#,
        r#"{"type":"machine","machine":null}"#,
        r#"{"type":"hostReplaced","oldHostId":"h1","newHostId":"h2","host":null}"#,
    ] {
        server.ws.send(Message::text(frame)).await.unwrap();
    }

    assert_eq!(
        known(recv(&rx).await),
        DesktopEvent::PrsFetched { fetched_at: Some("2026-12-18T09:01:00Z".into()), error: String::new() }
    );
    match recv(&rx).await {
        DaemonStreamEvent::Event(e) => match *e {
            IncomingDesktopEvent::Unknown { event_type, raw } => {
                assert_eq!(event_type, "toast");
                assert_eq!(raw["message"], "Update ready");
            }
            other => panic!("{other:?}"),
        },
        other => panic!("{other:?}"),
    }
    // The malformed usage frame is dropped without ending the connection.
    assert_eq!(known(recv(&rx).await), DesktopEvent::Machine { machine: None });
    assert_eq!(
        known(recv(&rx).await),
        DesktopEvent::HostReplaced { old_host_id: "h1".into(), new_host_id: "h2".into(), host: None }
    );
    assert!(rx.is_empty());
}

#[tokio::test]
async fn reconnects_after_the_daemon_drops_the_socket() {
    let (port, mut accepts) = ws_server(false).await;
    let (tx, rx) = async_channel::unbounded();
    let _stream = DaemonEventStream::start(&Handle::current(), EndpointSource::Fixed(endpoint(port)), tx);

    let first = next_accept(&mut accepts).await;
    assert_eq!(recv(&rx).await, DaemonStreamEvent::Connected);
    drop(first);
    assert!(matches!(recv(&rx).await, DaemonStreamEvent::Disconnected(_)));

    let mut second = next_accept(&mut accepts).await;
    assert_eq!(second.uri, "/desktop/events?adminToken=tok123");
    assert_eq!(recv(&rx).await, DaemonStreamEvent::Connected);
    second.ws.send(Message::text(r#"{"type":"relay","relay":null}"#)).await.unwrap();
    assert_eq!(known(recv(&rx).await), DesktopEvent::Relay { relay: None });
}

#[tokio::test]
async fn a_daemon_that_is_not_there_is_reported_once_and_retried() {
    let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = probe.local_addr().unwrap().port();
    drop(probe);
    let (tx, rx) = async_channel::unbounded();
    let _stream = DaemonEventStream::start(&Handle::current(), EndpointSource::Fixed(endpoint(port)), tx);
    assert!(matches!(recv(&rx).await, DaemonStreamEvent::Disconnected(_)));
    // Retries at 0.5 s and 1 s fail again, and say nothing more.
    tokio::time::sleep(Duration::from_millis(1800)).await;
    assert!(rx.is_empty(), "a failed retry was reported again");
}

#[tokio::test]
async fn stop_closes_the_socket_and_ends_the_task() {
    let (port, mut accepts) = ws_server(false).await;
    let (tx, rx) = async_channel::unbounded();
    let stream = DaemonEventStream::start(&Handle::current(), EndpointSource::Fixed(endpoint(port)), tx);
    let mut server = next_accept(&mut accepts).await;
    assert_eq!(recv(&rx).await, DaemonStreamEvent::Connected);

    stream.stop();
    let closing = tokio::time::timeout(common::WAIT, server.ws.next()).await.expect("socket not closed");
    assert!(matches!(closing, Some(Ok(Message::Close(_))) | None));
    tokio::time::timeout(common::WAIT, async {
        while !stream.is_finished() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("task still running");
    assert_no_accept(&mut accepts, Duration::from_millis(1200)).await;
}

#[tokio::test]
async fn dropping_the_stream_cancels_it() {
    let (port, mut accepts) = ws_server(false).await;
    let (tx, rx) = async_channel::unbounded();
    let stream = DaemonEventStream::start(&Handle::current(), EndpointSource::Fixed(endpoint(port)), tx);
    let mut server = next_accept(&mut accepts).await;
    assert_eq!(recv(&rx).await, DaemonStreamEvent::Connected);
    drop(stream);
    let end = tokio::time::timeout(common::WAIT, server.ws.next()).await.expect("socket left open");
    assert!(!matches!(end, Some(Ok(Message::Text(_)))));
    assert_no_accept(&mut accepts, Duration::from_millis(1200)).await;
}

#[tokio::test]
async fn data_dir_source_follows_gateway_json() {
    let (port, mut accepts) = ws_server(false).await;
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("gateway.json"),
        format!(r#"{{"Pid":7,"StartTicks":1,"Port":0,"Exe":"x.exe","AdminToken":"fromfile","DesktopPort":{port}}}"#),
    )
    .unwrap();
    let (tx, rx) = async_channel::unbounded();
    let _stream = DaemonEventStream::start(&Handle::current(), EndpointSource::DataDir(dir.path().to_path_buf()), tx);
    let server = next_accept(&mut accepts).await;
    assert_eq!(server.uri, "/desktop/events?adminToken=fromfile");
    assert_eq!(recv(&rx).await, DaemonStreamEvent::Connected);
}

#[tokio::test]
async fn stop_is_not_held_up_by_a_full_channel() {
    let (port, mut accepts) = ws_server(false).await;
    let (tx, rx) = async_channel::bounded(1);
    let stream = DaemonEventStream::start(&Handle::current(), EndpointSource::Fixed(endpoint(port)), tx);
    let mut server = next_accept(&mut accepts).await;
    for _ in 0..3 {
        server.ws.send(Message::text(r#"{"type":"relay","relay":null}"#)).await.unwrap();
    }
    tokio::time::timeout(common::WAIT, async {
        while !rx.is_full() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("channel never filled");
    tokio::time::sleep(Duration::from_millis(100)).await;

    stream.stop();
    tokio::time::timeout(common::WAIT, async {
        while !stream.is_finished() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("stop() waited on the full channel");
    assert_eq!(rx.len(), 1);
}
