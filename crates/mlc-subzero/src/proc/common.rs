//! What the process modules of all systems share: the types, signals, and how our own children ended.

use mlc_protocol::subzero::ProcState;
use std::io;

pub use mlc_protocol::process::group_alive;

/// What a process is (`PROC_PIDTBSDINFO` on macOS, `/proc/<pid>/stat` on Linux).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BsdInfo {
    pub pid: u32,
    pub ppid: u32,
    pub pgid: u32,
    pub uid: u32,
    /// Start time, microseconds since the epoch (with `pid`, the process identity).
    pub start_us: u64,
    pub comm: String,
}

/// argv and environment of a same-uid process.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProcArgs {
    pub argv: Vec<String>,
    pub env: Vec<(String, String)>,
}

impl ProcArgs {
    pub fn env_get(&self, key: &str) -> Option<&str> {
        self.env.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
    }
}

/// What a process uses.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rusage {
    /// The memory it causes, without what it only shares (on Apple silicon GPU/IOSurface memory included).
    pub phys_footprint: u64,
    /// User + system CPU time, nanoseconds.
    pub cpu_ns: u64,
    pub disk_read: u64,
    pub disk_write: u64,
}

/// One notice of a [`ProcWatcher`](super::ProcWatcher).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProcNotice {
    /// `status` is the wait(2) status when known (the process was a child of
    /// the watcher's process), `-1` otherwise.
    Exited { pid: u32, status: i32 },
    /// `pid` forked a child (the child's pid is not reported: rescan `child_pids(pid)`).
    Forked { pid: u32 },
}

/// A pid as the C APIs want it, refusing values that would change meaning
/// (`0` = self / own group, negative = group / everyone).
pub(super) fn c_pid(pid: u32) -> Option<libc::pid_t> {
    if pid == 0 || pid > i32::MAX as u32 {
        None
    } else {
        Some(pid as libc::pid_t)
    }
}

pub(super) fn refuse(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, what.to_string())
}

fn kill_result(ret: libc::c_int) -> io::Result<bool> {
    if ret == 0 {
        return Ok(true);
    }
    let e = io::Error::last_os_error();
    if e.raw_os_error() == Some(libc::ESRCH) {
        Ok(false)
    } else {
        Err(e)
    }
}

/// `kill(pid, sig)`. ESRCH is `Ok(false)`. Refuses pid ≤ 1.
pub fn signal(pid: u32, sig: i32) -> io::Result<bool> {
    let p = c_pid(pid).filter(|&p| p > 1).ok_or_else(|| refuse("refusing to signal pid <= 1"))?;
    // SAFETY: plain syscall with a positive pid.
    kill_result(unsafe { libc::kill(p, sig) })
}

/// `killpg(pgid, sig)`. ESRCH is `Ok(false)`. Refuses pgid ≤ 1 and the
/// caller's own process group (a supervisor must never signal itself).
pub fn signal_group(pgid: u32, sig: i32) -> io::Result<bool> {
    let g = c_pid(pgid).filter(|&g| g > 1).ok_or_else(|| refuse("refusing to signal pgid <= 1"))?;
    // SAFETY: plain syscall.
    if g == unsafe { libc::getpgrp() } {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "refusing to signal own process group"));
    }
    // SAFETY: plain syscall with a positive pgid.
    kill_result(unsafe { libc::killpg(g, sig) })
}

/// Exit state of a direct child without reaping it (`None` while it runs).
pub fn peek_exit(pid: u32) -> Option<ProcState> {
    let p = c_pid(pid)?;
    // SAFETY: siginfo_t is plain old data; waitid only writes into it.
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    let r = unsafe { libc::waitid(libc::P_PID, p as libc::id_t, &mut info, libc::WEXITED | libc::WNOHANG | libc::WNOWAIT) };
    let (who, status) = child_of(&info);
    if r != 0 || who != p {
        return None;
    }
    Some(match info.si_code {
        libc::CLD_EXITED => ProcState::Exited { code: Some(status), signal: None },
        _ => ProcState::Exited { code: None, signal: Some(status) },
    })
}

#[cfg(target_os = "macos")]
fn child_of(info: &libc::siginfo_t) -> (libc::pid_t, i32) { (info.si_pid, info.si_status) }

/// The fields of a child that ended lie in a union here.
#[cfg(target_os = "linux")]
fn child_of(info: &libc::siginfo_t) -> (libc::pid_t, i32) {
    // SAFETY: waitid filled the fields of a child, or left the zeroes we gave it.
    unsafe { (info.si_pid(), info.si_status()) }
}
