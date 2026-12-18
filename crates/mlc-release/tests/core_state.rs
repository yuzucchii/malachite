//! `updates/state.json`: the anti-rollback memory (§5.6 step 9, §8). Work package A.

mod core_support;

use core_support::ver;
use mlc_release::ReleaseError;
use mlc_release::state::{STATE_FORMAT, UpdateState, state_path, updates_dir};
use std::os::unix::fs::PermissionsExt;
use std::time::Duration;

fn mode(path: &std::path::Path) -> u32 {
    std::fs::metadata(path).unwrap().permissions().mode() & 0o7777
}

fn names(dir: &std::path::Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
    v.sort();
    v
}

fn write_state(home: &std::path::Path, content: &[u8]) {
    std::fs::create_dir_all(updates_dir(home)).unwrap();
    std::fs::write(state_path(home), content).unwrap();
}

fn expect_bad_state(r: mlc_release::Result<UpdateState>, home: &std::path::Path, needle: &str) {
    match r {
        Err(ReleaseError::BadState { path, reason }) => {
            assert!(path.contains(&home.display().to_string()) && path.ends_with("state.json"), "{path}");
            assert!(reason.contains(needle), "expected {needle:?} in {reason:?}");
        }
        other => panic!("expected BadState({needle}), got {other:?}"),
    }
}

#[test]
fn a_missing_file_is_the_empty_state() {
    let home = tempfile::tempdir().unwrap();
    let s = UpdateState::load(home.path()).unwrap();
    assert_eq!(s.format, STATE_FORMAT);
    assert!(s.highest_seen.is_empty());
    assert_eq!((s.keys_serial, s.last_check_ms, s.last_error, s.staged, s.notified), (0, None, None, None, None));
    // Loading never creates anything.
    assert!(!updates_dir(home.path()).exists());
    // Not even the updates directory has to exist: a home that does not exist yet is fine, too.
    assert_eq!(UpdateState::load(&home.path().join("nope/nested")).unwrap().highest_seen.len(), 0);
}

#[test]
fn state_round_trips() {
    let home = tempfile::tempdir().unwrap();
    let mut s = UpdateState::default();
    s.record_seen("stable", &ver("0.3.0"));
    s.record_seen("beta", &ver("0.4.0-rc.2"));
    s.keys_serial = 4;
    s.last_check_ms = Some(1_700_000_000_000);
    s.last_error = Some("the manifest expired 3 s ago".into());
    s.staged = Some("0.3.0+a1b2c3d4e5f6".into());
    s.notified = Some("0.3.0".into());
    s.save(home.path()).unwrap();
    let loaded = UpdateState::load(home.path()).unwrap();
    assert_eq!(loaded, UpdateState { format: STATE_FORMAT, ..s.clone() });
    assert_eq!(loaded.highest_seen("stable"), Some(ver("0.3.0")));
    assert_eq!(loaded.highest_seen("beta"), Some(ver("0.4.0-rc.2")));
    assert_eq!(loaded.highest_seen("nightly"), None);
    // Saving again (changing the volatile fields) works and ends with a newline.
    let mut again = loaded.clone();
    again.last_error = None;
    again.staged = None;
    again.save(home.path()).unwrap();
    assert_eq!(UpdateState::load(home.path()).unwrap().staged, None);
    assert!(std::fs::read(state_path(home.path())).unwrap().ends_with(b"}\n"));
}

#[test]
fn files_are_private_and_no_temporary_files_are_left() {
    let home = tempfile::tempdir().unwrap();
    // The home itself may be missing: it is created with the directory.
    let nested = home.path().join("data/malachite");
    UpdateState::default().save(&nested).unwrap();
    assert_eq!(mode(&updates_dir(&nested)), 0o700);
    assert_eq!(mode(&state_path(&nested)), 0o600);
    for _ in 0..5 {
        UpdateState::default().save(&nested).unwrap();
    }
    let left = names(&updates_dir(&nested));
    assert_eq!(left, vec![".state.lock".to_string(), "state.json".to_string()], "{left:?}");
    assert_eq!(mode(&updates_dir(&nested).join(".state.lock")), 0o600);
    assert_eq!(mode(&state_path(&nested)), 0o600);
}

#[test]
fn a_loose_updates_directory_is_tightened_and_the_file_is_private() {
    // The directory holds the trust anchor's memory (and the rotated key set): a group- or world-writable
    // one left by an older version or by hand is made 0700 on the next save.
    let home = tempfile::tempdir().unwrap();
    let dir = updates_dir(home.path());
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o777)).unwrap();
    UpdateState::default().save(home.path()).unwrap();
    assert_eq!(mode(&dir), 0o700, "an existing, loose updates dir is tightened");
    assert_eq!(mode(&state_path(home.path())), 0o600);
}

#[test]
fn a_corrupt_file_is_an_error_naming_the_file_and_is_never_reset() {
    let corrupt: Vec<(&str, Vec<u8>)> = vec![
        ("garbage", b"this is not json".to_vec()),
        ("empty file", vec![]),
        ("whitespace", b"  \n".to_vec()),
        ("truncated", br#"{"format":1,"highest_seen":{"stable":"0.3"#.to_vec()),
        ("null", b"null".to_vec()),
        ("array", b"[]".to_vec()),
        ("positional array", b"[1,{\"stable\":\"9.9.9\"}]".to_vec()),
        ("wrong type", br#"{"highest_seen":[1,2]}"#.to_vec()),
        ("negative serial", br#"{"keys_serial":-1}"#.to_vec()),
        ("invalid utf-8", vec![0xFF, 0xFE, b'{', b'}']),
        ("nul bytes", vec![0u8; 100]),
    ];
    for (what, bytes) in corrupt {
        let home = tempfile::tempdir().unwrap();
        write_state(home.path(), &bytes);
        expect_bad_state(UpdateState::load(home.path()), home.path(), "");
        // Saving does not "repair" it either: the evidence stays and the caller must decide.
        let mut s = UpdateState::default();
        s.record_seen("stable", &ver("1.0.0"));
        match s.save(home.path()) {
            Err(ReleaseError::BadState { .. }) => {}
            other => panic!("{what}: save over a corrupt file must be refused, got {other:?}"),
        }
        assert_eq!(std::fs::read(state_path(home.path())).unwrap(), bytes, "{what}: the file was touched");
        assert_eq!(names(&updates_dir(home.path())).iter().filter(|n| n.contains("tmp")).count(), 0, "{what}: temp file left behind");
    }
}

#[test]
fn an_unparsable_floor_is_an_error_not_no_floor() {
    for bad in ["garbage", "", "1", "1.0", "v1.0.0", "1.0.0.0", "-1.0.0", "1.0.0-", " 1.0.0"] {
        let home = tempfile::tempdir().unwrap();
        write_state(home.path(), format!(r#"{{"format":1,"highest_seen":{{"stable":{bad:?}}}}}"#).as_bytes());
        expect_bad_state(UpdateState::load(home.path()), home.path(), "not a version");
    }
    // One bad channel spoils the file even when the others are fine.
    let home = tempfile::tempdir().unwrap();
    write_state(home.path(), br#"{"highest_seen":{"stable":"1.0.0","beta":"x"}}"#);
    expect_bad_state(UpdateState::load(home.path()), home.path(), "beta");
    // In memory too: saving garbage is refused.
    let home = tempfile::tempdir().unwrap();
    let mut s = UpdateState::default();
    s.highest_seen.insert("stable".into(), "garbage".into());
    assert!(matches!(s.save(home.path()), Err(ReleaseError::BadState { .. })));
    assert!(!state_path(home.path()).exists());
}

#[test]
fn state_from_a_newer_format_is_refused_and_older_or_missing_formats_load() {
    let home = tempfile::tempdir().unwrap();
    write_state(home.path(), br#"{"format":2,"highest_seen":{"stable":"1.0.0"}}"#);
    expect_bad_state(UpdateState::load(home.path()), home.path(), "newer");
    for ok in [&br#"{}"#[..], br#"{"format":0}"#, br#"{"format":1}"#, br#"{"format":1,"unknown":{"x":1},"highest_seen":{"stable":"1.2.3"}}"#] {
        write_state(home.path(), ok);
        assert!(UpdateState::load(home.path()).is_ok(), "{}", String::from_utf8_lossy(ok));
    }
}

#[test]
fn odd_things_in_place_of_the_file_are_errors_and_never_hang() {
    // A symlink (even to a perfectly good state file).
    let home = tempfile::tempdir().unwrap();
    let real = home.path().join("elsewhere.json");
    std::fs::write(&real, br#"{"format":1}"#).unwrap();
    std::fs::create_dir_all(updates_dir(home.path())).unwrap();
    std::os::unix::fs::symlink(&real, state_path(home.path())).unwrap();
    expect_bad_state(UpdateState::load(home.path()), home.path(), "symbolic link");
    assert!(UpdateState::default().save(home.path()).is_err());
    assert_eq!(std::fs::read(&real).unwrap(), br#"{"format":1}"#, "the link target was not written through");

    // A directory.
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(state_path(home.path())).unwrap();
    expect_bad_state(UpdateState::load(home.path()), home.path(), "");

    // A FIFO.
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(updates_dir(home.path())).unwrap();
    assert!(std::process::Command::new("mkfifo").arg(state_path(home.path())).status().unwrap().success());
    let (tx, rx) = std::sync::mpsc::channel();
    let h = home.path().to_path_buf();
    std::thread::spawn(move || {
        let _ = tx.send(UpdateState::load(&h).is_err());
    });
    assert!(rx.recv_timeout(Duration::from_secs(20)).expect("load must not block on a FIFO"));

    // `updates` itself a symlink, or a file.
    let home = tempfile::tempdir().unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink(elsewhere.path(), updates_dir(home.path())).unwrap();
    assert!(matches!(UpdateState::default().save(home.path()), Err(ReleaseError::BadState { .. })));
    assert!(names(elsewhere.path()).is_empty(), "nothing was written through the link");
    let home = tempfile::tempdir().unwrap();
    std::fs::write(updates_dir(home.path()), b"a file").unwrap();
    assert!(matches!(UpdateState::default().save(home.path()), Err(ReleaseError::BadState { .. })));
}

#[test]
fn an_oversized_file_is_refused() {
    let home = tempfile::tempdir().unwrap();
    let mut big = br#"{"format":1,"last_error":""#.to_vec();
    big.extend(std::iter::repeat_n(b'x', 1 << 20));
    big.extend_from_slice(br#""}"#);
    write_state(home.path(), &big);
    expect_bad_state(UpdateState::load(home.path()), home.path(), "larger");
}

#[test]
fn record_seen_only_ever_raises_the_floor() {
    let mut s = UpdateState::default();
    s.record_seen("stable", &ver("0.3.0"));
    assert_eq!(s.highest_seen("stable"), Some(ver("0.3.0")));
    // Lower, equal, and lower prerelease: unchanged.
    for lower in ["0.2.9", "0.3.0", "0.3.0-rc.1", "0.0.1", "0.2.99+build"] {
        s.record_seen("stable", &ver(lower));
        assert_eq!(s.highest_seen("stable"), Some(ver("0.3.0")), "{lower}");
    }
    // Higher raises it; prereleases order below their release.
    s.record_seen("stable", &ver("0.3.1-rc.1"));
    assert_eq!(s.highest_seen("stable"), Some(ver("0.3.1-rc.1")));
    s.record_seen("stable", &ver("0.3.1-rc.2"));
    assert_eq!(s.highest_seen("stable"), Some(ver("0.3.1-rc.2")));
    s.record_seen("stable", &ver("0.3.1"));
    assert_eq!(s.highest_seen("stable"), Some(ver("0.3.1")));
    s.record_seen("stable", &ver("0.3.1-rc.9"));
    assert_eq!(s.highest_seen("stable"), Some(ver("0.3.1")));
    // Channels are independent.
    s.record_seen("beta", &ver("0.1.0"));
    assert_eq!(s.highest_seen("beta"), Some(ver("0.1.0")));
    assert_eq!(s.highest_seen("stable"), Some(ver("0.3.1")));
}

#[test]
fn a_stale_writer_cannot_lower_the_floor_on_disk() {
    let home = tempfile::tempdir().unwrap();
    let mut base = UpdateState::default();
    base.record_seen("stable", &ver("1.0.0"));
    base.save(home.path()).unwrap();

    // Two processes load the same state ...
    let mut cli = UpdateState::load(home.path()).unwrap();
    let mut daemon = UpdateState::load(home.path()).unwrap();
    // ... the daemon accepts 2.0.0 and saves ...
    daemon.record_seen("stable", &ver("2.0.0"));
    daemon.keys_serial = 3;
    daemon.save(home.path()).unwrap();
    // ... the CLI, still holding 1.0.0, accepts 1.5.0 (above what it knew) and saves: the daemon's 2.0.0 survives.
    cli.record_seen("stable", &ver("1.5.0"));
    cli.last_check_ms = Some(77);
    cli.save(home.path()).unwrap();
    let now = UpdateState::load(home.path()).unwrap();
    assert_eq!(now.highest_seen("stable"), Some(ver("2.0.0")));
    assert_eq!(now.keys_serial, 3, "keys_serial never goes down either");
    assert_eq!(now.last_check_ms, Some(77), "other fields are the last writer's");

    // A state that simply holds a lower floor cannot lower it through save, either.
    let mut lower = UpdateState::default();
    lower.highest_seen.insert("stable".into(), "0.1.0".into());
    lower.save(home.path()).unwrap();
    assert_eq!(UpdateState::load(home.path()).unwrap().highest_seen("stable"), Some(ver("2.0.0")));
    // A channel known only on disk is kept when a writer that never saw it saves.
    let mut beta = UpdateState::default();
    beta.record_seen("beta", &ver("0.9.0"));
    beta.save(home.path()).unwrap();
    let merged = UpdateState::load(home.path()).unwrap();
    assert_eq!(merged.highest_seen("stable"), Some(ver("2.0.0")));
    assert_eq!(merged.highest_seen("beta"), Some(ver("0.9.0")));
}

#[test]
fn a_failed_save_leaves_the_old_file_intact() {
    let home = tempfile::tempdir().unwrap();
    let mut s = UpdateState::default();
    s.record_seen("stable", &ver("1.0.0"));
    s.save(home.path()).unwrap();
    let before = std::fs::read(state_path(home.path())).unwrap();

    // Make the directory read-only: the temp file cannot be created, the old file is untouched.
    let dir = updates_dir(home.path());
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o500)).unwrap();
    let mut newer = s.clone();
    newer.record_seen("stable", &ver("2.0.0"));
    let result = newer.save(home.path());
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    if result.is_ok() {
        // Running with privileges that ignore permissions (root): nothing to test here.
        return;
    }
    assert_eq!(std::fs::read(state_path(home.path())).unwrap(), before);
    assert_eq!(names(&dir).iter().filter(|n| n.contains("tmp")).count(), 0, "{:?}", names(&dir));
    assert_eq!(UpdateState::load(home.path()).unwrap().highest_seen("stable"), Some(ver("1.0.0")));
}

#[test]
fn concurrent_savers_and_readers_never_see_a_torn_or_lowered_state() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().to_path_buf();
    let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));

    // A reader that keeps loading while the writers run: every load must succeed (the rename is atomic) and the
    // floor it sees must never go down.
    let reader = {
        let (path, done) = (path.clone(), done.clone());
        std::thread::spawn(move || {
            let mut highest = None;
            let mut reads = 0u32;
            while !done.load(std::sync::atomic::Ordering::Relaxed) {
                let s = UpdateState::load(&path).expect("a torn state.json was visible");
                let seen = s.highest_seen("stable");
                assert!(seen >= highest, "the floor went down: {seen:?} < {highest:?}");
                highest = seen;
                reads += 1;
            }
            reads
        })
    };
    let writers: Vec<_> = (0..6u64)
        .map(|w| {
            let path = path.clone();
            std::thread::spawn(move || {
                for i in 0..20u64 {
                    // Each iteration is a fresh load-modify-save, like a check() would do.
                    let mut s = UpdateState::load(&path).unwrap();
                    s.record_seen("stable", &semver::Version::new(0, w * 100 + i, 0));
                    s.last_check_ms = Some(w * 1000 + i);
                    s.save(&path).unwrap();
                }
            })
        })
        .collect();
    for w in writers {
        w.join().unwrap();
    }
    done.store(true, std::sync::atomic::Ordering::Relaxed);
    let reads = reader.join().unwrap();
    let final_state = UpdateState::load(&path).unwrap();
    // The highest of everything anyone recorded survived: (5 * 100 + 19).
    assert_eq!(final_state.highest_seen("stable"), Some(ver("0.519.0")), "after {reads} reads");
    let left = names(&updates_dir(&path));
    assert_eq!(left, vec![".state.lock".to_string(), "state.json".to_string()], "{left:?}");
}
