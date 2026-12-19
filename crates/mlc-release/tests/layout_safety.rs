//! Refusals: corrupt artifacts, symlink tricks, switch atomicity, stale staging, reverify (§4, §5.6).

mod layout_common;
use layout_common::*;
use mlc_release::ReleaseError;
use mlc_release::layout::{Source, current_bin_dir};
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

const A: &str = "0.1.0+aaaaaaaaaaaa";
const B: &str = "0.2.0+bbbbbbbbbbbb";

fn signed() -> Source {
    Source::Signed { keyids: vec!["0123456789abcdef".into()] }
}

/// Stage a release, let `tamper` break it, and expect the commit to be refused with nothing left behind.
fn refused(tamper: impl FnOnce(&Path)) -> ReleaseError {
    let fx = Fx::new();
    let files = Files::new("a", &[("assets/defaults/w.kdl", b"widget\n")]);
    let (staging, m, bytes) = stage(&fx, &files, "0.1.0", "aaaaaaaaaaaa");
    tamper(staging.dir());
    let err = staging.commit(&fx.rel, &m, &bytes, SIG, signed()).expect_err("must be refused");
    assert_eq!(names(fx.rel.root()), Vec::<String>::new(), "no release and no staging directory left behind");
    assert_eq!(fx.rel.list().expect("list").len(), 0);
    err
}

#[test]
fn commit_refuses_a_flipped_byte() {
    let err = refused(|d| {
        let p = d.join("bin/mlcd");
        let mut b = fs::read(&p).expect("read");
        b[0] ^= 1;
        fs::write(&p, b).expect("write");
    });
    assert!(matches!(err, ReleaseError::ArtifactMismatch { ref name, .. } if name == "mlcd"), "{err}");
}

#[test]
fn commit_refuses_a_truncated_artifact() {
    let err = refused(|d| fs::write(d.join("bin/mlc"), b"fake").expect("write"));
    assert!(matches!(err, ReleaseError::ArtifactMismatch { ref name, .. } if name == "mlc"), "{err}");
}

#[test]
fn commit_refuses_an_empty_artifact() {
    refused(|d| fs::write(d.join("assets/defaults/w.kdl"), b"").expect("write"));
}

#[test]
fn commit_refuses_an_appended_artifact() {
    refused(|d| {
        let p = d.join("bin/subzero");
        let mut b = fs::read(&p).expect("read");
        b.extend_from_slice(b"trailing");
        fs::write(&p, b).expect("write");
    });
}

#[test]
fn commit_refuses_a_missing_artifact() {
    let err = refused(|d| fs::remove_file(d.join("bin/malachite-ui")).expect("rm"));
    assert!(matches!(err, ReleaseError::ArtifactMismatch { ref name, .. } if name == "malachite-ui"), "{err}");
}

#[test]
fn commit_refuses_a_missing_asset_directory() {
    refused(|d| fs::remove_dir_all(d.join("assets")).expect("rm"));
}

#[test]
fn commit_refuses_an_artifact_that_is_a_symlink_to_correct_bytes() {
    let outside = tempfile::tempdir().expect("tempdir");
    refused(|d| {
        let real = outside.path().join("mlcd");
        fs::rename(d.join("bin/mlcd"), &real).expect("move");
        symlink(&real, d.join("bin/mlcd")).expect("symlink");
    });
}

#[test]
fn commit_refuses_an_artifact_path_through_a_symlinked_directory() {
    let outside = tempfile::tempdir().expect("tempdir");
    refused(|d| {
        // `bin` is a symlink to a directory that holds all the right bytes.
        fs::rename(d.join("bin"), outside.path().join("bin")).expect("move");
        symlink(outside.path().join("bin"), d.join("bin")).expect("symlink");
    });
    // The attacker's directory was not modified (no chmod through the link, nothing removed).
    assert_eq!(names(&outside.path().join("bin")).len(), 5);
    assert_eq!(mode(&outside.path().join("bin/mlcd")) & 0o200, 0o200);
}

#[test]
fn commit_refuses_a_symlinked_asset_directory() {
    let outside = tempfile::tempdir().expect("tempdir");
    refused(|d| {
        fs::create_dir_all(outside.path().join("defaults")).expect("mkdir");
        fs::rename(d.join("assets/defaults/w.kdl"), outside.path().join("defaults/w.kdl")).expect("move");
        fs::remove_dir(d.join("assets/defaults")).expect("rmdir");
        symlink(outside.path().join("defaults"), d.join("assets/defaults")).expect("symlink");
    });
}

#[test]
fn symlinks_planted_next_to_artifacts_are_removed_not_followed() {
    let fx = Fx::new();
    let outside = tempfile::tempdir().expect("tempdir");
    fs::write(outside.path().join("secret"), b"secret").expect("write");
    let files = Files::new("a", &[]);
    let (staging, m, bytes) = stage(&fx, &files, "0.1.0", "aaaaaaaaaaaa");
    symlink(outside.path().join("secret"), staging.dir().join("bin/leak")).expect("symlink");
    symlink(outside.path(), staging.dir().join("escape")).expect("symlink dir");
    staging.commit(&fx.rel, &m, &bytes, SIG, signed()).expect("commit");
    assert_eq!(names(&fx.rel.dir(&id(A)).join("bin")), ["malachite", "malachite-ui", "mlc", "mlcd", "subzero"]);
    assert!(!fx.rel.dir(&id(A)).join("escape").exists());
    assert_eq!(fs::read(outside.path().join("secret")).expect("read"), b"secret");
    assert_eq!(names(outside.path()), ["secret"], "nothing outside was touched");
}

#[test]
fn a_release_directory_that_is_a_symlink_is_refused_everywhere() {
    let fx = Fx::new();
    commit_ok(&fx, "0.2.0", "bbbbbbbbbbbb", "b");
    // Make A a symlink to the (valid) B tree, renamed so meta.json would even match... it must not matter.
    let real = fx.home.path().join("elsewhere");
    // (moving a directory to another parent needs write permission on the directory itself)
    fs::set_permissions(fx.rel.dir(&id(B)), fs::Permissions::from_mode(0o755)).expect("chmod");
    fs::rename(fx.rel.dir(&id(B)), &real).expect("move");
    symlink(&real, fx.rel.dir(&id(A))).expect("symlink");
    symlink(&real, fx.rel.dir(&id(B))).expect("symlink");
    assert!(fx.rel.list().expect("list").is_empty(), "skipped");
    assert!(fx.rel.get(&id(A)).is_err());
    assert!(fx.rel.reverify(&id(A)).is_err());
    assert!(fx.rel.switch_current(&id(A)).is_err());
    assert_eq!(fx.rel.current(), None);
    // A `current` link to a symlinked release directory is "no current".
    symlink(A, fx.rel.root().join("current")).expect("symlink");
    assert_eq!(fx.rel.current(), None);
    assert_eq!(current_bin_dir(fx.home.path()), None);
    // prune never follows the link out of releases/ (the target survives).
    assert_eq!(fx.rel.prune(0).expect("prune"), 0);
    assert!(real.join("bin/mlcd").exists());
}

#[test]
fn current_and_previous_pointing_anywhere_odd_are_none() {
    let fx = Fx::new();
    commit_ok(&fx, "0.1.0", "aaaaaaaaaaaa", "a");
    let outside = tempfile::tempdir().expect("tempdir");
    fs::create_dir_all(outside.path().join("bin")).expect("mkdir");
    let cur = fx.rel.root().join("current");
    let odd: Vec<String> = vec![
        outside.path().to_string_lossy().into_owned(),                  // absolute, outside
        fx.rel.dir(&id(A)).to_string_lossy().into_owned(),              // absolute, inside
        format!("../{}", outside.path().file_name().expect("name").to_string_lossy()), // relative escape
        format!("./{A}"),                                               // not a bare id
        format!("{A}/"),
        format!("{A}/bin"),
        "..".into(),
        ".".into(),
        ".hidden".into(),
        "".into(),
        "0.9.0+deadbeefdead".into(), // dangling
        "current".into(),            // loop
        "a\u{0}b".replace('\u{0}', "x"),
    ];
    for target in odd {
        let _ = fs::remove_file(&cur);
        if symlink(&target, &cur).is_err() {
            continue;
        }
        assert_eq!(fx.rel.current(), None, "target {target:?}");
        assert_eq!(current_bin_dir(fx.home.path()), None, "target {target:?}");
        let _ = fs::remove_file(fx.rel.root().join("previous"));
        symlink(&target, fx.rel.root().join("previous")).expect("symlink");
        assert_eq!(fx.rel.previous(), None, "target {target:?}");
        assert!(fx.rel.list().expect("list").iter().all(|r| !r.active && !r.previous));
        assert!(fx.rel.rollback().is_err());
    }
    // `current` that is a regular file or a directory instead of a link.
    let _ = fs::remove_file(&cur);
    fs::write(&cur, b"x").expect("write");
    assert_eq!(fx.rel.current(), None);
    // Switching repairs a broken `current`.
    fs::remove_file(&cur).expect("rm");
    symlink("../../nowhere", &cur).expect("symlink");
    fx.rel.switch_current(&id(A)).expect("switch over a bad link");
    assert_eq!(fx.rel.current(), Some(id(A)));
}

#[test]
fn a_current_link_to_a_release_without_bin_is_dev_mode() {
    let fx = Fx::new();
    commit_ok(&fx, "0.1.0", "aaaaaaaaaaaa", "a");
    fx.rel.switch_current(&id(A)).expect("switch");
    assert!(current_bin_dir(fx.home.path()).is_some());
    let dir = fx.rel.dir(&id(A));
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).expect("chmod");
    fs::set_permissions(dir.join("bin"), fs::Permissions::from_mode(0o755)).expect("chmod");
    for e in fs::read_dir(dir.join("bin")).expect("rd") {
        fs::remove_file(e.expect("e").path()).expect("rm");
    }
    fs::remove_dir(dir.join("bin")).expect("rmdir");
    assert_eq!(current_bin_dir(fx.home.path()), None);
}

#[test]
fn switching_is_atomic_for_readers() {
    let fx = Fx::new();
    commit_ok(&fx, "0.1.0", "aaaaaaaaaaaa", "a");
    commit_ok(&fx, "0.2.0", "bbbbbbbbbbbb", "b");
    fx.rel.switch_current(&id(A)).expect("switch");
    let stop = AtomicBool::new(false);
    let cur = fx.rel.root().join("current");
    let prev = fx.rel.root().join("previous");
    std::thread::scope(|s| {
        let reader = s.spawn(|| {
            let mut reads = 0u64;
            while !stop.load(Ordering::Relaxed) {
                let t = fs::read_link(&cur).expect("current must never be missing or half-written");
                let t = t.to_string_lossy().into_owned();
                assert!(t == A || t == B, "unexpected target {t:?}");
                assert!(fs::metadata(cur.join("bin/mlcd")).is_ok(), "target always resolves");
                if let Ok(p) = fs::read_link(&prev) {
                    let p = p.to_string_lossy().into_owned();
                    assert!(p == A || p == B, "unexpected previous {p:?}");
                }
                reads += 1;
            }
            reads
        });
        let (a, b) = (id(A), id(B));
        for i in 0..500 {
            let to = if i % 2 == 0 { &b } else { &a };
            fx.rel.switch_current(to).expect("switch");
        }
        stop.store(true, Ordering::Relaxed);
        assert!(reader.join().expect("reader") > 0);
    });
    assert_eq!(fx.rel.current(), Some(id(A)));
    assert_eq!(fx.rel.previous(), Some(id(B)));
    assert_eq!(names(fx.rel.root()).iter().filter(|n| n.contains("tmp")).count(), 0, "no temporary links left");
}

#[test]
fn reverify_passes_then_detects_a_flipped_byte_in_any_artifact() {
    let fx = Fx::new();
    commit_ok(&fx, "0.1.0", "aaaaaaaaaaaa", "a");
    fx.rel.reverify(&id(A)).expect("clean");
    let dir = fx.rel.dir(&id(A));
    for rel in ["bin/mlcd", "assets/defaults/widgets/hello.kdl"] {
        let p = dir.join(rel);
        let orig = fs::read(&p).expect("read");
        let mut bad = orig.clone();
        bad[0] ^= 0x80;
        force_write(&p, &bad);
        let err = fx.rel.reverify(&id(A)).expect_err("flipped byte");
        assert!(matches!(err, ReleaseError::ArtifactMismatch { .. }), "{err}");
        force_write(&p, &orig);
        fx.rel.reverify(&id(A)).expect("restored");
    }
    // Truncation and deletion.
    let p = dir.join("bin/mlc");
    let orig = fs::read(&p).expect("read");
    force_write(&p, b"");
    assert!(fx.rel.reverify(&id(A)).is_err());
    force_write(&p, &orig);
    fs::set_permissions(dir.join("bin"), fs::Permissions::from_mode(0o755)).expect("chmod");
    fs::remove_file(&p).expect("rm");
    assert!(fx.rel.reverify(&id(A)).is_err());
}

#[test]
fn reverify_refuses_a_swapped_binary_directory_and_a_tampered_manifest() {
    let fx = Fx::new();
    commit_ok(&fx, "0.1.0", "aaaaaaaaaaaa", "a");
    let dir = fx.rel.dir(&id(A));
    // release.json edited to match a swapped file: still self-consistent, so reverify cannot catch it (the
    // signature is what protects that); but a release.json that no longer parses must be an error.
    force_write(&dir.join("release.json"), b"not json");
    assert!(fx.rel.reverify(&id(A)).is_err());
    assert!(fx.rel.list().expect("list").is_empty());
    // A symlinked `bin` is refused.
    commit_ok(&fx, "0.2.0", "bbbbbbbbbbbb", "b");
    let bdir = fx.rel.dir(&id(B));
    fs::set_permissions(&bdir, fs::Permissions::from_mode(0o755)).expect("chmod");
    fs::set_permissions(bdir.join("bin"), fs::Permissions::from_mode(0o755)).expect("chmod");
    fs::rename(bdir.join("bin"), fx.home.path().join("bin2")).expect("move");
    symlink(fx.home.path().join("bin2"), bdir.join("bin")).expect("symlink");
    assert!(fx.rel.reverify(&id(B)).is_err());
}

#[test]
fn oversized_metadata_is_refused_not_read() {
    let fx = Fx::new();
    commit_ok(&fx, "0.1.0", "aaaaaaaaaaaa", "a");
    force_write(&fx.rel.dir(&id(A)).join("meta.json"), &vec![b' '; 200_000]);
    assert!(fx.rel.list().expect("list").is_empty());
    assert!(fx.rel.get(&id(A)).is_err());
}

#[test]
fn prune_removes_stale_unlocked_staging_only() {
    use std::os::unix::ffi::OsStrExt;
    let fx = Fx::new();
    let root = fx.rel.root();
    fs::create_dir_all(root).expect("mkdir");
    let old = |name: &str, with_lock_file: bool| {
        let d = root.join(name);
        fs::create_dir_all(d.join("bin")).expect("mkdir");
        fs::write(d.join("bin/partial"), b"x").expect("write");
        if with_lock_file {
            fs::write(d.join(".staging.lock"), b"").expect("write");
        }
        let c = std::ffi::CString::new(d.as_os_str().as_bytes()).expect("cstr");
        let t = (std::time::SystemTime::now() - std::time::Duration::from_secs(3600)).duration_since(std::time::UNIX_EPOCH).expect("time").as_secs() as libc::time_t;
        let tv = [libc::timeval { tv_sec: t, tv_usec: 0 }, libc::timeval { tv_sec: t, tv_usec: 0 }];
        assert_eq!(unsafe { libc::utimes(c.as_ptr(), tv.as_ptr()) }, 0);
        d
    };
    let stale = old(".staging-0.1.0+aaaaaaaaaaaa-111", true);
    let stale_nolock = old(".staging-0.1.0+aaaaaaaaaaaa-112", false);
    let live = old(".staging-0.1.0+aaaaaaaaaaaa-113", true);
    // A "live" staging: another handle holds the staging lock.
    let live_lock = fs::File::open(live.join(".staging.lock")).expect("open");
    assert_eq!(unsafe { libc::flock(std::os::unix::io::AsRawFd::as_raw_fd(&live_lock), libc::LOCK_EX | libc::LOCK_NB) }, 0);
    let young = root.join(".staging-0.1.0+aaaaaaaaaaaa-114");
    fs::create_dir_all(&young).expect("mkdir");
    // A read-only leftover from a crashed commit is removable too.
    let readonly = old(".staging-0.1.0+aaaaaaaaaaaa-115", true);
    fs::set_permissions(readonly.join("bin"), fs::Permissions::from_mode(0o555)).expect("chmod");
    assert_eq!(fx.rel.prune(5).expect("prune"), 3);
    assert!(!stale.exists() && !stale_nolock.exists() && !readonly.exists());
    assert!(live.exists(), "a locked staging is a live download");
    assert!(young.exists(), "young staging is left alone");
    drop(live_lock);
    // `.removing-*` leftovers of a crashed prune are swept.
    fs::create_dir_all(root.join(".removing-0.0.1+x-1/bin")).expect("mkdir");
    fx.rel.prune(5).expect("prune");
    assert!(!root.join(".removing-0.0.1+x-1").exists());
}

#[test]
fn a_failed_commit_never_leaves_a_read_only_staging_behind() {
    // The failure comes late (the target exists with other content), after the tree is already read-only.
    let fx = Fx::new();
    commit_ok(&fx, "0.1.0", "aaaaaaaaaaaa", "a");
    let files = Files::new("other", &[]);
    let (staging, m, bytes) = stage(&fx, &files, "0.1.0", "aaaaaaaaaaaa");
    assert!(staging.commit(&fx.rel, &m, &bytes, SIG, signed()).is_err());
    assert_eq!(names(fx.rel.root()), [A]);
}

#[cfg(target_os = "macos")]
#[test]
fn quarantine_is_removed_after_verification_and_only_then() {
    use std::os::unix::ffi::OsStrExt;
    let fx = Fx::new();
    let files = Files::new("a", &[]);
    let (staging, m, bytes) = stage(&fx, &files, "0.1.0", "aaaaaaaaaaaa");
    let name = c"com.apple.quarantine";
    let set = |p: &Path| {
        let c = std::ffi::CString::new(p.as_os_str().as_bytes()).expect("cstr");
        let v = b"0083;5f3d7c4e;Safari;";
        unsafe { libc::setxattr(c.as_ptr(), name.as_ptr(), v.as_ptr().cast(), v.len(), 0, 0) }
    };
    let has = |p: &Path| {
        let c = std::ffi::CString::new(p.as_os_str().as_bytes()).expect("cstr");
        unsafe { libc::getxattr(c.as_ptr(), name.as_ptr(), std::ptr::null_mut(), 0, 0, 0) >= 0 }
    };
    if set(&staging.dir().join("bin/mlcd")) != 0 {
        eprintln!("this file system has no extended attributes; skipping");
        return;
    }
    assert_eq!(set(&staging.dir().join("bin")), 0);
    assert!(has(&staging.dir().join("bin/mlcd")));
    staging.commit(&fx.rel, &m, &bytes, SIG, signed()).expect("commit");
    let dir = fx.rel.dir(&id(A));
    assert!(!has(&dir.join("bin/mlcd")));
    assert!(!has(&dir.join("bin")));

    // A release that fails verification is discarded; its quarantine mark never mattered.
    let fx2 = Fx::new();
    let (staging, m, bytes) = stage(&fx2, &files, "0.1.0", "aaaaaaaaaaaa");
    fs::write(staging.dir().join("bin/mlcd"), b"bad").expect("write");
    assert_eq!(set(&staging.dir().join("bin/mlcd")), 0);
    let kept = staging.dir().join("bin/mlcd");
    assert!(staging.commit(&fx2.rel, &m, &bytes, SIG, signed()).is_err());
    assert!(!kept.exists());
}

#[test]
fn id_is_the_only_thing_that_names_a_directory() {
    // A ReleaseId can never contain a path separator, so no API here can leave releases/.
    for bad in ["../x", "a/b", "/abs", "..", ".", "", ".hidden", "-flag"] {
        assert!(mlc_release::ReleaseId::parse(bad).is_err(), "{bad:?}");
    }
}
