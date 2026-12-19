//! Adversarial review 7: `Managed::sync_file` runs an unbounded line diff on up to 16 MiB.
//!
//! `diffy::merge` is a Myers diff (O(N*D)). The managed files are read whole up to 16 MiB each, and mlcd calls
//! `sync_file` for `routing.toml` and `agents/chordinator.md` while it starts. A user-edited copy that shares
//! nothing with the recorded base (a pasted-over or generated file) makes the merge run for minutes to hours,
//! and mlcd does not come up in the meantime.
//! The target here is only about 1.7 MiB (100 000 short lines); the 16 MiB cap allows 16 times as many lines, which
//! costs roughly 100 times as long.

use mlc_release::managed::Managed;
use std::sync::mpsc;
use std::time::{Duration, Instant};

fn lines(prefix: &str, n: usize) -> String {
    let mut s = String::with_capacity(n * 16);
    for i in 0..n {
        s.push_str(&format!("{prefix}{i}\n"));
    }
    s
}

#[test]
fn a_completely_edited_file_of_under_two_mebibytes_must_not_stall_the_managed_sync() {
    let home = tempfile::tempdir().unwrap();
    let target = home.path().join("agents/chordinator.md");
    std::fs::create_dir_all(target.parent().unwrap()).unwrap();
    let managed = Managed::new(home.path());

    // The shipped default of the last release (recorded as the base) and of this one: one line differs.
    let base = lines("shipped line ", 100_000);
    let mut new_default = base.clone();
    new_default.push_str("added in the new release\n");
    assert_eq!(managed.sync_file("agents/chordinator.md", &target, base.as_bytes()).unwrap(), mlc_release::managed::ManagedOutcome::Installed);

    // The user (or a tool) replaced the whole file: nothing in common with the base.
    std::fs::write(&target, lines("my own text ", 100_000)).unwrap();
    let size = std::fs::metadata(&target).unwrap().len();

    let (tx, rx) = mpsc::channel();
    let t = target.clone();
    let started = Instant::now();
    std::thread::spawn(move || {
        let _ = tx.send(managed.sync_file("agents/chordinator.md", &t, new_default.as_bytes()));
    });
    let finished = rx.recv_timeout(Duration::from_secs(15)).is_ok();
    assert!(
        finished,
        "sync_file on a {size} byte target had not returned after {:?}: diffy::merge is unbounded (the cap is 16 MiB)",
        started.elapsed()
    );
}
