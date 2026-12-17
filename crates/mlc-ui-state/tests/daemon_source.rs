//! DaemonSource against a tiny fake daemon on a temp Unix socket:
//! connect-wait, subscribe, event forwarding, disconnect detection, reconnect + resubscribe.

use futures::StreamExt;
use futures::channel::mpsc::UnboundedReceiver;
use mlc_protocol::wire::{read_frame, write_frame};
use mlc_protocol::*;
use mlc_ui_state::*;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::net::UnixListener;
use tokio::task::JoinSet;

fn category() -> Category {
    Category { id: CategoryId::new(), name: "fake".into(), root: PathBuf::from("/tmp"), position: 0, created_ms: 1 }
}

/// Serve until the returned JoinSet is dropped/aborted.
fn fake_daemon(path: &Path) -> JoinSet<()> {
    let _ = std::fs::remove_file(path);
    let listener = UnixListener::bind(path).unwrap();
    let mut set = JoinSet::new();
    set.spawn(async move {
        let mut conns = JoinSet::new();
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            conns.spawn(async move {
                let (mut rd, mut wr) = stream.into_split();
                while let Ok(Some(frame)) = read_frame::<_, ClientFrame>(&mut rd).await {
                    let result = match frame.request {
                        Request::Hello { .. } => Ok(Response::Hello { protocol_version: PROTOCOL_VERSION, daemon_version: "fake".into() }),
                        Request::Subscribe { .. } => Ok(Response::Ok),
                        Request::ListCategories => Ok(Response::Categories(vec![])),
                        Request::GetSetting { .. } => Ok(Response::Setting(None)),
                        _ => Err(RpcError::bad_request("unsupported")),
                    };
                    let subscribed = matches!(result, Ok(Response::Ok));
                    write_frame(&mut wr, &ServerFrame::Response { id: frame.id, result }).await.unwrap();
                    if subscribed {
                        write_frame(&mut wr, &ServerFrame::Event { event: Event::CategoryUpserted(category()) }).await.unwrap();
                    }
                }
            });
        }
    });
    set
}

async fn next_conn(rx: &mut UnboundedReceiver<SourceEvent>, want: impl Fn(&ConnectionState) -> bool) {
    let fut = async {
        while let Some(ev) = rx.next().await {
            if let SourceEvent::Connection(c) = ev
                && want(&c) {
                    return;
                }
        }
        panic!("stream ended");
    };
    tokio::time::timeout(Duration::from_secs(10), fut).await.expect("connection state not reached");
}

async fn next_event(rx: &mut UnboundedReceiver<SourceEvent>) -> Event {
    let fut = async {
        while let Some(ev) = rx.next().await {
            if let SourceEvent::Event(e) = ev {
                return e;
            }
        }
        panic!("stream ended");
    };
    tokio::time::timeout(Duration::from_secs(10), fut).await.expect("no event")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn connects_forwards_events_and_reconnects() {
    let home = tempfile::tempdir().unwrap();
    // The socket is explicit; nothing here touches the default MLC_HOME paths.
    let sock = home.path().join("d.sock");

    let src = DaemonSource::with_options(DaemonOptions {
        socket: sock.clone(),
        client_name: "test".into(),
        autostart: false,
        mlcd_path: None,
        connect_wait: Duration::from_secs(10),
        ping_interval: Duration::from_millis(100),
        ping_timeout: Duration::from_millis(500),
        max_backoff: Duration::from_millis(100),
    })
    .unwrap();
    let mut rx = src.events();
    assert_eq!(rx.next().await, Some(SourceEvent::Connection(ConnectionState::Connecting)));
    next_conn(&mut rx, |c| matches!(c, ConnectionState::Disconnected { .. })).await;

    // A request issued while disconnected waits for the connection.
    let pending = src.call(Request::ListCategories);
    let server = fake_daemon(&sock);
    assert_eq!(pending.await, Ok(Response::Categories(vec![])));
    next_conn(&mut rx, ConnectionState::is_connected).await;
    assert!(matches!(next_event(&mut rx).await, Event::CategoryUpserted(_)));
    assert_eq!(src.connection_state(), ConnectionState::Connected);
    assert!(src.call(Request::Shutdown).await.unwrap_err().contains("unsupported"));

    // Kill the daemon: detected, then reconnect + resubscribe when it comes back.
    drop(server);
    next_conn(&mut rx, |c| matches!(c, ConnectionState::Disconnected { .. })).await;
    let _server = fake_daemon(&sock);
    next_conn(&mut rx, ConnectionState::is_connected).await;
    assert!(matches!(next_event(&mut rx).await, Event::CategoryUpserted(_)));
    assert_eq!(src.call(Request::ListCategories).await, Ok(Response::Categories(vec![])));
}

#[tokio::test]
async fn request_times_out_without_daemon() {
    let home = tempfile::tempdir().unwrap();
    let src = DaemonSource::with_options(DaemonOptions {
        socket: home.path().join("none.sock"),
        autostart: false,
        connect_wait: Duration::from_millis(200),
        ..DaemonOptions::default()
    })
    .unwrap();
    let err = src.call(Request::ListCategories).await.unwrap_err();
    assert!(err.contains("not connected"), "{err}");
    assert_eq!(src.name(), "daemon");
}

#[test]
fn find_mlcd_explicit_path() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("mlcd");
    assert_eq!(find_mlcd(Some(&p)), None);
    std::fs::write(&p, "#!/bin/sh\n").unwrap();
    assert_eq!(find_mlcd(Some(&p)), Some(p));
}
