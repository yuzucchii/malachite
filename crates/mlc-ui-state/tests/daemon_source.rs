//! DaemonSource against a tiny fake daemon and a tiny fake sub-zero on temp
//! Unix sockets: connect-wait, subscribe, event forwarding, disconnect
//! detection, reconnect + resubscribe, refusal without sub-zero, and starting
//! mlcd through sub-zero. Every path (sockets, LaunchAgent plist) lives in a
//! temp dir; nothing touches the real data dir or ~/Library.

use futures::StreamExt;
use futures::channel::mpsc::UnboundedReceiver;
use mlc_protocol::subzero::*;
use mlc_protocol::wire::{read_frame, write_frame};
use mlc_protocol::*;
use mlc_ui_state::*;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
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
                        Request::Hello { .. } => Ok(Response::Hello { protocol_version: PROTOCOL_VERSION, daemon_version: "fake".into(), build: None }),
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

/// Fake sub-zero: answers Hello / ListDaemons, and starts the fake daemon at
/// `mlcd_sock` on EnableDaemon / RestartDaemon("mlcd").
struct FakeSz {
    mlcd_enabled: Mutex<bool>,
    mlcd_sock: PathBuf,
    mlcd: Mutex<Option<JoinSet<()>>>,
    log: Mutex<Vec<SzRequest>>,
}

impl FakeSz {
    fn daemon(&self) -> DaemonInfo {
        DaemonInfo {
            name: "mlcd".into(),
            path: PathBuf::from("/tmp/mlcd.bash"),
            enabled: *self.mlcd_enabled.lock().unwrap(),
            header: DaemonHeader::default(),
            running: self.mlcd.lock().unwrap().as_ref().map(|_| ProcKey { pid: 1, start_us: 1 }),
            restarts: 0,
            last_exit: None,
            stale: false,
            binary: None,
        }
    }

    fn start_mlcd(&self) {
        let mut m = self.mlcd.lock().unwrap();
        if m.is_none() {
            *m = Some(fake_daemon(&self.mlcd_sock));
        }
    }

    fn requests(&self) -> Vec<SzRequest> { self.log.lock().unwrap().clone() }
}

fn fake_subzero(path: &Path, mlcd_sock: &Path, mlcd_enabled: bool) -> (Arc<FakeSz>, JoinSet<()>) {
    let listener = UnixListener::bind(path).unwrap();
    let fake = Arc::new(FakeSz {
        mlcd_enabled: Mutex::new(mlcd_enabled),
        mlcd_sock: mlcd_sock.to_path_buf(),
        mlcd: Mutex::new(None),
        log: Mutex::new(vec![]),
    });
    let f = fake.clone();
    let mut set = JoinSet::new();
    set.spawn(async move {
        let mut conns = JoinSet::new();
        while let Ok((stream, _)) = listener.accept().await {
            let f = f.clone();
            conns.spawn(async move {
                let (mut rd, mut wr) = stream.into_split();
                while let Ok(Some(frame)) = read_frame::<_, SzClientFrame>(&mut rd).await {
                    let req = frame.request;
                    if !matches!(req, SzRequest::Hello { .. }) {
                        f.log.lock().unwrap().push(req.clone());
                    }
                    let result = match req {
                        SzRequest::Hello { .. } => Ok(SzResponse::Hello { protocol_version: SUBZERO_PROTOCOL_VERSION, version: "fake".into(), build: None }),
                        SzRequest::ListDaemons => Ok(SzResponse::Daemons(vec![f.daemon()])),
                        SzRequest::EnableDaemon { name } if name == "mlcd" => {
                            *f.mlcd_enabled.lock().unwrap() = true;
                            f.start_mlcd();
                            Ok(SzResponse::Daemon(f.daemon()))
                        }
                        SzRequest::RestartDaemon { name } if name == "mlcd" => {
                            f.start_mlcd();
                            Ok(SzResponse::Daemon(f.daemon()))
                        }
                        _ => Err(RpcError::bad_request("unsupported")),
                    };
                    if write_frame(&mut wr, &SzServerFrame::Response { id: frame.id, result }).await.is_err() {
                        break;
                    }
                }
            });
        }
    });
    (fake, set)
}

/// Options confined to `dir`: daemon at `d.sock`, sub-zero at `sz.sock`, plist at `plist`.
fn opts(dir: &Path) -> DaemonOptions {
    DaemonOptions {
        socket: dir.join("d.sock"),
        client_name: "test".into(),
        autostart: false,
        subzero_socket: dir.join("sz.sock"),
        launch_agent_plist: dir.join("dev.malachite.subzero.plist"),
        // Never the in-process sub-zero, even when the environment has `MLC_SUBZERO=inproc`.
        inproc_subzero: false,
        subzero_wait: Duration::from_millis(300),
        connect_wait: Duration::from_secs(10),
        ping_interval: Duration::from_millis(100),
        ping_timeout: Duration::from_millis(500),
        max_backoff: Duration::from_millis(100),
    }
}

/// Pretend sub-zero is installed (the plist exists) and answering.
fn install_fake_subzero(dir: &Path, mlcd_enabled: bool) -> (Arc<FakeSz>, JoinSet<()>) {
    std::fs::write(dir.join("dev.malachite.subzero.plist"), "<plist/>").unwrap();
    fake_subzero(&dir.join("sz.sock"), &dir.join("d.sock"), mlcd_enabled)
}

async fn disconnected_error(rx: &mut UnboundedReceiver<SourceEvent>) -> String {
    let fut = async {
        while let Some(ev) = rx.next().await {
            if let SourceEvent::Connection(ConnectionState::Disconnected { error }) = ev {
                return error;
            }
        }
        panic!("stream ended");
    };
    tokio::time::timeout(Duration::from_secs(10), fut).await.expect("never disconnected")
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
    // All paths are explicit; nothing here touches the default MLC_HOME paths.
    let sock = home.path().join("d.sock");
    let (_sz, _sz_server) = install_fake_subzero(home.path(), true);

    let src = DaemonSource::with_options(opts(home.path())).unwrap();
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
    let (_sz, _sz_server) = install_fake_subzero(home.path(), true);
    let src = DaemonSource::with_options(DaemonOptions {
        socket: home.path().join("none.sock"),
        connect_wait: Duration::from_millis(200),
        ..opts(home.path())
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refuses_without_subzero() {
    let home = tempfile::tempdir().unwrap();
    // A healthy mlcd is not enough: without the LaunchAgent the UI refuses.
    let _server = fake_daemon(&home.path().join("d.sock"));
    let src = DaemonSource::with_options(DaemonOptions { autostart: true, connect_wait: Duration::from_millis(300), ..opts(home.path()) }).unwrap();
    let mut rx = src.events();
    let err = disconnected_error(&mut rx).await;
    assert!(err.contains("refuses to run without sub-zero"), "{err}");
    assert!(err.contains("mlc subzero install"), "{err}");
    assert!(err.contains("dev.malachite.subzero.plist"), "{err}");
    let call_err = src.call(Request::ListCategories).await.unwrap_err();
    assert!(call_err.contains("mlc subzero install"), "{call_err}");
    assert!(!src.connection_state().is_connected());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refuses_when_subzero_does_not_answer() {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(home.path().join("dev.malachite.subzero.plist"), "<plist/>").unwrap();
    let _server = fake_daemon(&home.path().join("d.sock"));
    let src = DaemonSource::with_options(opts(home.path())).unwrap();
    let mut rx = src.events();
    let err = disconnected_error(&mut rx).await;
    assert!(err.contains("not answering"), "{err}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn asks_subzero_to_enable_mlcd() {
    let home = tempfile::tempdir().unwrap();
    let (sz, _sz_server) = install_fake_subzero(home.path(), false);
    let src = DaemonSource::with_options(DaemonOptions { autostart: true, ..opts(home.path()) }).unwrap();
    let mut rx = src.events();
    next_conn(&mut rx, ConnectionState::is_connected).await;
    assert_eq!(src.call(Request::ListCategories).await, Ok(Response::Categories(vec![])));
    let reqs = sz.requests();
    assert!(reqs.iter().any(|r| matches!(r, SzRequest::EnableDaemon { name } if name == "mlcd")), "{reqs:?}");
    assert!(!reqs.iter().any(|r| matches!(r, SzRequest::RestartDaemon { .. })), "{reqs:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn asks_subzero_to_restart_a_stopped_mlcd() {
    let home = tempfile::tempdir().unwrap();
    let (sz, _sz_server) = install_fake_subzero(home.path(), true);
    let src = DaemonSource::with_options(DaemonOptions { autostart: true, ..opts(home.path()) }).unwrap();
    let mut rx = src.events();
    next_conn(&mut rx, ConnectionState::is_connected).await;
    let reqs = sz.requests();
    assert!(reqs.iter().any(|r| matches!(r, SzRequest::RestartDaemon { name } if name == "mlcd")), "{reqs:?}");
    assert!(!reqs.iter().any(|r| matches!(r, SzRequest::EnableDaemon { .. })), "{reqs:?}");
}
