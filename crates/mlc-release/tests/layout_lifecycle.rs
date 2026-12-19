//! staging -> commit -> list -> switch -> rollback -> prune on a temp home (docs/specs/updates.md §4).

mod layout_common;
use layout_common::*;
use mlc_protocol::subzero::ReleaseStatus;
use mlc_release::ReleaseError;
use mlc_release::layout::{Releases, Source, current_bin_dir};
use std::fs;
use std::os::unix::fs::PermissionsExt;

const A: &str = "0.1.0+aaaaaaaaaaaa";
const B: &str = "0.2.0+bbbbbbbbbbbb";
const C: &str = "0.3.0+cccccccccccc";

#[test]
fn empty_home_has_no_releases() {
    let fx = Fx::new();
    assert!(fx.rel.list().expect("list").is_empty());
    assert_eq!(fx.rel.current(), None);
    assert_eq!(fx.rel.previous(), None);
    assert_eq!(current_bin_dir(fx.home.path()), None);
    assert_eq!(fx.rel.prune(3).expect("prune"), 0);
    assert!(matches!(fx.rel.get(&id(A)), Err(ReleaseError::NotFound(_))));
}

#[test]
fn full_lifecycle() {
    let fx = Fx::new();
    let a = commit_ok(&fx, "0.1.0", "aaaaaaaaaaaa", "a");
    assert_eq!(a.id, A);
    assert_eq!(a.status, ReleaseStatus::Staged);
    assert!(a.signed && !a.active && !a.previous);
    assert_eq!(a.channel, "stable");
    commit_ok(&fx, "0.2.0", "bbbbbbbbbbbb", "b");
    assert_eq!(fx.rel.list().expect("list").len(), 2);
    assert_eq!(fx.rel.current(), None, "commit never switches current");
    assert_eq!(current_bin_dir(fx.home.path()), None);

    let _lock = fx.rel.lock().expect("lock");
    assert_eq!(fx.rel.switch_current(&id(A)).expect("switch"), None);
    assert_eq!(fx.rel.current(), Some(id(A)));
    assert_eq!(fx.rel.previous(), None);
    let bin = current_bin_dir(fx.home.path()).expect("installed mode");
    assert_eq!(bin, fx.rel.root().join("current").join("bin"));
    assert!(bin.join("mlcd").is_file());

    assert_eq!(fx.rel.switch_current(&id(B)).expect("switch"), Some(id(A)));
    assert_eq!((fx.rel.current(), fx.rel.previous()), (Some(id(B)), Some(id(A))));
    // The links are relative, so the whole data dir can move.
    assert_eq!(fs::read_link(fx.rel.root().join("current")).expect("link").to_str(), Some(B));
    let list = fx.rel.list().expect("list");
    let flags: Vec<(&str, bool, bool)> = list.iter().map(|r| (r.id.as_str(), r.active, r.previous)).collect();
    assert!(flags.contains(&(B, true, false)) && flags.contains(&(A, false, true)), "{flags:?}");

    // Switching to the id that is already current changes nothing.
    assert_eq!(fx.rel.switch_current(&id(B)).expect("switch"), Some(id(A)));
    assert_eq!((fx.rel.current(), fx.rel.previous()), (Some(id(B)), Some(id(A))));

    assert_eq!(fx.rel.rollback().expect("rollback"), (id(B), id(A)));
    assert_eq!((fx.rel.current(), fx.rel.previous()), (Some(id(A)), Some(id(B))));
    // Rolling back twice goes forward again: the links swap.
    assert_eq!(fx.rel.rollback().expect("rollback"), (id(A), id(B)));
    assert_eq!(fx.rel.current(), Some(id(B)));
}

#[test]
fn rollback_needs_a_previous_release() {
    let fx = Fx::new();
    commit_ok(&fx, "0.1.0", "aaaaaaaaaaaa", "a");
    assert!(fx.rel.rollback().is_err(), "nothing installed as current");
    fx.rel.switch_current(&id(A)).expect("switch");
    let err = fx.rel.rollback().expect_err("no previous");
    assert!(err.to_string().contains("previous"), "{err}");
    assert_eq!(fx.rel.current(), Some(id(A)), "a refused rollback changes nothing");
}

#[test]
fn switch_refuses_an_id_that_is_not_installed() {
    let fx = Fx::new();
    commit_ok(&fx, "0.1.0", "aaaaaaaaaaaa", "a");
    fx.rel.switch_current(&id(A)).expect("switch");
    assert!(matches!(fx.rel.switch_current(&id(B)), Err(ReleaseError::NotFound(_))));
    assert_eq!(fx.rel.current(), Some(id(A)));
    assert_eq!(fx.rel.previous(), None);
}

#[test]
fn prune_keeps_newest_current_and_previous() {
    let fx = Fx::new();
    for (v, c, t) in [("0.1.0", "aaaaaaaaaaaa", "a"), ("0.2.0", "bbbbbbbbbbbb", "b"), ("0.3.0", "cccccccccccc", "c"), ("0.4.0", "dddddddddddd", "d"), ("0.5.0", "eeeeeeeeeeee", "e")] {
        commit_ok(&fx, v, c, t);
        // installed_ms has millisecond resolution: keep the order unambiguous.
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let a = id("0.1.0+aaaaaaaaaaaa");
    let b = id("0.2.0+bbbbbbbbbbbb");
    fx.rel.switch_current(&a).expect("switch");
    fx.rel.switch_current(&b).expect("switch"); // current b, previous a
    let list = fx.rel.list().expect("list");
    assert_eq!(list.first().map(|r| r.version.as_str()), Some("0.5.0"), "newest first");

    // keep 1 newest (e) + current (b) + previous (a); c and d go.
    assert_eq!(fx.rel.prune(1).expect("prune"), 2);
    let left: Vec<String> = fx.rel.list().expect("list").into_iter().map(|r| r.version).collect();
    assert_eq!(left, ["0.5.0", "0.2.0", "0.1.0"]);
    assert_eq!(fx.rel.current(), Some(b));
    assert_eq!(fx.rel.previous(), Some(a));
    assert!(names(fx.rel.root()).iter().all(|n| !n.starts_with(".removing")), "{:?}", names(fx.rel.root()));
    // prune(0) still never touches current and previous.
    assert_eq!(fx.rel.prune(0).expect("prune"), 1);
    assert_eq!(fx.rel.list().expect("list").len(), 2);
    assert_eq!(fx.rel.prune(0).expect("prune"), 0);
}

#[test]
fn committed_releases_are_read_only_and_prune_can_still_delete_them() {
    let fx = Fx::new();
    commit_ok(&fx, "0.1.0", "aaaaaaaaaaaa", "a");
    let dir = fx.rel.dir(&id(A));
    for n in ["mlcd", "mlc", "malachite", "malachite-ui", "subzero"] {
        assert_eq!(mode(&dir.join("bin").join(n)), 0o555, "{n}");
    }
    assert_eq!(mode(&dir.join("assets/defaults/widgets/hello.kdl")), 0o444);
    for f in ["release.json", "release.json.sig", "meta.json"] {
        assert_eq!(mode(&dir.join(f)), 0o444, "{f}");
    }
    for d in ["", "bin", "assets", "assets/defaults", "assets/defaults/widgets"] {
        assert_eq!(mode(&dir.join(d)), 0o555, "dir {d:?}");
    }
    assert!(fs::write(dir.join("bin/mlcd"), b"x").is_err(), "not writable");
    assert!(fs::write(dir.join("bin/new"), b"x").is_err(), "not creatable");
    // Releases are never left in a state the user cannot delete.
    commit_ok(&fx, "0.2.0", "bbbbbbbbbbbb", "b");
    assert_eq!(fx.rel.prune(1).expect("prune"), 1);
    assert!(!dir.exists());
}

#[test]
fn set_status_works_on_a_read_only_release_and_records_activation() {
    let fx = Fx::new();
    commit_ok(&fx, "0.1.0", "aaaaaaaaaaaa", "a");
    let dir = fx.rel.dir(&id(A));
    assert_eq!(fx.rel.get(&id(A)).expect("get").activated_ms, None);
    let before = std::time::SystemTime::now();
    fx.rel.set_status(&id(A), ReleaseStatus::Active).expect("status");
    let r = fx.rel.get(&id(A)).expect("get");
    assert_eq!(r.status, ReleaseStatus::Active);
    let at = r.activated_ms.expect("activated_ms");
    let before_ms = before.duration_since(std::time::UNIX_EPOCH).expect("time").as_millis() as u64;
    assert!(at + 2_000 >= before_ms, "activated_ms is now-ish");
    fx.rel.set_status(&id(A), ReleaseStatus::Good).expect("status");
    let r = fx.rel.get(&id(A)).expect("get");
    assert_eq!((r.status, r.activated_ms), (ReleaseStatus::Good, Some(at)), "Good keeps the activation time");
    fx.rel.set_status(&id(A), ReleaseStatus::Bad).expect("status");
    assert_eq!(fx.rel.get(&id(A)).expect("get").status, ReleaseStatus::Bad);
    // Directory and file are read-only again and no temporary file is left.
    assert_eq!(mode(&dir), 0o555);
    assert_eq!(mode(&dir.join("meta.json")), 0o444);
    assert_eq!(names(&dir), ["assets", "bin", "meta.json", "release.json", "release.json.sig"]);
    assert!(matches!(fx.rel.set_status(&id(B), ReleaseStatus::Good), Err(ReleaseError::NotFound(_))));
    // A reverify still passes: metadata edits are not artifact edits.
    fx.rel.reverify(&id(A)).expect("reverify");
}

#[test]
fn recommitting_identical_content_is_idempotent_and_keeps_history() {
    let fx = Fx::new();
    commit_ok(&fx, "0.1.0", "aaaaaaaaaaaa", "a");
    fx.rel.set_status(&id(A), ReleaseStatus::Good).expect("status");
    let again = commit_ok(&fx, "0.1.0", "aaaaaaaaaaaa", "a");
    assert_eq!(again.status, ReleaseStatus::Good, "the installed release is kept as it is");
    assert_eq!(fx.rel.list().expect("list").len(), 1);
    assert!(names(fx.rel.root()).iter().all(|n| !n.starts_with(".staging")), "staging copy is removed: {:?}", names(fx.rel.root()));
}

#[test]
fn recommitting_different_content_is_refused_and_leaves_the_install_alone() {
    let fx = Fx::new();
    commit_ok(&fx, "0.1.0", "aaaaaaaaaaaa", "a");
    let files = Files::new("DIFFERENT", &[]);
    let (staging, m, bytes) = stage(&fx, &files, "0.1.0", "aaaaaaaaaaaa");
    let err = staging.commit(&fx.rel, &m, &bytes, SIG, Source::Signed { keyids: vec!["k".into()] }).expect_err("refused");
    assert!(err.to_string().contains("different content"), "{err}");
    fx.rel.reverify(&id(A)).expect("the installed release is untouched");
    assert!(fs::read(fx.rel.dir(&id(A)).join("bin/mlcd")).expect("read").ends_with(b" a\n"));
    assert_eq!(names(fx.rel.root()), ["0.1.0+aaaaaaaaaaaa"], "no staging left");
}

#[test]
fn extra_files_in_staging_are_removed_and_never_installed() {
    let fx = Fx::new();
    let files = Files::new("a", &[]);
    let (staging, m, bytes) = stage(&fx, &files, "0.1.0", "aaaaaaaaaaaa");
    fs::write(staging.dir().join("bin/extra"), b"smuggled").expect("write");
    fs::write(staging.dir().join("stray.txt"), b"x").expect("write");
    fs::create_dir_all(staging.dir().join("evil/deeper")).expect("mkdir");
    fs::write(staging.dir().join("evil/deeper/f"), b"x").expect("write");
    fs::write(staging.dir().join("release.json"), b"forged").expect("write");
    staging.commit(&fx.rel, &m, &bytes, SIG, Source::Signed { keyids: vec!["k".into()] }).expect("commit");
    let dir = fx.rel.dir(&id(A));
    assert_eq!(names(&dir), ["bin", "meta.json", "release.json", "release.json.sig"]);
    assert_eq!(names(&dir.join("bin")), ["malachite", "malachite-ui", "mlc", "mlcd", "subzero"]);
    assert_eq!(fs::read(dir.join("release.json")).expect("read"), bytes, "the audited bytes are the verified bytes");
    assert_eq!(fs::read(dir.join("release.json.sig")).expect("read"), SIG);
    fx.rel.reverify(&id(A)).expect("reverify");
}

#[test]
fn meta_json_records_the_source() {
    let fx = Fx::new();
    commit_ok(&fx, "0.1.0", "aaaaaaaaaaaa", "a");
    let meta: serde_json::Value = serde_json::from_slice(&fs::read(fx.rel.dir(&id(A)).join("meta.json")).expect("read")).expect("json");
    assert_eq!(meta["id"], A);
    assert_eq!(meta["status"], "staged");
    assert_eq!(meta["source"]["signed"]["keyids"][0], "0123456789abcdef");
    assert!(meta["installed_ms"].as_u64().unwrap_or(0) > 0);
}

#[test]
fn list_skips_junk_staging_and_unreadable_releases() {
    let fx = Fx::new();
    commit_ok(&fx, "0.1.0", "aaaaaaaaaaaa", "a");
    commit_ok(&fx, "0.2.0", "bbbbbbbbbbbb", "b");
    let root = fx.rel.root();
    fs::write(root.join("README"), b"hello").expect("junk file");
    fs::create_dir(root.join("not a release id")).expect("junk dir");
    fs::create_dir(root.join(".staging-0.9.0+zzzzzzzzzzzz-1")).expect("staging");
    fs::create_dir(root.join("0.7.0+ffffffffffff")).expect("empty release dir without meta");
    // Corrupt meta.json of B.
    force_write(&fx.rel.dir(&id(B)).join("meta.json"), b"{ this is not json");
    // A meta.json that names another release.
    commit_ok(&fx, "0.3.0", "cccccccccccc", "c");
    force_write(&fx.rel.dir(&id(C)).join("meta.json"), format!(r#"{{"id":"{A}","status":"staged","installed_ms":1,"source":{{"local":{{"dir":"x"}}}}}}"#).as_bytes());
    let list = fx.rel.list().expect("list never fails on junk");
    assert_eq!(list.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(), [A]);
    // prune removes the one it understands (keep 0, not current) and leaves what it cannot read alone.
    assert_eq!(fx.rel.prune(0).expect("prune"), 1);
    assert!(!fx.rel.dir(&id(A)).exists());
    assert!(fx.rel.dir(&id(B)).exists() && fx.rel.dir(&id(C)).exists());
    assert!(fx.rel.root().join("README").exists() && fx.rel.root().join("0.7.0+ffffffffffff").exists());
}

#[test]
fn list_is_newest_first() {
    let fx = Fx::new();
    commit_ok(&fx, "0.1.0", "aaaaaaaaaaaa", "a");
    std::thread::sleep(std::time::Duration::from_millis(5));
    commit_ok(&fx, "0.9.0", "bbbbbbbbbbbb", "b");
    std::thread::sleep(std::time::Duration::from_millis(5));
    commit_ok(&fx, "0.5.0", "cccccccccccc", "c");
    let v: Vec<String> = fx.rel.list().expect("list").into_iter().map(|r| r.version).collect();
    assert_eq!(v, ["0.5.0", "0.9.0", "0.1.0"], "by install time, not by version");
}

#[test]
fn commit_refuses_inconsistent_manifest_bytes_and_wrong_id() {
    let fx = Fx::new();
    let files = Files::new("a", &[]);
    // Bytes that are not the manifest being installed.
    let (staging, m, _) = stage(&fx, &files, "0.1.0", "aaaaaaaaaaaa");
    let other = files.manifest("0.1.1", "aaaaaaaaaaaa");
    let wrong = serde_json::to_vec(&other).expect("json");
    assert!(staging.commit(&fx.rel, &m, &wrong, SIG, Source::Signed { keyids: vec!["k".into()] }).is_err());
    // Garbage bytes.
    let (staging, m, _) = stage(&fx, &files, "0.1.0", "aaaaaaaaaaaa");
    assert!(staging.commit(&fx.rel, &m, b"\xff\xfe not json", SIG, Source::Signed { keyids: vec!["k".into()] }).is_err());
    // A staging for one release used with the manifest of another.
    let id_b = id(B);
    let staging = fx.rel.begin_staging(&id_b).expect("staging");
    files.write_into(staging.dir());
    let m = files.manifest("0.1.0", "aaaaaaaaaaaa");
    let bytes = serde_json::to_vec_pretty(&m).expect("json");
    assert!(staging.commit(&fx.rel, &m, &bytes, SIG, Source::Signed { keyids: vec!["k".into()] }).is_err());
    // A signed release without a signature file.
    let (staging, m, bytes) = stage(&fx, &files, "0.1.0", "aaaaaaaaaaaa");
    assert!(staging.commit(&fx.rel, &m, &bytes, b"", Source::Signed { keyids: vec!["k".into()] }).is_err());
    // A local release with one.
    let (staging, m, bytes) = stage(&fx, &files, "0.1.0", "aaaaaaaaaaaa");
    assert!(staging.commit(&fx.rel, &m, &bytes, SIG, Source::Local { dir: "/x".into() }).is_err());
    assert_eq!(names(fx.rel.root()), Vec::<String>::new(), "every refusal cleaned up after itself");
}

#[test]
fn an_artifact_cannot_take_the_name_of_a_release_file() {
    let fx = Fx::new();
    let files = Files::new("a", &[("meta.json", b"{}")]);
    let (staging, m, bytes) = stage(&fx, &files, "0.1.0", "aaaaaaaaaaaa");
    let err = staging.commit(&fx.rel, &m, &bytes, SIG, Source::Signed { keyids: vec!["k".into()] }).expect_err("refused");
    // Refused either by manifest validation or by commit itself; both are fail-closed.
    assert!(matches!(err, ReleaseError::BadPath(_) | ReleaseError::BadManifest(_)), "{err}");
    assert_eq!(names(fx.rel.root()), Vec::<String>::new());
}

#[test]
fn executable_assets_keep_their_execute_bit() {
    let fx = Fx::new();
    let files = Files::new("a", &[("assets/tools/run.sh", b"#!/bin/sh\n"), ("assets/data.txt", b"data")]);
    let mut m = files.manifest("0.1.0", "aaaaaaaaaaaa");
    for a in &mut m.artifacts {
        if a.path == "assets/tools/run.sh" {
            a.mode = 0o755;
        }
    }
    let staging = fx.rel.begin_staging(&m.id().expect("id")).expect("staging");
    files.write_into(staging.dir());
    let bytes = serde_json::to_vec_pretty(&m).expect("json");
    staging.commit(&fx.rel, &m, &bytes, SIG, Source::Signed { keyids: vec!["k".into()] }).expect("commit");
    let dir = fx.rel.dir(&id(A));
    assert_eq!(mode(&dir.join("assets/tools/run.sh")), 0o555);
    assert_eq!(mode(&dir.join("assets/data.txt")), 0o444);
    assert_eq!(fs::metadata(dir.join("assets/data.txt")).expect("meta").permissions().mode() & 0o222, 0);
}

#[test]
fn staging_directory_is_private_and_dropped_without_commit() {
    let fx = Fx::new();
    let staging = fx.rel.begin_staging(&id(A)).expect("staging");
    let dir = staging.dir().to_path_buf();
    assert_eq!(mode(&dir), 0o700);
    assert_eq!(mode(fx.rel.root()), 0o700);
    assert!(dir.file_name().and_then(|n| n.to_str()).is_some_and(|n| n == format!(".staging-{A}-{}", std::process::id())));
    fs::create_dir_all(dir.join("bin")).expect("mkdir");
    fs::write(dir.join("bin/x"), b"partial download").expect("write");
    drop(staging);
    assert!(!dir.exists(), "an abandoned staging is removed");
}

#[test]
fn begin_staging_replaces_a_stale_directory_of_the_same_name_but_not_a_live_one() {
    let fx = Fx::new();
    let stale = fx.rel.root().join(format!(".staging-{A}-{}", std::process::id()));
    fs::create_dir_all(stale.join("old")).expect("mkdir");
    fs::write(stale.join("old/leftover"), b"x").expect("write");
    let s = fx.rel.begin_staging(&id(A)).expect("replaces the stale one");
    assert!(!s.dir().join("old").exists());
    // The same name while the first is alive: refused, not wiped.
    fs::write(s.dir().join("keep"), b"x").expect("write");
    assert!(matches!(fx.rel.begin_staging(&id(A)), Err(ReleaseError::Locked)));
    assert!(s.dir().join("keep").exists());
    drop(s);
    assert!(fx.rel.begin_staging(&id(A)).is_ok());
}

#[test]
fn lock_is_exclusive_between_handles_and_released_on_drop() {
    let fx = Fx::new();
    let first = fx.rel.lock().expect("lock");
    assert!(matches!(fx.rel.lock(), Err(ReleaseError::Locked)));
    assert!(matches!(Releases::new(fx.home.path()).lock(), Err(ReleaseError::Locked)));
    assert_eq!(mode(&fx.rel.root().join(".lock")) & 0o077, 0, "private lock file");
    drop(first);
    let _second = fx.rel.lock().expect("lock after release");
}

#[test]
fn lock_is_exclusive_across_processes() {
    use std::io::{BufRead, BufReader};
    use std::process::{Command, Stdio};
    let fx = Fx::new();
    let exe = std::env::current_exe().expect("exe");
    let mut child = Command::new(exe)
        .args(["--exact", "child_holds_the_lock", "--ignored", "--nocapture", "--test-threads=1"])
        .env("MLC_TEST_LOCK_HOME", fx.home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn");
    let mut out = BufReader::new(child.stdout.take().expect("stdout"));
    let mut line = String::new();
    loop {
        line.clear();
        assert!(out.read_line(&mut line).expect("read") > 0, "child exited before locking");
        if line.contains("LOCKED") {
            break;
        }
    }
    assert!(matches!(fx.rel.lock(), Err(ReleaseError::Locked)));
    drop(child.stdin.take()); // EOF: the child lets go and exits
    assert!(child.wait().expect("wait").success());
    fx.rel.lock().expect("free once the holder is gone");
}

/// Only does something when the parent test starts it.
#[test]
#[ignore = "helper process for lock_is_exclusive_across_processes"]
fn child_holds_the_lock() {
    use std::io::Read;
    let Some(home) = std::env::var_os("MLC_TEST_LOCK_HOME") else { return };
    let rel = Releases::new(std::path::Path::new(&home));
    let _lock = rel.lock().expect("child lock");
    println!("LOCKED");
    let mut sink = Vec::new();
    let _ = std::io::stdin().read_to_end(&mut sink);
}

#[test]
fn committing_an_installed_release_again_repairs_a_damaged_copy_but_refuses_a_real_conflict() {
    let fx = Fx::new();
    let first = commit_ok(&fx, "0.1.0", "aaaaaaaaaaaa", "a");
    let rid = id(&first.id);
    force_write(&fx.rel.dir(&rid).join("bin/mlcd"), b"rotten");
    assert!(fx.rel.reverify(&rid).is_err());
    commit_ok(&fx, "0.1.0", "aaaaaaaaaaaa", "a");
    fx.rel.reverify(&rid).expect("replaced by the verified copy");

    // Same id, different (intact) content is a maintainer mistake, not damage.
    let files = Files::new("other", &[("assets/defaults/widgets/hello.kdl", b"widget { }\n")]);
    let (staging, m, bytes) = stage(&fx, &files, "0.1.0", "aaaaaaaaaaaa");
    let err = staging.commit(&fx.rel, &m, &bytes, SIG, Source::Signed { keyids: vec!["0123456789abcdef".into()] }).expect_err("conflict");
    assert!(err.to_string().contains("different content"), "{err}");
    fx.rel.reverify(&rid).expect("untouched");
}

#[test]
fn remove_deletes_a_release_but_never_current_or_previous() {
    let fx = Fx::new();
    let (a, b, c) = (commit_ok(&fx, "0.1.0", "aaaaaaaaaaaa", "a"), commit_ok(&fx, "0.2.0", "bbbbbbbbbbbb", "b"), commit_ok(&fx, "0.3.0", "cccccccccccc", "c"));
    fx.rel.switch_current(&id(&a.id)).expect("switch");
    fx.rel.switch_current(&id(&b.id)).expect("switch");
    assert!(fx.rel.remove(&id(&a.id)).is_err(), "previous");
    assert!(fx.rel.remove(&id(&b.id)).is_err(), "current");
    fx.rel.remove(&id(&c.id)).expect("remove");
    fx.rel.remove(&id(&c.id)).expect("removing what is gone is fine");
    assert!(!fx.rel.dir(&id(&c.id)).exists());
    assert!(!names(fx.rel.root()).iter().any(|n| n.starts_with(".removing-")));
}

#[test]
fn prune_staging_removes_only_old_unlocked_staging_directories() {
    let fx = Fx::new();
    commit_ok(&fx, "0.1.0", "aaaaaaaaaaaa", "a");
    let root = fx.rel.root().to_path_buf();
    let old = root.join(".staging-0.2.0+bbbbbbbbbbbb-424242");
    let fresh = root.join(".staging-0.3.0+cccccccccccc-424243");
    for d in [&old, &fresh] {
        fs::create_dir_all(d.join("bin")).expect("mkdir");
        fs::write(d.join("bin/mlcd"), b"half").expect("write");
        fs::write(d.join(".staging.lock"), b"").expect("lock file");
    }
    let leftover = root.join(".removing-0.0.1+dddddddddddd-1");
    fs::create_dir_all(&leftover).expect("mkdir");
    make_old(&old, 3 * 3600);
    assert_eq!(fx.rel.prune_staging().expect("prune"), 1);
    assert!(!old.exists() && fresh.exists() && !leftover.exists());
    assert_eq!(fx.rel.list().expect("list").len(), 1, "installed releases are not touched");
}

fn make_old(path: &std::path::Path, secs_ago: i64) {
    use std::os::unix::ffi::OsStrExt;
    let when = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).expect("clock").as_secs() as i64 - secs_ago;
    let times = [libc::timeval { tv_sec: when, tv_usec: 0 }, libc::timeval { tv_sec: when, tv_usec: 0 }];
    let c = std::ffi::CString::new(path.as_os_str().as_bytes()).expect("path");
    // SAFETY: `c` is a valid NUL-terminated path and `times` holds the two timevals utimes reads.
    assert_eq!(unsafe { libc::utimes(c.as_ptr(), times.as_ptr()) }, 0);
}
