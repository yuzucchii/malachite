//! Adversarial review 3: a FIFO planted where the code expects a file hangs it forever.
//!
//! `verify_artifact_file`, `state.rs` and the feed readers open with `O_NONBLOCK` (and have tests for it).
//! `layout::read_bounded` (used by `Releases::list`, `get`, `reverify`, `prune`) and `managed::read_optional`
//! (used by mlcd at start, for `routing.toml` and `agents/chordinator.md`) open with `O_NOFOLLOW` only, and
//! `open(2)` of a FIFO that has no writer blocks. A blocked `list()` stops sub-zero's `ListReleases` and
//! `mlc update status`; a blocked `sync_file` stops mlcd from starting, on every start, until the FIFO is removed.
//! Needs the user's rights to plant it, so this is a local denial of service, not a remote one.

mod layout_common;

use layout_common::{Fx, commit_ok};
use mlc_release::managed::Managed;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::sync::mpsc;
use std::time::Duration;

fn mkfifo(path: &Path) {
    let c = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
    // SAFETY: `c` is a valid NUL-terminated path that outlives the call.
    assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
}

/// Run `f` on a thread; true when it finished within `secs`. A blocked thread is released by opening the FIFO.
fn finishes_within<T: Send + 'static>(fifo: &Path, secs: u64, f: impl FnOnce() -> T + Send + 'static) -> bool {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(f());
    });
    let done = rx.recv_timeout(Duration::from_secs(secs)).is_ok();
    if !done {
        // Unblock the stuck reader so the test process does not leak a thread: a writer completes its open.
        let _ = std::fs::OpenOptions::new().write(true).open(fifo);
    }
    done
}

#[test]
fn a_fifo_in_place_of_meta_json_must_not_hang_the_release_list() {
    let fx = Fx::new();
    let info = commit_ok(&fx, "0.1.0", "aaaaaaaaaaaa", "a");
    let dir = fx.rel.dir(&mlc_release::manifest::ReleaseId::parse(&info.id).unwrap());
    // Same user, so the read-only release can be opened up and its meta.json swapped for a FIFO.
    std::fs::set_permissions(&dir, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let meta = dir.join("meta.json");
    std::fs::remove_file(&meta).unwrap();
    mkfifo(&meta);

    let rel = fx.rel.clone();
    let ok = finishes_within(&meta, 3, move || rel.list());
    assert!(ok, "Releases::list() blocked in open(2) on a FIFO at meta.json (layout::read_bounded lacks O_NONBLOCK)");
}

#[test]
fn a_fifo_in_place_of_a_managed_file_must_not_hang_the_daemon_start() {
    let home = tempfile::tempdir().unwrap();
    let target = home.path().join("routing.toml");
    mkfifo(&target);
    let managed = Managed::new(home.path());
    let t = target.clone();
    let ok = finishes_within(&target, 3, move || managed.sync_file("routing.toml", &t, b"default = 1\n"));
    assert!(ok, "Managed::sync_file blocked in open(2) on a FIFO at the target (managed::read_optional lacks O_NONBLOCK)");
}
