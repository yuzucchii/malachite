//! The daemon runner under releases (docs/specs/updates.md §4.2, §9): `MLC_BIN_DIR` is resolved at every start,
//! `DaemonInfo::binary` / `stale`, one `DaemonStale` per stale episode, and pause / resume.
//!
//! Real `/bin/bash` daemons under a temp `MLC_HOME`. Time is the `now` passed to `tick`; process exits, file
//! times and the symlink switch are real. Every daemon is stopped before a test returns (and the runner's Drop
//! stops what a failing test leaves).

use mlc_protocol::subzero::*;
use mlc_release::layout::Releases;
use mlc_release::manifest::{Artifact, ArtifactKind, BINARIES, Manifest, ReleaseId};
use mlc_subzero::daemons::*;
use std::ffi::CString;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

struct Home {
    _tmp: tempfile::TempDir,
    home: PathBuf,
}

impl Home {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().canonicalize().unwrap();
        fs::create_dir_all(home.join("daemons")).unwrap();
        fs::create_dir_all(home.join("devbin")).unwrap();
        Self { _tmp: tmp, home }
    }
    fn set(&self) -> DaemonSet { DaemonSet::new(self.home.join("daemons")) }
    fn script(&self, name: &str, body: &str) {
        fs::write(self.set().script_path(name), format!("#!/usr/bin/env bash\n{body}\n")).unwrap();
        self.set().enable(name).unwrap();
    }
    /// Dev-mode fallback directory: `<home>/devbin`.
    fn runner(&self) -> DaemonRunner { DaemonRunner::new(self.set(), self.home.join("devbin"), "run-act".into()) }
    fn path(&self, f: &str) -> PathBuf { self.home.join(f) }

    /// A signed-source release whose `bin/<name>` files hold `tag`. Returns its id.
    fn release(&self, version: &str, tag: &str) -> ReleaseId {
        let releases = Releases::new(&self.home);
        let _lock = releases.lock().unwrap();
        let commit = format!("{:0<12}", version.replace('.', ""));
        let id = ReleaseId::new(version, &commit).unwrap();
        let staging = releases.begin_staging(&id).unwrap();
        fs::create_dir_all(staging.dir().join("bin")).unwrap();
        let mut artifacts = Vec::new();
        for name in BINARIES {
            let bytes = format!("#!/bin/bash\n# {name} {tag}\n").into_bytes();
            let path = staging.dir().join("bin").join(name);
            fs::write(&path, &bytes).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
            artifacts.push(Artifact {
                name: name.to_string(),
                kind: ArtifactKind::Binary,
                path: format!("bin/{name}"),
                size: bytes.len() as u64,
                sha256: mlc_release::verify::sha256_hex(&bytes),
                mode: 0o755,
                url: None,
            });
        }
        let now = mlc_protocol::now_ms();
        let m = Manifest {
            format: 1,
            product: "malachite".into(),
            channel: "stable".into(),
            platform: mlc_release::manifest::current_platform(),
            version: version.into(),
            commit,
            published_ms: now,
            expires_ms: now + 1_000_000_000,
            api: 1,
            min_peer_api: 1,
            store_schema: 1,
            min_updater: None,
            notes: String::new(),
            artifacts,
        };
        let bytes = serde_json::to_vec_pretty(&m).unwrap();
        staging
            .commit(&releases, &m, &bytes, br#"{"format":1,"signatures":[]}"#, mlc_release::layout::Source::Signed { keyids: vec!["0123456789abcdef".into()] })
            .unwrap();
        id
    }

    fn switch(&self, id: &ReleaseId) {
        let releases = Releases::new(&self.home);
        let _lock = releases.lock().unwrap();
        releases.switch_current(id).unwrap();
    }
}

fn info<'a>(infos: &'a [DaemonInfo], name: &str) -> &'a DaemonInfo {
    infos.iter().find(|i| i.name == name).unwrap_or_else(|| panic!("no daemon {name}"))
}

/// Tick (at `now`) until `cond` holds; real time <= 10 s. Returns every event the ticks produced.
fn tick_until(r: &mut DaemonRunner, now: u64, what: &str, cond: impl Fn(&[DaemonInfo]) -> bool) -> Vec<SzEvent> {
    let start = Instant::now();
    let mut events = Vec::new();
    loop {
        events.extend(r.tick(now).events);
        if cond(&r.info()) {
            return events;
        }
        assert!(start.elapsed() < Duration::from_secs(10), "timed out waiting for {what}: {:#?}", r.info());
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn wait_file(p: &Path) -> String {
    let start = Instant::now();
    loop {
        if let Ok(s) = fs::read_to_string(p)
            && !s.is_empty()
        {
            return s;
        }
        assert!(start.elapsed() < Duration::from_secs(10), "timed out waiting for {}", p.display());
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Set a file's modification time (microsecond precision) without a dev-dependency.
fn set_mtime(path: &Path, when: SystemTime) {
    let d = when.duration_since(UNIX_EPOCH).unwrap();
    let tv = libc::timeval { tv_sec: d.as_secs() as libc::time_t, tv_usec: d.subsec_micros() as libc::suseconds_t };
    let times = [tv, tv];
    let c = CString::new(path.as_os_str().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::utimes(c.as_ptr(), times.as_ptr()) }, 0, "utimes {}", path.display());
}

/// A daemon named `mlcd` (a release binary name) that just sleeps; the script ignores `MLC_BIN_DIR` so the
/// test controls the binary file separately.
fn sleeper(h: &Home) { h.script("mlcd", "# mlc: restart=always\nexec sleep 30"); }

fn stale_events(events: &[SzEvent], name: &str) -> usize {
    events.iter().filter(|e| matches!(e, SzEvent::DaemonStale { name: n, .. } if n == name)).count()
}

#[test]
fn mlc_bin_dir_follows_current_at_every_start_and_dev_mode_is_untouched() {
    let h = Home::new();
    // Records the directory it was given and the last line of the `mlcd` it finds there (the release's tag).
    h.script("envd", "# mlc: restart=always\necho \"MLC_BIN_DIR=$MLC_BIN_DIR\" > \"$MLC_HOME/bindir.tmp\"\ntail -n1 \"$MLC_BIN_DIR/mlcd\" >> \"$MLC_HOME/bindir.tmp\" 2>/dev/null\nmv \"$MLC_HOME/bindir.tmp\" \"$MLC_HOME/bindir.out\"\nexec sleep 30");
    let mut r = h.runner();
    assert_eq!(r.resolved_bin_dir(), h.path("devbin"));

    // Dev mode: the directory given at construction, exactly as before.
    r.tick(0);
    assert_eq!(wait_file(&h.path("bindir.out")).trim(), format!("MLC_BIN_DIR={}", h.path("devbin").display()));
    fs::remove_file(h.path("bindir.out")).unwrap();

    // Installed mode appears while sub-zero runs: the next START picks it up, through the stable link.
    let a = h.release("1.0.0", "AAA");
    h.switch(&a);
    let stable = h.path("releases/current/bin");
    assert_eq!(r.resolved_bin_dir(), stable, "resolved at call time, not frozen, and not canonicalised");
    // The running daemon is not touched by the switch alone.
    assert!(r.tick(1_000).started.is_empty());
    r.restart("envd").unwrap();
    tick_until(&mut r, 2_000, "restarted", |i| info(i, "envd").running.is_some() && info(i, "envd").restarts == 1);
    let out = wait_file(&h.path("bindir.out"));
    assert_eq!(out.lines().collect::<Vec<_>>(), [format!("MLC_BIN_DIR={}", stable.display()).as_str(), "# mlcd AAA"]);
    fs::remove_file(h.path("bindir.out")).unwrap();

    // A second switch changes the content behind the very same path.
    let b = h.release("2.0.0", "BBB");
    h.switch(&b);
    assert_eq!(r.resolved_bin_dir(), stable);
    assert_eq!(fs::read_link(h.path("releases/current")).unwrap(), PathBuf::from(b.as_str()));
    r.restart("envd").unwrap();
    tick_until(&mut r, 3_000, "restarted again", |i| info(i, "envd").restarts == 2 && info(i, "envd").running.is_some());
    let out = wait_file(&h.path("bindir.out"));
    assert_eq!(out.lines().collect::<Vec<_>>(), [format!("MLC_BIN_DIR={}", stable.display()).as_str(), "# mlcd BBB"]);
    fs::remove_file(h.path("bindir.out")).unwrap();

    // Back to dev mode (a rollback from the first activation removes `current`): the fallback again.
    fs::remove_file(h.path("releases/current")).unwrap();
    assert_eq!(r.resolved_bin_dir(), h.path("devbin"));
    r.restart("envd").unwrap();
    tick_until(&mut r, 4_000, "restarted a third time", |i| info(i, "envd").restarts == 3 && info(i, "envd").running.is_some());
    assert_eq!(wait_file(&h.path("bindir.out")).lines().next().unwrap(), format!("MLC_BIN_DIR={}", h.path("devbin").display()));
    r.stop_all(Duration::from_secs(2));
}

#[test]
fn a_dangling_current_link_is_dev_mode() {
    let h = Home::new();
    fs::create_dir_all(h.path("releases")).unwrap();
    std::os::unix::fs::symlink("9.9.9+ffffffffffff", h.path("releases/current")).unwrap();
    let r = h.runner();
    assert_eq!(r.resolved_bin_dir(), h.path("devbin"), "a link to nothing never redirects the daemons");
    std::os::unix::fs::symlink("../../etc", h.path("releases/previous")).unwrap();
    fs::remove_file(h.path("releases/current")).unwrap();
    std::os::unix::fs::symlink("../../etc", h.path("releases/current")).unwrap();
    assert_eq!(r.resolved_bin_dir(), h.path("devbin"), "a link that leaves releases/ is refused");
}

#[test]
fn binary_is_reported_for_release_binaries_only() {
    let h = Home::new();
    fs::write(h.path("devbin/mlcd"), b"#!/bin/bash\n").unwrap();
    sleeper(&h);
    h.script("other", "exec sleep 30");
    let mut r = h.runner();

    // Before the first start: the path a start would use.
    let i = r.info();
    assert_eq!(info(&i, "mlcd").binary, Some(h.path("devbin/mlcd").canonicalize().unwrap()));
    assert!(!info(&i, "mlcd").stale);
    assert_eq!(info(&i, "other").binary, None, "an arbitrary script has no known binary");

    r.tick(0);
    let i = tick_until(&mut r, 0, "running", |i| info(i, "mlcd").running.is_some());
    let _ = i;
    let i = r.info();
    assert_eq!(info(&i, "mlcd").binary, Some(h.path("devbin/mlcd").canonicalize().unwrap()));
    assert!(!info(&i, "mlcd").stale);
    assert_eq!(info(&i, "other").binary, None);
    assert!(!info(&i, "other").stale, "unknown is not stale");
    r.stop_all(Duration::from_secs(2));
}

#[test]
fn replacing_the_binary_file_makes_the_daemon_stale_once_per_episode() {
    let h = Home::new();
    fs::write(h.path("devbin/mlcd"), b"#!/bin/bash\nold\n").unwrap();
    sleeper(&h);
    let mut r = h.runner();
    let mut events = tick_until(&mut r, 0, "running", |i| info(i, "mlcd").running.is_some());
    let first = info(&r.info(), "mlcd").running.unwrap();
    for t in 1..5 {
        events.extend(r.tick(t * 100).events);
    }
    assert_eq!(stale_events(&events, "mlcd"), 0, "a fresh process is not stale");
    assert!(!info(&r.info(), "mlcd").stale);

    // `cargo build` replaces the file: a new file, newer than the running process.
    std::thread::sleep(Duration::from_millis(30));
    let replacement = h.path("devbin/mlcd.new");
    fs::write(&replacement, b"#!/bin/bash\nnew\n").unwrap();
    fs::rename(&replacement, h.path("devbin/mlcd")).unwrap();

    let replaced = r.tick(1_000);
    let mut ev = replaced.events;
    for t in 2..10 {
        ev.extend(r.tick(t * 1_000).events);
    }
    assert_eq!(stale_events(&ev, "mlcd"), 1, "exactly one event for the episode, not one per scan: {ev:?}");
    let i = r.info();
    assert!(info(&i, "mlcd").stale);
    assert_eq!(info(&i, "mlcd").running, Some(first));
    assert!(replaced.changed.iter().any(|d| d.name == "mlcd" && d.stale), "DaemonChanged carries stale: true");

    // Restart: the new process runs the new file; the episode is over.
    r.restart("mlcd").unwrap();
    let ev = tick_until(&mut r, 20_000, "restarted", |i| info(i, "mlcd").restarts == 1 && info(i, "mlcd").running.is_some());
    assert_eq!(stale_events(&ev, "mlcd"), 0);
    let second = info(&r.info(), "mlcd").running.unwrap();
    assert_ne!(first, second);
    assert!(!info(&r.info(), "mlcd").stale);
    assert!(r.tick(21_000).events.is_empty());

    // The next replacement is a new episode: one more event.
    std::thread::sleep(Duration::from_millis(30));
    fs::write(h.path("devbin/mlcd"), b"#!/bin/bash\nnewer\n").unwrap();
    let mut ev = Vec::new();
    for t in 0..6 {
        ev.extend(r.tick(22_000 + t * 500).events);
    }
    assert_eq!(stale_events(&ev, "mlcd"), 1, "{ev:?}");
    assert!(info(&r.info(), "mlcd").stale);
    r.stop_all(Duration::from_secs(2));
}

#[test]
fn rewriting_the_file_in_place_is_noticed_through_its_mtime() {
    let h = Home::new();
    fs::write(h.path("devbin/mlcd"), b"#!/bin/bash\nold\n").unwrap();
    sleeper(&h);
    let mut r = h.runner();
    tick_until(&mut r, 0, "running", |i| info(i, "mlcd").running.is_some());
    assert!(!info(&r.info(), "mlcd").stale);
    // Same inode, newer mtime (what an in-place linker or `cp` over the file does).
    set_mtime(&h.path("devbin/mlcd"), SystemTime::now() + Duration::from_secs(30));
    let ev = r.tick(500).events;
    assert_eq!(stale_events(&ev, "mlcd"), 1);
    let SzEvent::DaemonStale { running_since_ms, binary_mtime_ms, .. } = &ev[0] else { panic!("{ev:?}") };
    assert!(binary_mtime_ms > running_since_ms, "{binary_mtime_ms} > {running_since_ms}");
    assert!(info(&r.info(), "mlcd").stale);
    assert_eq!(stale_events(&r.tick(1_000).events, "mlcd"), 0, "once per episode");
    r.stop_all(Duration::from_secs(2));
}

#[test]
fn a_file_older_than_the_process_is_not_stale_and_a_missing_one_is_unknown() {
    let h = Home::new();
    fs::write(h.path("devbin/mlcd"), b"#!/bin/bash\n").unwrap();
    // Older than any process we start now.
    set_mtime(&h.path("devbin/mlcd"), SystemTime::now() - Duration::from_secs(3600));
    sleeper(&h);
    let mut r = h.runner();
    tick_until(&mut r, 0, "running", |i| info(i, "mlcd").running.is_some());
    assert!(!info(&r.info(), "mlcd").stale);
    // The file disappears (pruned): unknown, not stale, and no event.
    fs::remove_file(h.path("devbin/mlcd")).unwrap();
    let ev = r.tick(500).events;
    assert!(ev.is_empty(), "{ev:?}");
    assert!(!info(&r.info(), "mlcd").stale);
    r.stop_all(Duration::from_secs(2));
}

#[test]
fn moving_current_makes_a_running_daemon_stale_until_it_restarts() {
    let h = Home::new();
    let a = h.release("1.0.0", "AAA");
    let b = h.release("2.0.0", "BBB");
    // Both releases' files were written before the daemon starts: only the link can make it stale.
    h.switch(&a);
    sleeper(&h);
    let mut r = h.runner();
    tick_until(&mut r, 0, "running", |i| info(i, "mlcd").running.is_some());
    let canonical_a = h.path(&format!("releases/{a}/bin/mlcd")).canonicalize().unwrap();
    assert_eq!(info(&r.info(), "mlcd").binary, Some(canonical_a));
    assert!(!info(&r.info(), "mlcd").stale);

    h.switch(&b);
    let ev = r.tick(500).events;
    assert_eq!(stale_events(&ev, "mlcd"), 1, "{ev:?}");
    assert!(info(&r.info(), "mlcd").stale);
    assert_eq!(stale_events(&r.tick(1_000).events, "mlcd"), 0);

    // Switching back before any restart ends the episode: not stale any more, and a later move is a new one.
    h.switch(&a);
    r.tick(1_500);
    assert!(!info(&r.info(), "mlcd").stale);
    h.switch(&b);
    assert_eq!(stale_events(&r.tick(2_000).events, "mlcd"), 1);

    r.restart("mlcd").unwrap();
    tick_until(&mut r, 3_000, "restarted", |i| info(i, "mlcd").restarts == 1 && info(i, "mlcd").running.is_some());
    let i = r.info();
    assert!(!info(&i, "mlcd").stale);
    assert_eq!(info(&i, "mlcd").binary, Some(h.path(&format!("releases/{b}/bin/mlcd")).canonicalize().unwrap()));
    r.stop_all(Duration::from_secs(2));
}

#[test]
fn pause_keeps_a_daemon_down_until_resume_or_restart() {
    let h = Home::new();
    h.script("napper", "# mlc: restart=always\nexec sleep 30");
    let mut r = h.runner();
    tick_until(&mut r, 0, "running", |i| info(i, "napper").running.is_some());
    assert!(!r.is_down("napper"));

    r.pause("napper");
    tick_until(&mut r, 1_000, "stopped", |i| info(i, "napper").running.is_none());
    assert!(r.is_down("napper"));
    // `restart=always` and an enabled link, and still it stays down, however long we wait.
    assert!(r.set().is_enabled("napper"));
    for t in 2..8 {
        assert!(r.tick(t * 10_000).started.is_empty());
    }
    assert!(r.is_down("napper"));

    r.resume("napper").unwrap();
    tick_until(&mut r, 100_000, "running again", |i| info(i, "napper").running.is_some());
    assert!(!r.is_down("napper"));

    // A restart already under way is turned into a stop by `pause`.
    r.restart("napper").unwrap();
    r.pause("napper");
    tick_until(&mut r, 200_000, "stopped again", |i| info(i, "napper").running.is_none());
    for t in 0..4 {
        assert!(r.tick(200_000 + t * 10_000).started.is_empty(), "no start after a paused restart");
    }

    // `restart` also ends a pause.
    r.restart("napper").unwrap();
    tick_until(&mut r, 300_000, "restarted", |i| info(i, "napper").running.is_some());
    // Resume on a daemon that is not paused is a no-op.
    r.resume("napper").unwrap();
    assert!(r.tick(310_000).started.is_empty());
    r.stop_all(Duration::from_secs(2));
}
