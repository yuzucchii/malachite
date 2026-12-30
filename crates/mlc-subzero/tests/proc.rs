//! macOS process layer: discovery (tag / registration / launch / ancestry),
//! reparenting, usage, kqueue notices, signals, procargs parsing.
//!
//! Every process a test starts is bounded (≤ 30 s by itself) and is killed and
//! reaped by a [`Guard`] at the end, also on panic. Only our own children (and
//! their children, identity-checked by start time) are ever signalled.

use mlc_protocol::subzero::*;
use mlc_subzero::proc::system::{self, ProcNotice, ProcWatcher};
use mlc_subzero::proc::{ProcTable, ScanDelta};
use std::io::Write;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const WAIT: Duration = Duration::from_secs(10);

/// Kills and reaps everything a test started.
#[derive(Default)]
struct Guard {
    kids: Vec<Child>,
    /// Grandchildren (pid, start_us): signalled only if the identity still matches.
    extra: Vec<(u32, u64)>,
}

impl Guard {
    fn spawn(&mut self, cmd: &mut Command) -> u32 {
        let c = cmd.spawn().expect("spawn");
        let pid = c.id();
        self.kids.push(c);
        pid
    }
    fn kid(&mut self, pid: u32) -> &mut Child {
        self.kids.iter_mut().find(|c| c.id() == pid).expect("our child")
    }
    /// SIGKILL + reap one of our children now.
    fn kill(&mut self, pid: u32) {
        let c = self.kid(pid);
        let _ = c.kill();
        let _ = c.wait();
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        for &(pid, start) in &self.extra {
            if system::bsd_info(pid).is_some_and(|b| b.start_us == start) {
                let _ = system::signal(pid, libc::SIGKILL);
            }
        }
        for c in &mut self.kids {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

/// Not a real test: the body of the helper child spawned by [`sleeper`].
#[test]
fn helper_sleep() {
    if let Ok(secs) = std::env::var("MLC_SZ_TEST_SLEEP") {
        std::thread::sleep(Duration::from_secs(secs.parse::<u64>().unwrap_or(1).min(30)));
    }
}

/// A sleeping child (this test binary in helper mode). Not `/bin/sleep`: macOS
/// redacts the environment of Apple platform binaries in `KERN_PROCARGS2`.
fn sleeper(home: &str, env: &[(String, String)]) -> Command {
    let mut c = Command::new(std::env::current_exe().expect("current exe"));
    c.args(["--exact", "helper_sleep", "--test-threads=1"])
        .env("MLC_SZ_TEST_SLEEP", "30")
        .env("MLC_HOME", home)
        .env_remove(ENV_TAG)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0);
    c.envs(env.iter().map(|(k, v)| (k.as_str(), v.as_str())));
    c
}

fn table(run: &str, home: &str) -> ProcTable {
    let mut t = ProcTable::new(run);
    t.set_home(Some(home.to_string()));
    t
}

fn tmp_home() -> (tempfile::TempDir, String) {
    let d = tempfile::tempdir().expect("tempdir");
    let s = d.path().to_string_lossy().into_owned();
    (d, s)
}

/// Scan until `f` holds (accumulating deltas) or [`WAIT`] passes.
fn scan_until(t: &mut ProcTable, mut f: impl FnMut(&ProcTable, &ScanDelta) -> bool) -> bool {
    let end = Instant::now() + WAIT;
    while Instant::now() < end {
        let d = t.scan(mlc_protocol::now_ms());
        if f(t, &d) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    false
}

/// The first notice that `f` wants. The others that came with it stay in `seen` for the next question: two processes
/// that end together are reported together.
fn poll_until(w: &mut ProcWatcher, seen: &mut Vec<ProcNotice>, mut f: impl FnMut(&ProcNotice) -> bool) -> Option<ProcNotice> {
    let end = Instant::now() + WAIT;
    loop {
        if let Some(i) = seen.iter().position(&mut f) {
            return Some(seen.remove(i));
        }
        if Instant::now() >= end {
            return None;
        }
        seen.extend(w.poll(Duration::from_millis(200)));
    }
}

#[test]
fn discovers_by_tag_and_reports_exit() {
    let (_d, home) = tmp_home();
    let mut g = Guard::default();
    let owner = ProcOwner::Other("tag-test".into());
    let deadline = mlc_protocol::now_ms() + 60_000;
    let env = tag_env("tag-run", &owner, LifetimeKind::Bounded, Some(deadline), Some("helper sleep"));
    let pid = g.spawn(&mut sleeper(&home, &env));
    let mut t = table("tag-run", &home);

    let mut started = Vec::new();
    assert!(scan_until(&mut t, |t, d| {
        started.extend(d.started.iter().copied());
        t.by_pid(pid).is_some()
    }));
    let tr = t.by_pid(pid).unwrap().clone();
    let key = tr.info.key;
    assert!(started.contains(&key), "reported in ScanDelta::started");
    assert_eq!(tr.info.tracked_via, TrackedVia::Tag);
    assert_eq!(tr.info.owner, owner);
    assert_eq!(tr.info.lifetime, LifetimeKind::Bounded);
    assert_eq!(tr.info.deadline_ms, Some(deadline));
    assert_eq!(tr.hinted_deadline_ms, Some(deadline));
    assert_eq!(tr.info.estimate, EstimateSource::Hint);
    assert_eq!(tr.info.signature, "helper sleep");
    assert_eq!(tr.info.ppid, std::process::id());
    assert_eq!(tr.info.pgid, pid, "own process group");
    assert_eq!(tr.info.argv.get(1).map(String::as_str), Some("--exact"));
    assert_eq!(tr.info.state, ProcState::Running);
    assert!(tr.info.mem_bytes > 0, "phys_footprint sampled");
    assert_eq!(t.run_of(&key), Some("tag-run"));
    assert!(t.orphans_of_other_runs().is_empty() || !t.orphans_of_other_runs().contains(&key));
    assert_eq!(t.owned_by(&owner).count(), 1);

    g.kill(pid);
    let mut exited = None;
    assert!(scan_until(&mut t, |_, d| {
        exited = d.exited.iter().find(|(k, _)| *k == key).cloned();
        exited.is_some()
    }));
    assert!(matches!(exited.unwrap().1, ProcState::Exited { .. }));
    // Reported once only.
    let d = t.scan(mlc_protocol::now_ms());
    assert!(!d.exited.iter().any(|(k, _)| *k == key));
    t.prune(mlc_protocol::now_ms() + 1_000, 60_000);
    assert!(t.get(&key).is_some(), "kept within keep_ms");
    t.prune(mlc_protocol::now_ms() + 120_000, 60_000);
    assert!(t.get(&key).is_none(), "pruned after keep_ms");
}

#[test]
fn ancestry_survives_reparenting_to_launchd() {
    let (_d, home) = tmp_home();
    let mut g = Guard::default();
    // Untagged (and /bin/sh's env is unreadable anyway): only registration +
    // ancestry can attribute the grandchild.
    let sh = g.spawn(
        Command::new("/bin/sh")
            .args(["-c", "/bin/sleep 30 & wait"])
            .env("MLC_HOME", &home)
            .env_remove(ENV_TAG)
            .stdin(Stdio::null())
            .process_group(0),
    );
    let mut t = table("anc-run", &home);
    let owner = ProcOwner::Other("anc-test".into());
    let deadline = mlc_protocol::now_ms() + 60_000;
    let sh_key = t.register(sh, owner.clone(), LifetimeKind::Bounded, Some(deadline), Some("sh".into())).expect("register");
    assert_eq!(t.get(&sh_key).unwrap().info.tracked_via, TrackedVia::Registered);

    let mut gc = None;
    assert!(
        scan_until(&mut t, |t, _| {
            gc = t.iter().find(|x| x.info.ppid == sh && x.info.tracked_via == TrackedVia::Ancestry).map(|x| x.info.key);
            gc.is_some()
        }),
        "grandchild found by ancestry"
    );
    let gc = gc.unwrap();
    g.extra.push((gc.pid, gc.start_us));
    {
        let x = t.get(&gc).unwrap();
        assert_eq!(x.info.owner, owner);
        assert_eq!(x.info.lifetime, LifetimeKind::Bounded);
        assert_eq!(x.info.deadline_ms, Some(deadline), "shares the parent's deadline");
        assert_eq!(x.info.argv, vec!["/bin/sleep", "30"]);
    }

    // Kill the intermediate parent: the grandchild is reparented to launchd.
    g.kill(sh);
    assert!(scan_until(&mut t, |t, _| {
        t.get(&sh_key).is_some_and(|x| matches!(x.info.state, ProcState::Exited { .. }))
            && t.get(&gc).is_some_and(|x| x.info.ppid != sh)
    }));
    let x = t.get(&gc).unwrap();
    assert_eq!(x.info.ppid, 1, "reparented to launchd");
    assert_eq!(x.info.state, ProcState::Running, "still tracked after reparenting");
    assert_eq!(x.info.owner, owner);
    assert_eq!(x.info.tracked_via, TrackedVia::Ancestry);

    // Clean up the grandchild (ours, identity-checked) and see it exit.
    assert!(system::bsd_info(gc.pid).is_some_and(|b| b.start_us == gc.start_us));
    assert!(system::signal(gc.pid, libc::SIGKILL).unwrap());
    assert!(scan_until(&mut t, |_, d| d.exited.iter().any(|(k, _)| *k == gc)));
}

#[test]
fn kqueue_fork_and_exit_notices() {
    let (_d, home) = tmp_home();
    let mut g = Guard::default();
    // The shell forks only after we write a line, so the watch is in place first.
    let sh = g.spawn(
        Command::new("/bin/sh")
            .args(["-c", "read x; /bin/sleep 30 & wait"])
            .env("MLC_HOME", &home)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0),
    );
    let mut t = table("kq-run", &home);
    let sh_key = t.adopt_launched(sh, ProcOwner::Daemon("kq".into()), LifetimeKind::Daemon).expect("adopt");
    assert_eq!(t.get(&sh_key).unwrap().info.tracked_via, TrackedVia::Launched);
    assert_eq!(t.run_of(&sh_key), Some("kq-run"));
    let d = t.scan(mlc_protocol::now_ms());
    assert!(d.started.contains(&sh_key), "launched processes are reported in the next delta");

    let mut w = ProcWatcher::new().expect("kqueue");
    let mut seen = Vec::new();
    w.watch(sh).unwrap();
    g.kid(sh).stdin.as_mut().unwrap().write_all(b"go\n").unwrap();
    assert!(poll_until(&mut w, &mut seen, |n| *n == ProcNotice::Forked { pid: sh }).is_some(), "fork notice");

    // Adopt the new child right away (before any scan).
    let end = Instant::now() + WAIT;
    let mut gc = None;
    while gc.is_none() && Instant::now() < end {
        gc = t.track_descendants(sh).into_iter().next();
        if gc.is_none() {
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    let gc = gc.expect("descendant adopted on fork");
    g.extra.push((gc.pid, gc.start_us));
    assert_eq!(t.get(&gc).unwrap().info.owner, ProcOwner::Daemon("kq".into()));
    assert_eq!(t.get(&gc).unwrap().info.tracked_via, TrackedVia::Ancestry);
    let d = t.scan(mlc_protocol::now_ms());
    assert!(d.started.contains(&gc), "reported once in the next delta");

    // A grandchild (not our child).
    w.watch(gc.pid).unwrap();
    // The forked sh child may still be exec'ing /bin/sleep; wait until it has.
    let end = Instant::now() + WAIT;
    while Instant::now() < end && system::proc_args(gc.pid).is_none_or(|a| a.argv.first().map(String::as_str) != Some("/bin/sleep")) {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(system::signal(gc.pid, libc::SIGKILL).unwrap());
    let n = poll_until(&mut w, &mut seen, |n| matches!(n, ProcNotice::Exited { pid, .. } if *pid == gc.pid)).expect("exit notice");
    let ProcNotice::Exited { status, .. } = n else { unreachable!() };
    // NOTE_EXITSTATUS may or may not be granted for a non-child: -1 = unknown.
    let expect = if status < 0 {
        ProcState::Exited { code: None, signal: None }
    } else {
        ProcState::Exited { code: None, signal: Some(libc::SIGKILL) }
    };
    assert_eq!(t.mark_exited(gc.pid, status), Some((gc, expect)));

    // Our child: real wait status. `wait` returns once the sleep died, then sh exits.
    let n = poll_until(&mut w, &mut seen, |n| matches!(n, ProcNotice::Exited { pid, .. } if *pid == sh)).expect("sh exit notice");
    let ProcNotice::Exited { status, .. } = n else { unreachable!() };
    assert!(status >= 0, "exit status known for our own child");
    let (k, st) = t.mark_exited(sh, status).unwrap();
    assert_eq!(k, sh_key);
    assert!(matches!(st, ProcState::Exited { code: Some(_), signal: None }), "{st:?}");
    // Already marked: the scan does not report these exits again.
    let d = t.scan(mlc_protocol::now_ms());
    assert!(!d.exited.iter().any(|(k, _)| *k == sh_key || *k == gc));
}

#[test]
fn the_watcher_reports_kill_signal_of_own_child() {
    let (_d, home) = tmp_home();
    let mut g = Guard::default();
    let pid = g.spawn(&mut sleeper(&home, &[]));
    let mut w = ProcWatcher::new().unwrap();
    let mut seen = Vec::new();
    w.watch(pid).unwrap();
    let _ = g.kid(pid).kill();
    let n = poll_until(&mut w, &mut seen, |n| matches!(n, ProcNotice::Exited { pid: p, .. } if *p == pid)).expect("exit notice");
    let ProcNotice::Exited { status, .. } = n else { unreachable!() };
    assert_eq!(mlc_subzero::proc::exit_state(status), ProcState::Exited { code: None, signal: Some(libc::SIGKILL) });
    g.kill(pid);
    // Watching a pid that is gone is a no-op.
    w.watch(pid).unwrap();
}

#[test]
fn usage_priority_and_signals_on_own_child() {
    let (_d, home) = tmp_home();
    let mut g = Guard::default();
    let pid = g.spawn(&mut sleeper(&home, &[]));
    std::thread::sleep(Duration::from_millis(100));
    let r = system::rusage(pid).expect("rusage");
    assert!(r.phys_footprint > 0, "non-zero footprint");
    // Linux counts in hundredths of a second, and starting takes less.
    assert!(r.cpu_ns > 0 || cfg!(target_os = "linux"), "some cpu time (dyld + runtime init)");
    let b = system::bsd_info(pid).unwrap();
    assert_eq!(b.ppid, std::process::id());
    assert_eq!(b.pgid, pid);
    assert!(system::child_pids(std::process::id()).contains(&pid));
    system::set_background(pid, true).unwrap();
    system::set_background(pid, false).unwrap();
    assert!(system::signal(pid, 0).unwrap());
    assert!(system::signal_group(pid, 0).unwrap());
    g.kill(pid);
    assert!(!system::signal(pid, 0).unwrap(), "ESRCH is Ok(false)");
    assert!(!system::signal_group(pid, 0).unwrap());
    assert!(system::rusage(pid).is_none());
    assert!(system::bsd_info(pid).is_none());
}

#[test]
fn registration_rules() {
    let (_d, home) = tmp_home();
    let mut g = Guard::default();
    let env = tag_env("reg-run", &ProcOwner::Cli, LifetimeKind::Bounded, None, Some("from-env"));
    let pid = g.spawn(&mut sleeper(&home, &env));
    let mut t = table("reg-run", &home);
    // Never ourselves, pid 0/1, or a vanished pid.
    assert!(t.register(std::process::id(), ProcOwner::Cli, LifetimeKind::Bounded, None, None).is_none());
    assert!(t.register(1, ProcOwner::Cli, LifetimeKind::Bounded, None, None).is_none());
    assert!(t.register(0, ProcOwner::Cli, LifetimeKind::Bounded, None, None).is_none());
    // Registration reads the env tag for run + signature, keeps the given owner.
    let owner = ProcOwner::Other("reg".into());
    let k = t.register(pid, owner.clone(), LifetimeKind::Lease, Some(5), None).unwrap();
    let x = t.get(&k).unwrap();
    assert_eq!(x.info.owner, owner);
    assert_eq!(x.info.signature, "from-env");
    assert_eq!(x.info.lifetime, LifetimeKind::Lease);
    assert_eq!(x.info.deadline_ms, None, "no deadline for lease processes");
    assert_eq!(x.hinted_deadline_ms, Some(5));
    assert_eq!(t.run_of(&k), Some("reg-run"));
    // Re-registration re-attributes in place.
    let k2 = t.register(pid, ProcOwner::Ui, LifetimeKind::Bounded, Some(7), Some("x".into())).unwrap();
    assert_eq!(k, k2);
    assert_eq!(t.len(), 1);
    let x = t.get(&k).unwrap();
    assert_eq!((x.info.owner.clone(), x.info.deadline_ms, x.info.signature.as_str()), (ProcOwner::Ui, Some(7), "x"));
    let d = t.scan(mlc_protocol::now_ms());
    assert_eq!(d.started.iter().filter(|s| **s == k).count(), 1);
    g.kill(pid);
    assert!(t.register(pid, ProcOwner::Cli, LifetimeKind::Bounded, None, None).is_none());
}

#[test]
fn own_argv_and_env() {
    let a = system::proc_args(std::process::id()).expect("own procargs");
    let argv: Vec<String> = std::env::args().collect();
    assert_eq!(a.argv, argv);
    for k in ["HOME", "PATH"] {
        if let Ok(v) = std::env::var(k) {
            assert_eq!(a.env_get(k), Some(v.as_str()), "{k}");
        }
    }
    let b = system::bsd_info(std::process::id()).unwrap();
    assert!(!b.comm.is_empty());
    let hw = system::hardware();
    assert!(hw.cores >= hw.perf_cores && hw.perf_cores >= 1, "{hw:?}");
    assert!(hw.mem_bytes >= 1 << 30);
    assert!(!hw.cpu_model.is_empty());
}
