//! Versioned UI builds + the UI supervisor (hot swap, rollback, restart policy).
//!
//! Every test works in its own temp dir. The "UI" processes are copies of this
//! very test binary (a real, runnable program): when started with the UI tag of a
//! `uitest-` run, [`fake_ui_main`] behaves as a fake UI whose mode comes from
//! the `fakeui=<mode>` marker in its build's `meta.json` note. Copies of system
//! binaries such as `/bin/sleep` are fine for staging checks, but macOS kills
//! relocated platform binaries when they are executed, so they are never run.
//! Every fake UI exits on its own within 60 s and is stopped by the test (or the
//! supervisor's `Drop`) long before that.

use mlc_protocol::now_ms;
use mlc_protocol::subzero::*;
use mlc_subzero::ui::*;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const FAKE_RUN_PREFIX: &str = "uitest-";

/// Entry point of the fake UI. A no-op when run as a normal test.
#[test]
fn fake_ui_main() {
    let is_fake = std::env::var(ENV_RUN).is_ok_and(|r| r.starts_with(FAKE_RUN_PREFIX))
        && std::env::var(ENV_TAG).is_ok_and(|t| t.ends_with("/ui"))
        && std::env::var(ENV_LIFETIME).is_ok_and(|l| l == "daemon");
    if !is_fake {
        return;
    }
    let exe = std::env::current_exe().expect("current_exe");
    let meta = std::fs::read_to_string(exe.with_file_name("meta.json")).unwrap_or_default();
    if meta.contains("fakeui=crash") {
        std::process::exit(3);
    }
    if meta.contains("fakeui=quit") {
        std::process::exit(0);
    }
    // "Running UI": stays up, but never longer than 60 s.
    std::thread::sleep(Duration::from_secs(60));
    std::process::exit(0);
}

fn ui_args() -> Vec<String> {
    ["fake_ui_main", "--exact", "--nocapture", "--test-threads=1", "-q"].map(String::from).to_vec()
}

fn run_id() -> String { format!("{FAKE_RUN_PREFIX}{}", ulid::Ulid::new()) }

fn test_exe() -> PathBuf { std::env::current_exe().unwrap() }

fn sleep_copy(dir: &Path) -> PathBuf {
    let p = dir.join("sleep");
    std::fs::copy("/bin/sleep", &p).unwrap();
    p
}

fn alive(pid: u32) -> bool { unsafe { libc::kill(pid as libc::pid_t, 0) == 0 } }

/// Tick until `pred` holds (or panic after `timeout`), collecting events.
fn tick_until(
    sup: &mut UiSupervisor,
    timeout: Duration,
    events: &mut Vec<SzEvent>,
    mut pred: impl FnMut(&UiSupervisor, &[SzEvent]) -> bool,
) {
    let deadline = Instant::now() + timeout;
    loop {
        let d = sup.tick(now_ms());
        events.extend(d.events);
        if pred(sup, events) {
            return;
        }
        assert!(Instant::now() < deadline, "timed out; events so far: {events:?}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn stage_apply_rollback_mark() {
    let tmp = tempfile::tempdir().unwrap();
    let builds = UiBuilds::new(tmp.path().join("ui/builds"));
    assert!(builds.list().unwrap().is_empty());
    assert!(builds.current_binary(None).is_err());
    assert!(builds.rollback().is_err());

    let sleep = sleep_copy(tmp.path());
    let a = builds.stage(&sleep, Some("agent X".into())).unwrap();
    assert_eq!(a.status, UiBuildStatus::Candidate);
    assert!(!a.current && !a.previous);
    assert_eq!(a.note.as_deref(), Some("agent X"));
    assert_eq!(a.path, builds.dir.join(&a.id).join(UI_BINARY));
    let mode = std::fs::metadata(&a.path).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o755);
    assert_eq!(std::fs::read(&a.path).unwrap(), std::fs::read("/bin/sleep").unwrap());
    let meta: serde_json::Value =
        serde_json::from_slice(&std::fs::read(builds.dir.join(&a.id).join("meta.json")).unwrap()).unwrap();
    assert_eq!(meta["id"], a.id.as_str());
    assert_eq!(meta["status"], "candidate");
    assert_eq!(meta["note"], "agent X");
    assert!(meta["created_ms"].as_u64().unwrap() > 0);

    // Rejected: not a program, not executable, missing.
    let script = tmp.path().join("script.sh");
    std::fs::write(&script, "#!/bin/sh\nexit 0\n").unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(builds.stage(&script, None).is_err());
    let noexec = tmp.path().join("noexec");
    std::fs::copy(&sleep, &noexec).unwrap();
    std::fs::set_permissions(&noexec, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert!(builds.stage(&noexec, None).is_err());
    assert!(builds.stage(&tmp.path().join("missing"), None).is_err());
    assert_eq!(builds.list().unwrap().len(), 1, "failed stages leave nothing behind");
    assert!(std::fs::read_dir(&builds.dir).unwrap().flatten().all(|e| !e.file_name().to_string_lossy().starts_with('.')));

    // No current yet: the shipped binary is imported as the first Good build.
    let (shipped_id, bin) = builds.current_binary(Some(&sleep)).unwrap();
    assert_eq!(bin, builds.dir.join(&shipped_id).join(UI_BINARY));
    let shipped = builds.get(&shipped_id).unwrap();
    assert_eq!(shipped.status, UiBuildStatus::Good);
    assert!(shipped.current);
    assert_eq!(builds.current_binary(Some(&sleep)).unwrap().0, shipped_id, "imported only once");
    assert_eq!(builds.list().unwrap().len(), 2);

    // apply: previous ← current, current ← a. Links are relative.
    let applied = builds.apply(&a.id).unwrap();
    assert!(applied.current);
    assert_eq!(std::fs::read_link(builds.dir.join("current")).unwrap(), PathBuf::from(&a.id));
    assert_eq!(std::fs::read_link(builds.dir.join("previous")).unwrap(), PathBuf::from(&shipped_id));
    assert_eq!(builds.current_binary(Some(&sleep)).unwrap(), (a.id.clone(), a.path.clone()));
    let list = builds.list().unwrap();
    assert_eq!(list[0].id, shipped_id, "newest first (imported after a was staged)");
    assert!(list.windows(2).all(|w| w[0].id > w[1].id));
    assert!(list.iter().find(|b| b.id == a.id).unwrap().current);
    assert!(list.iter().find(|b| b.id == shipped_id).unwrap().previous);
    // Re-applying the current build changes nothing.
    builds.apply(&a.id).unwrap();
    assert_eq!(builds.previous_id().as_deref(), Some(shipped_id.as_str()));

    // rollback swaps current and previous.
    assert_eq!(builds.rollback().unwrap(), (a.id.clone(), shipped_id.clone()));
    assert_eq!(builds.current_id().as_deref(), Some(shipped_id.as_str()));
    assert_eq!(builds.previous_id().as_deref(), Some(a.id.as_str()));

    // mark
    assert_eq!(builds.mark(&a.id, UiBuildStatus::Bad).unwrap().status, UiBuildStatus::Bad);
    assert_eq!(builds.get(&a.id).unwrap().status, UiBuildStatus::Bad);

    // Unknown / invalid ids.
    assert!(builds.apply("nope").is_err());
    assert!(builds.apply("../x").is_err());
    assert!(builds.apply(&ulid::Ulid::new().to_string()).is_err());
    assert!(builds.mark("current", UiBuildStatus::Good).is_err());
    assert_eq!(builds.current_id().as_deref(), Some(shipped_id.as_str()), "failed apply keeps current");
}

#[test]
fn prune_keeps_newest_and_links() {
    let tmp = tempfile::tempdir().unwrap();
    let builds = UiBuilds::new(tmp.path().join("builds"));
    let sleep = sleep_copy(tmp.path());
    let (shipped, _) = builds.current_binary(Some(&sleep)).unwrap();
    let a = builds.stage(&sleep, None).unwrap();
    builds.apply(&a.id).unwrap();
    builds.rollback().unwrap(); // current = shipped (oldest), previous = a
    let newer: Vec<String> = (0..8).map(|_| builds.stage(&sleep, None).unwrap().id).collect();
    assert_eq!(builds.list().unwrap().len(), 10);

    assert_eq!(builds.prune().unwrap(), 3);
    let left: Vec<String> = builds.list().unwrap().into_iter().map(|b| b.id).collect();
    assert_eq!(left.len(), 7);
    assert!(left.contains(&shipped) && left.contains(&a.id));
    for id in &newer[..3] {
        assert!(!left.contains(id), "old build {id} pruned");
        assert!(!builds.dir.join(id).exists());
    }
    for id in &newer[3..] {
        assert!(left.contains(id));
    }
    assert_eq!(builds.prune().unwrap(), 0);
    assert_eq!(builds.current_id().as_deref(), Some(shipped.as_str()));
}

#[test]
fn shipped_update_replaces_imported_current_only() {
    let tmp = tempfile::tempdir().unwrap();
    let builds = UiBuilds::new(tmp.path().join("builds"));
    let shipped = sleep_copy(tmp.path());
    let (first, _) = builds.current_binary(Some(&shipped)).unwrap();

    let bump = |secs: u64| {
        let f = std::fs::File::options().write(true).open(&shipped).unwrap();
        f.set_modified(std::time::SystemTime::now() + Duration::from_secs(secs)).unwrap();
    };
    bump(100);
    let (second, _) = builds.current_binary(Some(&shipped)).unwrap();
    assert_ne!(first, second, "a rebuilt shipped UI is imported");
    assert_eq!(builds.previous_id().as_deref(), Some(first.as_str()));
    assert_eq!(builds.get(&second).unwrap().status, UiBuildStatus::Good);

    // A staged (agent-built) current build is never overridden by the shipped one.
    let staged = builds.stage(&shipped, None).unwrap();
    builds.apply(&staged.id).unwrap();
    bump(200);
    assert_eq!(builds.current_binary(Some(&shipped)).unwrap().0, staged.id);
}

#[test]
fn launch_is_idempotent_and_stop_kills() {
    let tmp = tempfile::tempdir().unwrap();
    let exe = test_exe();
    let mut sup = UiSupervisor::new(UiBuilds::new(tmp.path().join("builds")), Some(exe), run_id());
    assert_eq!(sup.pid(), None);
    let d = sup.launch(ui_args()).unwrap();
    let pid = d.started.expect("started");
    assert_eq!(sup.pid(), Some(pid));
    std::thread::sleep(Duration::from_millis(300));
    assert!(sup.tick(now_ms()).events.is_empty());
    assert!(alive(pid), "the fake UI saw its sub-zero tag and keeps running");

    let again = sup.launch(ui_args()).unwrap();
    assert_eq!(again.started, None, "already running: no-op");
    assert_eq!(sup.pid(), Some(pid));

    sup.stop(Duration::from_secs(2));
    assert_eq!(sup.pid(), None);
    assert!(!alive(pid));
    // Not restarted after a stop.
    assert!(sup.tick(now_ms() + 120_000).started.is_none());
}

#[test]
fn crash_during_probation_rolls_back() {
    let tmp = tempfile::tempdir().unwrap();
    let exe = test_exe();
    let mut sup = UiSupervisor::new(UiBuilds::new(tmp.path().join("builds")), Some(exe.clone()), run_id());
    let first = sup.launch(ui_args()).unwrap().started.unwrap();
    let good = sup.builds().current_id().unwrap();

    let bad = sup.builds().stage(&exe, Some("fakeui=crash".into())).unwrap();
    sup.builds().apply(&bad.id).unwrap();
    let d = sup.restart().unwrap();
    let crashing = d.started.expect("restarted with the candidate");
    assert_ne!(crashing, first);
    assert!(!alive(first), "old UI stopped on restart");

    let mut events = Vec::new();
    tick_until(&mut sup, Duration::from_secs(10), &mut events, |s, ev| {
        s.pid().is_some_and(|p| p != crashing) && ev.iter().any(|e| matches!(e, SzEvent::UiRolledBack { .. }))
    });
    let rolled = events
        .iter()
        .find_map(|e| match e {
            SzEvent::UiRolledBack { from, to, reason } => Some((from.clone(), to.clone(), reason.clone())),
            _ => None,
        })
        .unwrap();
    assert_eq!((rolled.0.as_str(), rolled.1.as_str()), (bad.id.as_str(), good.as_str()));
    assert!(rolled.2.contains("exit code 3"), "{}", rolled.2);
    assert!(events.iter().any(|e| matches!(e, SzEvent::UiBuildChanged(b) if b.id == bad.id && b.status == UiBuildStatus::Bad)));
    assert!(events.iter().any(|e| matches!(e, SzEvent::UiBuildChanged(b) if b.id == good && b.current)));

    assert_eq!(sup.builds().get(&bad.id).unwrap().status, UiBuildStatus::Bad);
    assert_eq!(sup.builds().current_id().as_deref(), Some(good.as_str()));
    assert_eq!(sup.running_build(), Some(good.as_str()));
    let now_pid = sup.pid().unwrap();
    std::thread::sleep(Duration::from_millis(300));
    sup.tick(now_ms());
    assert_eq!(sup.pid(), Some(now_pid), "the good build keeps running");
    assert!(alive(now_pid));

    sup.stop(Duration::from_secs(2));
    assert!(!alive(now_pid));
}

#[test]
fn clean_exit_is_not_restarted() {
    let tmp = tempfile::tempdir().unwrap();
    let exe = test_exe();
    let builds = UiBuilds::new(tmp.path().join("builds"));
    builds.current_binary(Some(&exe)).unwrap();
    let quit = builds.stage(&exe, Some("fakeui=quit".into())).unwrap();
    builds.apply(&quit.id).unwrap();
    let mut sup = UiSupervisor::new(builds, Some(exe), run_id());
    sup.launch(ui_args()).unwrap().started.unwrap();

    let mut events = Vec::new();
    tick_until(&mut sup, Duration::from_secs(10), &mut events, |s, _| s.pid().is_none());
    assert!(events.is_empty(), "{events:?}");
    assert_eq!(sup.restart_at(), None);
    let later = sup.tick(now_ms() + 120_000);
    assert!(later.started.is_none() && later.events.is_empty());
    assert_eq!(sup.pid(), None);
    // A user quit during probation is not a crash.
    assert_eq!(sup.builds().get(&quit.id).unwrap().status, UiBuildStatus::Candidate);
    assert_eq!(sup.builds().current_id().as_deref(), Some(quit.id.as_str()));
    // restart() after an apply does not resurrect a UI the user closed.
    assert!(sup.restart().unwrap().started.is_none());
}

#[test]
fn good_build_crash_restarts_with_backoff() {
    let tmp = tempfile::tempdir().unwrap();
    let exe = test_exe();
    let builds = UiBuilds::new(tmp.path().join("builds"));
    builds.current_binary(Some(&exe)).unwrap();
    let crashy = builds.stage(&exe, Some("fakeui=crash".into())).unwrap();
    builds.mark(&crashy.id, UiBuildStatus::Good).unwrap();
    builds.apply(&crashy.id).unwrap();
    let mut sup = UiSupervisor::new(builds, Some(exe), run_id());
    let p1 = sup.launch(ui_args()).unwrap().started.unwrap();

    let mut events = Vec::new();
    tick_until(&mut sup, Duration::from_secs(10), &mut events, |s, _| s.pid().is_none());
    assert!(events.is_empty(), "a Good build is never rolled back: {events:?}");
    let t1 = sup.restart_at().expect("restart scheduled");
    let delay1 = t1.saturating_sub(now_ms());
    assert!((500..=1_000).contains(&delay1), "first backoff ≈1s, got {delay1}");
    assert!(sup.tick(t1 - 200).started.is_none(), "not before the backoff");

    let p2 = sup.tick(t1).started.expect("restarted after backoff");
    assert_ne!(p1, p2);
    tick_until(&mut sup, Duration::from_secs(10), &mut events, |s, _| s.pid().is_none());
    let delay2 = sup.restart_at().unwrap().saturating_sub(now_ms());
    assert!((1_500..=2_000).contains(&delay2), "second backoff ≈2s, got {delay2}");
    assert_eq!(sup.builds().current_id().as_deref(), Some(crashy.id.as_str()));
    sup.stop(Duration::from_secs(1));
    assert_eq!(sup.restart_at(), None);
}

#[test]
fn probation_promotes_and_on_exit_is_fed() {
    let tmp = tempfile::tempdir().unwrap();
    let exe = test_exe();
    let builds = UiBuilds::new(tmp.path().join("builds"));
    builds.current_binary(Some(&exe)).unwrap();
    let cand = builds.stage(&exe, Some("fakeui=sleep".into())).unwrap();
    builds.apply(&cand.id).unwrap();
    let mut sup = UiSupervisor::new(builds, Some(exe), run_id());
    let pid = sup.launch(ui_args()).unwrap().started.unwrap();

    assert!(sup.tick(now_ms()).events.is_empty());
    let d = sup.tick(now_ms() + PROBATION.as_millis() as u64 + 1_000);
    assert!(
        d.events.iter().any(|e| matches!(e, SzEvent::UiBuildChanged(b) if b.id == cand.id && b.status == UiBuildStatus::Good)),
        "{:?}",
        d.events
    );
    assert_eq!(sup.builds().get(&cand.id).unwrap().status, UiBuildStatus::Good);

    // The supervisor reports the exit (kqueue path): unknown pids are ignored,
    // ours is reaped and, as a crash, scheduled for restart.
    assert!(sup.on_exit(pid + 100_000, &ProcState::Exited { code: Some(1), signal: None }, now_ms()).events.is_empty());
    assert_eq!(sup.pid(), Some(pid));
    unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
    let deadline = Instant::now() + Duration::from_secs(5);
    while sup.pid().is_some() {
        assert!(Instant::now() < deadline);
        sup.on_exit(pid, &ProcState::Exited { code: None, signal: Some(9) }, now_ms());
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(sup.restart_at().is_some(), "killed UI is restarted");
    assert_eq!(sup.builds().get(&cand.id).unwrap().status, UiBuildStatus::Good, "no rollback after probation");
    sup.stop(Duration::from_secs(1));
}
