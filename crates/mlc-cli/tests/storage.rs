//! `mlc storage` against a fake mlcd on a temp socket: it waits for the look that runs, shows a list before anything
//! goes, and removes exactly that list.

use mlc_protocol::storage::*;
use mlc_protocol::wire::{read_frame, write_frame};
use mlc_protocol::*;
use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::{UnixListener, UnixStream};

type Asked = Arc<Mutex<Vec<Request>>>;

fn status(done: bool) -> StorageStatus {
    StorageStatus {
        data_dir: "/data".into(),
        counted_ms: done.then_some(1),
        counting: (!done).then_some(StorageCounting { since_ms: 1, files: 5 }),
        bytes: if done { 3_000_000_000 } else { 1_000_000 },
        kinds: vec![KindSize { kind: StorageKind::Builds, bytes: 3_000_000_000, files: 9, counting: !done }],
        ..Default::default()
    }
}

fn plan() -> CleanPlan {
    let item = CleanItem {
        id: 1,
        what: CleanWhat::Builds,
        category: None,
        agent: None,
        owner: "@a in Demo".into(),
        path: "/data/target".into(),
        name: "target".into(),
        bytes: 2_000_000_000,
        files: 3,
        again: "The next build makes it again.".into(),
        last_active_ms: None,
    };
    CleanPlan { id: "the-list".into(), made_ms: now_ms(), bytes: 2_000_000_000, items: vec![item], kept: vec![] }
}

async fn serve(stream: UnixStream, asked: Asked, old: bool) {
    let (mut rd, mut wr) = stream.into_split();
    while let Ok(Some(f)) = read_frame::<_, ClientFrame>(&mut rd).await {
        let mut then = None;
        let result = match f.request.clone() {
            Request::Hello { .. } => {
                let mut build = build::current("mlcd");
                build.caps.retain(|c| !old || c != build::caps::STORAGE_V1);
                Ok(Response::Hello { protocol_version: PROTOCOL_VERSION, daemon_version: "fake".into(), build: Some(build) })
            }
            Request::Subscribe { .. } => Ok(Response::Ok),
            Request::Storage { .. } => {
                then = Some(Event::StorageChanged(status(true)));
                Ok(Response::Storage(status(false)))
            }
            Request::PlanCleaning { .. } => Ok(Response::CleanPlan(plan())),
            Request::CleanStorage { .. } => Ok(Response::Cleaned(CleanReport { finished_ms: 1, bytes: 2_000_000_000, removed: 1, kept: vec![], by_itself: false })),
            _ => Err(RpcError::bad_request("not in the fake")),
        };
        asked.lock().unwrap().push(f.request);
        if write_frame(&mut wr, &ServerFrame::Response { id: f.id, result }).await.is_err() {
            break;
        }
        if let Some(event) = then {
            let _ = write_frame(&mut wr, &ServerFrame::Event { event }).await;
        }
    }
}

/// `mlc` insists on a sub-zero: this one only says hello.
async fn hello(stream: UnixStream) {
    use mlc_protocol::subzero::*;
    let (mut rd, mut wr) = stream.into_split();
    while let Ok(Some(f)) = read_frame::<_, SzClientFrame>(&mut rd).await {
        let hello = SzResponse::Hello { protocol_version: SUBZERO_PROTOCOL_VERSION, version: "fake".into(), build: None };
        let _ = write_frame(&mut wr, &SzServerFrame::Response { id: f.id, result: Ok(hello) }).await;
    }
}

fn start(dir: &Path, old: bool) -> Asked {
    let asked = Asked::default();
    let (sz, mlcd) = (UnixListener::bind(dir.join("sz.sock")).unwrap(), UnixListener::bind(dir.join("mlcd.sock")).unwrap());
    let a = asked.clone();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                Ok((s, _)) = sz.accept() => { tokio::spawn(hello(s)); }
                Ok((s, _)) = mlcd.accept() => { tokio::spawn(serve(s, a.clone(), old)); }
            }
        }
    });
    asked
}

async fn mlc(dir: &Path, args: &[&str]) -> (i32, String, String) {
    let mut c = tokio::process::Command::new(env!("CARGO_BIN_EXE_mlc"));
    c.env("MLC_HOME", dir).env("HOME", dir).env("NO_COLOR", "1").env("MLC_SUBZERO", "inproc").env("MLC_SUBZERO_SOCKET", dir.join("sz.sock"));
    c.env_remove("MLC_SOCKET").env_remove("MLC_AGENT_ID").arg("--socket").arg(dir.join("mlcd.sock")).arg("--no-autostart").args(args);
    let o = tokio::time::timeout(Duration::from_secs(60), c.stdin(Stdio::null()).kill_on_drop(true).output()).await.expect("mlc timed out").unwrap();
    (o.status.code().unwrap_or(-1), String::from_utf8_lossy(&o.stdout).into_owned(), String::from_utf8_lossy(&o.stderr).into_owned())
}

fn cleaned(asked: &Asked) -> Vec<String> {
    asked.lock().unwrap().iter().filter_map(|r| if let Request::CleanStorage { plan, .. } = r { Some(plan.clone()) } else { None }).collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_numbers_are_shown_when_the_look_is_over() {
    let dir = tempfile::tempdir().unwrap();
    start(dir.path(), false);
    let (code, out, err) = mlc(dir.path(), &["storage"]).await;
    assert_eq!(code, 0, "{out}{err}");
    assert!(out.contains("Malachite  3.00 GB in /data") && out.contains("Builds and dependencies"), "{out}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nothing_goes_without_a_yes_and_then_only_the_list_that_was_shown() {
    let dir = tempfile::tempdir().unwrap();
    let asked = start(dir.path(), false);
    let (code, out, err) = mlc(dir.path(), &["storage", "clean", "--builds", "--dry-run"]).await;
    assert!(code == 0 && out.contains("2.00 GB  @a in Demo  target"), "{out}{err}");
    // Nobody is there to say yes.
    let (code, out, _) = mlc(dir.path(), &["storage", "clean", "--builds"]).await;
    assert!(code != 0 && out.contains("@a in Demo"), "{out}");
    assert!(cleaned(&asked).is_empty());

    let (code, out, err) = mlc(dir.path(), &["storage", "clean", "--builds", "--yes"]).await;
    assert!(code == 0 && out.contains("@a in Demo") && out.contains("1 thing removed, 2.00 GB freed"), "{out}{err}");
    assert_eq!(cleaned(&asked), ["the-list"]);
    let builds_only = |r: &Request| matches!(r, Request::PlanCleaning { what, agents } if what[..] == [CleanWhat::Builds] && agents.is_empty());
    assert_eq!(asked.lock().unwrap().iter().filter(|r| builds_only(r)).count(), 3);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_older_mlcd_is_not_asked() {
    let dir = tempfile::tempdir().unwrap();
    let asked = start(dir.path(), true);
    let (code, _, err) = mlc(dir.path(), &["storage"]).await;
    assert!(code != 0 && err.contains("disk space and cleaning"), "{err}");
    assert!(!asked.lock().unwrap().iter().any(|r| matches!(r, Request::Storage { .. })));
}
