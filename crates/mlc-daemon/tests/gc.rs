//! VCS garbage collection through the daemon: `VcsGc` (dry run + sweep),
//! `VcsFsck`, `VcsGcRecover` errors and the `GcFinished` event.

use mlc_client::Client;
use mlc_daemon::{Daemon, DaemonConfig};
use mlc_protocol::*;
use std::sync::Arc;
use std::time::Duration;

const WAIT: Duration = Duration::from_secs(30);

#[tokio::test]
async fn gc_fsck_and_recover_via_rpc() {
    let home = tempfile::Builder::new().prefix("mlcgc").tempdir().unwrap();
    // SAFETY: single-test binary; set before the daemon starts.
    unsafe { std::env::set_var("MLC_HOME", home.path()) };
    let project = home.path().join("proj");
    std::fs::create_dir_all(project.join("src")).unwrap();
    std::fs::write(project.join("src/lib.rs"), "pub fn f() -> u32 { 1 }\n").unwrap();
    std::fs::write(project.join("README.md"), "# gc\n").unwrap();

    let mut cfg = DaemonConfig::with_data_dir(home.path().join("h"));
    cfg.token_store = Some(Arc::new(mlc_auth::MemoryTokenStore::new()));
    cfg.index_watch = false;
    cfg.sandbox = false;
    cfg.allow_network = false;
    cfg.claude_binary = Some(home.path().join("no-claude-here"));
    let d = Daemon::start(cfg).await.expect("daemon starts");
    let c = Client::connect(d.socket_path(), "gc-test").await.unwrap();
    c.call(Request::Subscribe { category: None }).await.unwrap();
    let mut events = c.events();

    let Response::Category(cat) = c.call(Request::CreateCategory { name: "gc".into(), root: project.clone() }).await.unwrap() else {
        panic!("category")
    };

    // Dry run: report only, no event.
    let Response::Gc(dry) = c.call(Request::VcsGc { category: cat.id, dry_run: true, aggressive: false }).await.unwrap() else {
        panic!("gc report")
    };
    assert!(dry.dry_run);
    assert!(dry.objects > 0, "the imported project is in the store: {dry:?}");
    assert_eq!(dry.missing, 0);

    // Sweep: publishes GcFinished.
    let Response::Gc(r) = c.call(Request::VcsGc { category: cat.id, dry_run: false, aggressive: true }).await.unwrap() else {
        panic!("gc report")
    };
    assert!(!r.dry_run);
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        let ev = tokio::time::timeout_at(deadline, events.recv()).await.expect("GcFinished in time").unwrap();
        if let Event::GcFinished { category, report } = ev {
            assert_eq!(category, cat.id);
            assert_eq!(report.cycle, r.cycle);
            break;
        }
    }

    // Everything reachable is intact after the sweep.
    let Response::Fsck(f) = c.call(Request::VcsFsck { category: cat.id }).await.unwrap() else { panic!("fsck") };
    assert!(f.reachable > 0);
    assert_eq!(f.reachable, f.verified);
    assert!(f.missing.is_empty() && f.corrupt.is_empty(), "{f:?}");

    // Recover: bad ids are rejected, unknown ones are not found.
    let e = c.call(Request::VcsGcRecover { category: cat.id, id: "nope".into() }).await.unwrap_err();
    assert!(e.to_string().contains("not an object id"), "{e}");
    let e = c.call(Request::VcsGcRecover { category: cat.id, id: "ab".repeat(32) }).await;
    assert!(e.is_err(), "an id that was never stored cannot be recovered");

    d.shutdown().await;
}
