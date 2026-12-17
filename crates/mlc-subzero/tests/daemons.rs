//! DaemonRunner end to end with real `/bin/bash` daemons under a temp `MLC_HOME`.
//!
//! Time is driven by the `now` passed to `tick` (so backoff / KILL grace don't
//! need real waiting); process exits are real. Every daemon is stopped before a
//! test returns (and `DaemonRunner`'s Drop stops anything left on panic).

use mlc_protocol::subzero::*;
use mlc_subzero::daemons::*;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

struct Home {
    _tmp: tempfile::TempDir,
    home: PathBuf,
}

impl Home {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().canonicalize().unwrap();
        fs::create_dir_all(home.join("daemons")).unwrap();
        Self { _tmp: tmp, home }
    }
    fn set(&self) -> DaemonSet { DaemonSet::new(self.home.join("daemons")) }
    fn script(&self, name: &str, body: &str) {
        fs::write(self.set().script_path(name), format!("#!/usr/bin/env bash\n{body}\n")).unwrap();
        self.set().enable(name).unwrap();
    }
    fn runner(&self) -> DaemonRunner { DaemonRunner::new(self.set(), self.home.join("bin"), "run1".into()) }
    fn path(&self, f: &str) -> PathBuf { self.home.join(f) }
}

fn info<'a>(infos: &'a [DaemonInfo], name: &str) -> &'a DaemonInfo {
    infos.iter().find(|i| i.name == name).unwrap_or_else(|| panic!("no daemon {name}"))
}

/// Tick at a fixed `now` until `cond` holds (real time ≤ 10s).
fn tick_until(r: &mut DaemonRunner, now: u64, what: &str, cond: impl Fn(&[DaemonInfo]) -> bool) -> Vec<DaemonInfo> {
    let start = Instant::now();
    loop {
        r.tick(now);
        let i = r.info();
        if cond(&i) {
            return i;
        }
        assert!(start.elapsed() < Duration::from_secs(10), "timed out waiting for {what}: {i:#?}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn wait_file(p: &Path) -> String {
    let start = Instant::now();
    loop {
        if let Ok(s) = fs::read_to_string(p) {
            return s;
        }
        assert!(start.elapsed() < Duration::from_secs(10), "timed out waiting for {}", p.display());
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn pid_alive(pid: u32) -> bool { unsafe { libc::kill(pid as libc::pid_t, 0) == 0 } }

/// Our grandchildren are reparented to launchd, which reaps them shortly after death.
fn wait_dead(pid: u32) {
    let start = Instant::now();
    while pid_alive(pid) {
        assert!(start.elapsed() < Duration::from_secs(5), "pid {pid} still alive");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn read_pid(p: &Path) -> u32 { wait_file(p).trim().parse().unwrap() }

#[test]
fn starts_with_tag_env_and_stops_when_disabled() {
    let h = Home::new();
    h.script("envd", "# mlc: description=\"env dumper\" restart=always\nenv > \"$MLC_HOME/env.tmp\" && mv \"$MLC_HOME/env.tmp\" \"$MLC_HOME/env.out\"\nexec sleep 30");
    let mut r = h.runner();
    let d = r.tick(0);
    assert_eq!(d.started.len(), 1);
    let (name, pid) = d.started[0].clone();
    assert_eq!(name, "envd");
    assert!(d.changed.iter().any(|i| i.name == "envd" && i.running.is_some()));
    // Own process group.
    assert_eq!(unsafe { libc::getpgid(pid as libc::pid_t) }, pid as libc::pid_t);

    let env = wait_file(&h.path("env.out"));
    let has = |k: &str, v: &str| env.lines().any(|l| l == format!("{k}={v}"));
    assert!(has(ENV_TAG, "run1/daemon:envd"), "{env}");
    assert!(has(ENV_LIFETIME, "daemon"), "{env}");
    assert!(has(ENV_RUN, "run1"), "{env}");
    assert!(has("MLC_HOME", &h.home.to_string_lossy()), "{env}");
    assert!(has("MLC_BIN_DIR", &h.home.join("bin").to_string_lossy()), "{env}");
    assert!(!env.lines().any(|l| l.starts_with(ENV_DEADLINE)), "{env}");

    let i = r.info();
    let i = info(&i, "envd");
    assert!(i.enabled);
    assert_eq!(i.header.description.as_deref(), Some("env dumper"));
    let key = i.running.expect("running");
    assert_eq!(key.pid, pid);
    assert!(key.start_us > 0);
    assert!(h.path("subzero/envd.log").exists());

    // Ticks while healthy don't restart it.
    assert!(r.tick(500).started.is_empty());

    r.set().disable("envd").unwrap();
    let d = r.tick(1_000);
    assert!(d.started.is_empty());
    let i = tick_until(&mut r, 1_000, "stopped", |i| info(i, "envd").running.is_none());
    assert!(!info(&i, "envd").enabled);
    assert_eq!(info(&i, "envd").last_exit, Some(ProcState::Exited { code: None, signal: Some(libc::SIGTERM) }));
    assert!(!pid_alive(pid));
    // Disabled stays down.
    assert!(r.tick(100_000).started.is_empty());
}

#[test]
fn crash_restarts_with_backoff_then_gives_up() {
    let h = Home::new();
    h.script("crashy", "# mlc: restart=on-failure\necho boom; exit 3");
    let mut r = h.runner();
    let mut now = 0;
    assert_eq!(r.tick(now).started.len(), 1);
    let expected_delays = [1_000, 2_000, 4_000, 8_000];
    for (n, delay) in expected_delays.iter().enumerate() {
        tick_until(&mut r, now, "crash", |i| info(i, "crashy").running.is_none() && info(i, "crashy").last_exit.is_some());
        assert!(r.tick(now + delay - 1).started.is_empty(), "restart #{} before its backoff", n + 1);
        now += delay;
        let d = r.tick(now);
        assert_eq!(d.started.len(), 1, "restart #{} at +{delay}ms", n + 1);
        assert_eq!(info(&r.info(), "crashy").restarts, n as u32 + 1);
    }
    // Fifth failure within 2 minutes: give up.
    tick_until(&mut r, now, "fifth crash", |i| info(i, "crashy").running.is_none());
    assert!(r.gave_up("crashy"));
    assert!(r.tick(now + 1_000_000).started.is_empty());
    let i = r.info();
    assert_eq!(info(&i, "crashy").last_exit, Some(ProcState::Exited { code: Some(3), signal: None }));
    assert_eq!(info(&i, "crashy").restarts, 4);
    let log = fs::read_to_string(r.log_path("crashy")).unwrap();
    assert_eq!(log.matches("boom").count(), 5, "{log}");

    // A manual restart clears the give-up.
    r.restart("crashy").unwrap();
    assert!(!r.gave_up("crashy"));
    assert_eq!(r.tick(now + 1_000_001).started.len(), 1);
    tick_until(&mut r, now + 1_000_001, "crash after restart", |i| info(i, "crashy").running.is_none());
}

#[test]
fn clean_exit_with_on_failure_is_not_restarted() {
    let h = Home::new();
    h.script("oneshot", "exit 0");
    h.script("forever", "# mlc: restart=always\nexit 0");
    let mut r = h.runner();
    assert_eq!(r.tick(0).started.len(), 2);
    tick_until(&mut r, 0, "both exited", |i| r_is_idle(i) && i.iter().all(|d| d.last_exit.is_some()));
    let d = r.tick(60_000);
    assert_eq!(d.started.iter().map(|s| s.0.as_str()).collect::<Vec<_>>(), vec!["forever"]);
    tick_until(&mut r, 60_000, "forever exited", |i| info(i, "forever").running.is_none());
    // Re-enabling resets a finished daemon.
    r.set().disable("oneshot").unwrap();
    r.tick(61_000);
    r.set().enable("oneshot").unwrap();
    assert!(r.tick(62_000).started.iter().any(|s| s.0 == "oneshot"));
    tick_until(&mut r, 62_000, "oneshot exited", |i| info(i, "oneshot").running.is_none());
}

#[test]
fn leader_exit_terminates_its_leftovers() {
    let h = Home::new();
    h.script(
        "leaky",
        "# mlc: restart=never\nsleep 300 &\necho $! > \"$MLC_HOME/c.tmp\" && mv \"$MLC_HOME/c.tmp\" \"$MLC_HOME/c.pid\"\nsleep 0.2\nexit 1",
    );
    let mut r = h.runner();
    let pid = r.tick(0).started[0].1;
    let child = read_pid(&h.path("c.pid"));
    assert!(pid_alive(child));
    // The leader stays unreaped (a zombie holding its pgid) until its group is empty.
    tick_until(&mut r, 0, "leader reaped", |_| !pid_alive(pid));
    assert!(!pid_alive(child));
    let i = r.info();
    assert_eq!(info(&i, "leaky").last_exit, Some(ProcState::Exited { code: Some(1), signal: None }));
    assert!(r.tick(1_000_000).started.is_empty(), "restart=never");
}

fn r_is_idle(i: &[DaemonInfo]) -> bool { i.iter().all(|d| d.running.is_none()) }

#[test]
fn disabled_daemon_ignoring_term_is_killed_after_grace() {
    let h = Home::new();
    h.script(
        "stubborn",
        "trap '' TERM\necho $$ > \"$MLC_HOME/s.tmp\" && mv \"$MLC_HOME/s.tmp\" \"$MLC_HOME/s.pid\"\nwhile :; do sleep 0.05; done",
    );
    let mut r = h.runner();
    let pid = r.tick(0).started[0].1;
    // Wait until the trap is installed.
    assert_eq!(read_pid(&h.path("s.pid")), pid);
    r.set().disable("stubborn").unwrap();
    r.tick(10_000); // TERM
    std::thread::sleep(Duration::from_millis(300));
    r.tick(10_000 + STOP_GRACE_MS - 1);
    assert!(pid_alive(pid), "TERM is ignored, KILL not due yet");
    assert!(info(&r.info(), "stubborn").running.is_some());
    r.tick(10_000 + STOP_GRACE_MS); // KILL
    let i = tick_until(&mut r, 10_000 + STOP_GRACE_MS, "killed", |i| info(i, "stubborn").running.is_none());
    assert_eq!(info(&i, "stubborn").last_exit, Some(ProcState::Exited { code: None, signal: Some(libc::SIGKILL) }));
    assert!(!pid_alive(pid));
}

#[test]
fn stop_all_leaves_no_process() {
    let h = Home::new();
    h.script(
        "nice",
        "# mlc: restart=always\nsleep 300 &\necho $! > \"$MLC_HOME/a.tmp\" && mv \"$MLC_HOME/a.tmp\" \"$MLC_HOME/a.pid\"\nexec sleep 300",
    );
    h.script(
        "stubborn",
        "trap '' TERM\nsleep 300 &\necho $! > \"$MLC_HOME/b.tmp\" && mv \"$MLC_HOME/b.tmp\" \"$MLC_HOME/b.pid\"\nwhile :; do sleep 0.05; done",
    );
    let mut r = h.runner();
    let started = r.tick(0).started;
    assert_eq!(started.len(), 2);
    let mut pids: Vec<u32> = started.iter().map(|s| s.1).collect();
    pids.push(read_pid(&h.path("a.pid")));
    pids.push(read_pid(&h.path("b.pid")));
    assert!(pids.iter().all(|&p| pid_alive(p)));

    let t = Instant::now();
    r.stop_all(Duration::from_millis(500));
    assert!(t.elapsed() < Duration::from_secs(4), "stop_all is bounded");
    for p in pids {
        wait_dead(p);
    }
    let i = r.info();
    assert!(r_is_idle(&i), "{i:#?}");
    // Halted: nothing starts again.
    assert!(r.tick(1_000_000).started.is_empty());
    assert!(r.restart("nice").is_err());
}

#[test]
fn manual_restart_of_running_daemon() {
    let h = Home::new();
    h.script("svc", "# mlc: restart=never\nexec sleep 300");
    let mut r = h.runner();
    let pid1 = r.tick(0).started[0].1;
    r.restart("svc").unwrap();
    let start = Instant::now();
    let pid2 = loop {
        let d = r.tick(100);
        if let Some(s) = d.started.first() {
            break s.1;
        }
        assert!(start.elapsed() < Duration::from_secs(10), "no restart");
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_ne!(pid1, pid2);
    assert!(!pid_alive(pid1));
    assert_eq!(info(&r.info(), "svc").restarts, 1);
    assert!(r.restart("nope").is_err());
    r.stop_all(Duration::from_secs(2));
    wait_dead(pid2);
}
