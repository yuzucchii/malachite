//! A parent that is killed leaves nothing over: not a daemon whose first process dies, and not sub-zero itself, which the
//! system then starts again. These tests run the real `subzero` program in a temp dir.

use mlc_protocol::subzero::*;
use mlc_subzero::proc::system;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const WAIT: Duration = Duration::from_secs(20);

/// Starts one `sleep` in its process group and one in a session of its own, which no signal to the group reaches.
const NEST: &str = r#"#!/usr/bin/env bash
# mlc: description="leaves things over" restart=on-failure
sleep 300 &
echo $! > "$MLC_HOME/in-group.tmp"
perl -MPOSIX -e 'POSIX::setsid(); exec "sleep", "300"' &
echo $! > "$MLC_HOME/own-session.tmp"
echo $$ > "$MLC_HOME/leader.tmp"
for f in in-group own-session leader; do mv "$MLC_HOME/$f.tmp" "$MLC_HOME/$f"; done
wait
"#;

struct Home {
    _tmp: tempfile::TempDir,
    dir: PathBuf,
    subzero: Option<Child>,
    /// (pid, start) of everything a test saw, for the end of a failed one.
    seen: Vec<(u32, u64)>,
}

impl Home {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().canonicalize().unwrap();
        let set = mlc_subzero::daemons::DaemonSet::new(dir.join("daemons"));
        set.ensure_defaults().unwrap();
        std::fs::write(set.script_path("nest"), NEST).unwrap();
        set.enable("nest").unwrap();
        Self { _tmp: tmp, dir, subzero: None, seen: Vec::new() }
    }

    fn start(&mut self) -> u32 {
        let mut c = Command::new(env!("CARGO_BIN_EXE_subzero"));
        c.arg("run").env("MLC_HOME", &self.dir).env_remove("MLC_SUBZERO_SOCKET").env_remove("DISPLAY").env_remove("WAYLAND_DISPLAY");
        for v in [ENV_TAG, ENV_RUN, ENV_LIFETIME, ENV_DEADLINE, ENV_SIG] {
            c.env_remove(v);
        }
        let child = c.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
        let pid = child.id();
        self.subzero = Some(child);
        pid
    }

    /// The process a file names, once it is not `not`.
    fn process(&mut self, file: &str, not: u32) -> (u32, u64) {
        let path = self.dir.join(file);
        let read = || std::fs::read_to_string(&path).ok()?.trim().parse::<u32>().ok().filter(|&p| p != not);
        let pid = until(read).unwrap_or_else(|| panic!("no new {file}; {}", log(&self.dir)));
        let start = system::bsd_info(pid).unwrap_or_else(|| panic!("{file} runs")).start_us;
        self.seen.push((pid, start));
        (pid, start)
    }

    fn nest(&mut self, not: u32) -> [(u32, u64); 3] {
        // The leader's file is there last.
        let leader = self.process("leader", not);
        [leader, self.process("in-group", 0), self.process("own-session", 0)]
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        if let Some(mut c) = self.subzero.take() {
            let _ = system::signal(c.id(), libc::SIGTERM);
            let ended = until(|| c.try_wait().ok().flatten());
            if ended.is_none() {
                let _ = c.kill();
                let _ = c.wait();
            }
        }
        for &(pid, start) in &self.seen {
            if alive((pid, start)) {
                let _ = system::signal(pid, libc::SIGKILL);
            }
        }
    }
}

fn until<T>(mut f: impl FnMut() -> Option<T>) -> Option<T> {
    let end = Instant::now() + WAIT;
    loop {
        if let Some(v) = f() {
            return Some(v);
        }
        if Instant::now() > end {
            return None;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn alive((pid, start): (u32, u64)) -> bool {
    system::bsd_info_ext(pid).is_some_and(|(b, ended)| b.start_us == start && ended.is_none())
}

fn log(home: &Path) -> String { std::fs::read_to_string(home.join("subzero/subzero.log")).unwrap_or_default() }

fn assert_ends(home: &Home, p: (u32, u64), what: &str) {
    assert!(until(|| (!alive(p)).then_some(())).is_some(), "{what} still runs: {}", log(&home.dir));
}

#[test]
fn a_killed_sub_zero_leaves_nothing_to_the_next_one() {
    let mut h = Home::new();
    h.start();
    let old = h.nest(0);
    let mut first = h.subzero.take().unwrap();
    first.kill().unwrap();
    first.wait().unwrap();
    assert!(old.iter().all(|&p| alive(p)), "nobody ended them");

    h.start();
    for (p, what) in old.into_iter().zip(["the daemon", "its child", "its child in a session of its own"]) {
        assert_ends(&h, p, what);
    }
    // And the daemon runs again.
    assert!(h.nest(old[0].0).iter().all(|&p| alive(p)));
}

#[test]
fn an_ended_sub_zero_takes_everything_along() {
    let mut h = Home::new();
    let pid = h.start();
    let all = h.nest(0);
    assert!(system::signal(pid, libc::SIGTERM).unwrap());
    let mut c = h.subzero.take().unwrap();
    assert!(until(|| c.try_wait().unwrap()).is_some(), "it ends in time");
    assert!(!all.into_iter().any(alive), "all gone when it is");
}

#[test]
fn a_killed_daemon_leaves_nothing_that_nobody_watches() {
    let mut h = Home::new();
    let pid = h.start();
    let old = h.nest(0);
    assert!(system::signal(old[0].0, libc::SIGKILL).unwrap());
    assert_ends(&h, old[1], "its child");
    assert!(h.nest(old[0].0).iter().all(|&p| alive(p)), "it runs again");
    // What went into a session of its own is still in sub-zero's list, and ends with it at the latest.
    assert!(alive(old[2]));
    assert!(system::signal(pid, libc::SIGTERM).unwrap());
    let mut c = h.subzero.take().unwrap();
    assert!(until(|| c.try_wait().unwrap()).is_some(), "it ends in time");
    assert!(!h.seen.iter().any(|&p| alive(p)), "all gone when it is");
}
