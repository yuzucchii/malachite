//! Thin, safe wrappers over the macOS process APIs (libproc / sysctl / kqueue).
//! Every function is best-effort: a process that vanished or is not ours
//! yields `None` / `Err`, never a panic.

use mlc_protocol::subzero::Hardware;
use std::io;

/// `PROC_PIDTBSDINFO` subset.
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

/// `KERN_PROCARGS2`: argv and environment of a same-uid process.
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

/// `proc_pid_rusage(RUSAGE_INFO_V4)` subset.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rusage {
    /// Physical footprint (includes GPU/IOSurface memory on Apple silicon).
    pub phys_footprint: u64,
    /// User + system CPU time, nanoseconds.
    pub cpu_ns: u64,
    pub disk_read: u64,
    pub disk_write: u64,
}

/// All pids on the system (`proc_listallpids`).
pub fn list_pids() -> Vec<u32> { todo!("proc/darwin workstream") }

/// Direct children of `pid` (`proc_listchildpids`).
pub fn child_pids(_pid: u32) -> Vec<u32> { todo!("proc/darwin workstream") }

pub fn bsd_info(_pid: u32) -> Option<BsdInfo> { todo!("proc/darwin workstream") }

pub fn proc_args(_pid: u32) -> Option<ProcArgs> { todo!("proc/darwin workstream") }

pub fn rusage(_pid: u32) -> Option<Rusage> { todo!("proc/darwin workstream") }

/// Background QoS on/off (`setpriority(PRIO_DARWIN_PROCESS, pid, PRIO_DARWIN_BG | 0)`):
/// efficiency cores + throttled I/O.
pub fn set_background(_pid: u32, _on: bool) -> io::Result<()> { todo!("proc/darwin workstream") }

/// `kill(pid, sig)`. ESRCH is `Ok(false)`.
pub fn signal(_pid: u32, _sig: i32) -> io::Result<bool> { todo!("proc/darwin workstream") }

/// `killpg(pgid, sig)`. ESRCH is `Ok(false)`. Refuses pgid ≤ 1.
pub fn signal_group(_pgid: u32, _sig: i32) -> io::Result<bool> { todo!("proc/darwin workstream") }

/// Machine description (`hw.ncpu`, `hw.perflevel{0,1}.physicalcpu`, `hw.memsize`,
/// `machdep.cpu.brand_string`).
pub fn hardware() -> Hardware { todo!("proc/darwin workstream") }

/// kqueue `EVFILT_PROC` (`NOTE_EXIT | NOTE_FORK`) watcher: fast exit/fork notices
/// on top of the periodic scan. Not `Sync`; owned by the supervisor's scan thread.
pub struct ProcWatcher {
    _kq: i32,
}

/// One kqueue notice.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProcNotice {
    Exited { pid: u32, status: i32 },
    Forked { pid: u32 },
}

impl ProcWatcher {
    pub fn new() -> io::Result<Self> { todo!("proc/darwin workstream") }
    /// Start watching `pid` (no-op if it already exited).
    pub fn watch(&mut self, _pid: u32) -> io::Result<()> { todo!("proc/darwin workstream") }
    /// Wait up to `timeout` for notices.
    pub fn poll(&mut self, _timeout: std::time::Duration) -> Vec<ProcNotice> { todo!("proc/darwin workstream") }
}
