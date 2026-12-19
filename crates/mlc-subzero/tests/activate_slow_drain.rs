//! `ActivateRelease` and a slow drain (docs/specs/updates.md §7.3, §8). mlcd's quiesce answers when the busiest
//! agent is done (up to `drain_ms`, ten minutes by default) while the callers wait for an answer for seconds:
//! the request is answered as accepted once [`ReleaseTuning::accept_window`] has passed, and the quiesce, the
//! switch and everything after it go on in the background.

mod activate_common;

use activate_common::*;
use mlc_protocol::build::{caps, BuildInfo};
use mlc_protocol::subzero::*;
use mlc_protocol::{ClientFrame, Request, Response, RpcError, ServerFrame};
use mlc_release::layout::Releases;
use mlc_subzero::{Config, SubZero};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// A fake mlcd on `mlcd.sock` that answers `Hello` as `version`/`commit` and takes `quiesce_delay` to answer
/// `Quiesce` (agents that are busy, which is what a real quiesce waits for).
struct SlowMlcd {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
    socket: PathBuf,
}

impl SlowMlcd {
    fn start(home: &Path, version: &str, commit: &str, quiesce_delay: Duration) -> Self {
        let socket = home.join("mlcd.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let (stop2, version, commit) = (stop.clone(), version.to_string(), commit.to_string());
        let thread = std::thread::spawn(move || {
            let mut conns = Vec::new();
            while !stop2.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((s, _)) => {
                        let (stop3, v, c) = (stop2.clone(), version.clone(), commit.clone());
                        conns.push(std::thread::spawn(move || serve(s, stop3, &v, &c, quiesce_delay)));
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(5)),
                }
            }
            for c in conns {
                let _ = c.join();
            }
        });
        Self { stop, thread: Some(thread), socket }
    }
}

fn serve(mut s: UnixStream, stop: Arc<AtomicBool>, version: &str, commit: &str, quiesce_delay: Duration) {
    s.set_nonblocking(false).ok();
    s.set_read_timeout(Some(Duration::from_millis(50))).ok();
    while !stop.load(Ordering::SeqCst) {
        match mlc_protocol::wire::read_frame_blocking::<_, ClientFrame>(&mut s) {
            Ok(Some(f)) => {
                let result: Result<Response, RpcError> = match f.request {
                    Request::Hello { .. } => Ok(Response::Hello {
                        protocol_version: mlc_protocol::PROTOCOL_VERSION,
                        daemon_version: version.to_string(),
                        build: Some(BuildInfo {
                            product: "malachite".into(),
                            component: "mlcd".into(),
                            version: version.to_string(),
                            commit: commit.to_string(),
                            channel: "stable".into(),
                            api: 1,
                            min_peer_api: 1,
                            store_schema: 4,
                            caps: caps::DAEMON.iter().map(|c| c.to_string()).collect(),
                            wants: vec![],
                        }),
                    }),
                    Request::Quiesce { .. } => {
                        std::thread::sleep(quiesce_delay);
                        Ok(Response::Quiesced { busy_agents: 1, waited_ms: quiesce_delay.as_millis() as u64 })
                    }
                    Request::Resume => Ok(Response::Ok),
                    _ => Err(RpcError::internal("not implemented by the fake")),
                };
                if mlc_protocol::wire::write_frame_blocking(&mut s, &ServerFrame::Response { id: f.id, result }).is_err() {
                    return;
                }
            }
            Ok(None) => return,
            Err(mlc_protocol::wire::WireError::Io(e)) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {}
            Err(_) => return,
        }
    }
}

impl Drop for SlowMlcd {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        let _ = std::fs::remove_file(&self.socket);
    }
}

async fn sz_with_slow_drain(h: &Home, sa: &RelSpec, delay: Duration) -> (SlowMlcd, mlc_subzero::SubZeroHandle) {
    let mlcd = SlowMlcd::start(&h.home, "1.0.0", &sa.commit, delay);
    let mut cfg = Config::for_tests(&h.home);
    cfg.run_daemons = false;
    cfg.reap_orphans = false;
    let sz = SubZero::start(cfg).await.unwrap();
    sz.set_release_tuning(fast_tuning());
    (mlcd, sz)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn activate_release_does_not_hold_its_caller_for_the_whole_drain() {
    let mut h = Home::new();
    let sa = RelSpec::new("1.0.0", "A");
    let a = h.release(sa.clone());
    let b = h.release(RelSpec::new("2.0.0", "B"));
    h.current(&a);
    // Agents are busy: mlcd needs 2.5 s to drain. (A real drain is up to `updates.drain_minutes` = 10 min.)
    let (_mlcd, sz) = sz_with_slow_drain(&h, &sa, Duration::from_millis(2_500)).await;

    let started = Instant::now();
    let r = sz.request(SzRequest::ActivateRelease { id: b.to_string(), drain_ms: 60_000 }).await;
    let took = started.elapsed();
    let answer = match r.expect("activation accepted") {
        SzResponse::Release(i) => i,
        other => panic!("{other:?}"),
    };
    assert!(took < Duration::from_millis(1_500), "ActivateRelease answered only after {took:?}, i.e. after mlcd's whole quiesce drain");
    // Accepted, not switched yet: the release is described as it is.
    assert_eq!((answer.id.as_str(), answer.active), (b.as_str(), false));
    assert_eq!(Releases::new(&h.home).current(), Some(a.clone()), "the switch waits for the drain");

    // The activation goes on by itself: after the drain it switches, and (not supervised here) settles good.
    let end = Instant::now() + Duration::from_secs(20);
    loop {
        let info = match sz.request(SzRequest::ListReleases).await.unwrap() {
            SzResponse::Releases(v) => v.into_iter().find(|r| r.id == b.as_str()).unwrap(),
            other => panic!("{other:?}"),
        };
        if info.active && info.status == ReleaseStatus::Good {
            break;
        }
        assert!(Instant::now() < end, "the activation never completed: {info:?}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    sz.shutdown().await;
}

/// A failure after the answer went out (the drain was slow, then the switch failed) cannot be an error answer:
/// it is reported through the outcome file and `ReleaseRolledBack`, and mlcd is let go again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failure_after_the_request_was_accepted_is_reported_through_events() {
    use std::os::unix::fs::PermissionsExt;
    let mut h = Home::new();
    let sa = RelSpec::new("1.0.0", "A");
    let a = h.release(sa.clone());
    let b = h.release(RelSpec::new("2.0.0", "B"));
    h.current(&a);
    let (_mlcd, sz) = sz_with_slow_drain(&h, &sa, Duration::from_millis(1_800)).await;
    let mut events = sz.subscribe();

    sz.request(SzRequest::ActivateRelease { id: b.to_string(), drain_ms: 60_000 }).await.expect("accepted");
    // While mlcd drains, the releases directory becomes read-only: the switch cannot create its link.
    let root = h.home.join("releases");
    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o555)).unwrap();
    let seen = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            if let Ok(SzEvent::ReleaseRolledBack { from, reason, .. }) = events.recv().await {
                return (from, reason);
            }
        }
    })
    .await;
    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755)).unwrap();
    let (from, reason) = seen.expect("the failure is reported");
    assert_eq!(from, b.as_str());
    assert!(reason.contains("cannot switch") && reason.contains("nothing was changed"), "{reason}");
    assert_eq!(Releases::new(&h.home).current(), Some(a), "nothing was switched");
    sz.shutdown().await;
}
