//! The process module of Linux: `/proc`, pidfds, `nice` and I/O classes. The same functions as `darwin`.
//! Every function is best-effort: a process that vanished or is not ours
//! yields `None` / `Err`, never a panic.

pub use super::common::{BsdInfo, ProcArgs, ProcNotice, Rusage, group_alive, peek_exit, signal, signal_group};
use super::common::{c_pid, refuse};
use mlc_protocol::process::{self, Stat};
use mlc_protocol::subzero::Hardware;
use std::collections::HashMap;
use std::fs;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::MetadataExt;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// All pids on the system.
pub fn list_pids() -> Vec<u32> { process::pids() }

/// Direct children of `pid`.
pub fn child_pids(pid: u32) -> Vec<u32> {
    let Ok(threads) = fs::read_dir(format!("/proc/{pid}/task")) else { return Vec::new() };
    let mut out = Vec::new();
    for t in threads.flatten() {
        match fs::read_to_string(t.path().join("children")) {
            Ok(s) => out.extend(s.split_ascii_whitespace().filter_map(|p| p.parse::<u32>().ok())),
            // The thread is gone, or this kernel was built without the file: then ask every process for its parent.
            Err(_) if t.path().exists() => {
                out = list_pids().into_iter().filter(|&p| Stat::read(p).is_some_and(|s| s.ppid == pid)).collect();
                break;
            }
            Err(_) => {}
        }
    }
    out.sort_unstable();
    out.dedup();
    out
}

pub fn bsd_info(pid: u32) -> Option<BsdInfo> { bsd_info_ext(pid).map(|(b, _)| b) }

/// [`bsd_info`] plus, for a process that ended but was not collected, its wait status.
pub fn bsd_info_ext(pid: u32) -> Option<(BsdInfo, Option<i32>)> {
    let s = Stat::read(pid)?;
    // The folder belongs to the effective user of the process.
    let uid = fs::metadata(format!("/proc/{pid}")).ok()?.uid();
    let ended = s.ended().then(|| wait_status(&s, uid));
    Some((BsdInfo { pid, ppid: s.ppid, pgid: s.pgid, uid, start_us: start_us(s.start_ticks), comm: s.comm }, ended))
}

/// The kernel shows how a process ended only to its own user; everybody else reads 0, which would look like success.
fn wait_status(s: &Stat, uid: u32) -> i32 {
    // SAFETY: getuid has no preconditions.
    if uid == unsafe { libc::getuid() } { s.exit_code } else { -1 }
}

fn sysconf(name: libc::c_int, default: u64) -> u64 {
    // SAFETY: plain query.
    let v = unsafe { libc::sysconf(name) };
    if v > 0 { v as u64 } else { default }
}

fn ticks_per_second() -> u64 {
    static HZ: OnceLock<u64> = OnceLock::new();
    *HZ.get_or_init(|| sysconf(libc::_SC_CLK_TCK, 100))
}

// ── start time ──
//
// The kernel counts it from the start of the machine, the callers want the time of day. The difference between the two
// changes when somebody sets the clock, or when Windows wakes up and WSL corrects its own. A process must keep the start
// time it was first seen with (it is half of its identity), so the old difference stays in use for all processes that
// started before the change, and only later ones get the new one.

/// From this moment since the start of the machine on, the time of day is that much later. Microseconds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Epoch {
    since_boot: i64,
    offset: i64,
}

/// A smaller difference is the noise of reading two clocks, not a clock that was set.
const CLOCK_WAS_SET_US: i64 = 100_000;

fn clock_us(id: libc::clockid_t) -> i64 {
    let mut t = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: a valid out pointer.
    unsafe { libc::clock_gettime(id, &mut t) };
    t.tv_sec as i64 * 1_000_000 + t.tv_nsec as i64 / 1_000
}

/// The time since the start of the machine, and how much later the time of day is. `None`: this thread was interrupted
/// between the readings each time.
fn read_clocks() -> Option<(i64, i64)> {
    (0..3).find_map(|_| {
        let before = clock_us(libc::CLOCK_REALTIME);
        let boot = clock_us(libc::CLOCK_BOOTTIME);
        let after = clock_us(libc::CLOCK_REALTIME);
        (0..1_000).contains(&(after - before)).then_some((boot, before + (after - before) / 2 - boot))
    })
}

fn offset_for(epochs: &mut Vec<Epoch>, clocks: Option<(i64, i64)>, started: i64) -> i64 {
    match (epochs.last(), clocks) {
        (None, Some((_, offset))) => epochs.push(Epoch { since_boot: 0, offset }),
        (Some(last), Some((now, offset))) if (offset - last.offset).abs() > CLOCK_WAS_SET_US => epochs.push(Epoch { since_boot: now, offset }),
        _ => {}
    }
    let of = epochs.iter().rev().find(|e| e.since_boot <= started).or(epochs.first());
    of.map_or_else(|| clock_us(libc::CLOCK_REALTIME) - clock_us(libc::CLOCK_BOOTTIME), |e| e.offset)
}

/// Ticks since the start of the machine → microseconds since the epoch: the end of the tick, so that a process never
/// seems to have started before a file that was there before it.
fn start_us(ticks: u64) -> u64 {
    static EPOCHS: Mutex<Vec<Epoch>> = Mutex::new(Vec::new());
    let since_boot = ((ticks as i64 + 1) * 1_000_000) / ticks_per_second() as i64 - 1;
    let mut epochs = EPOCHS.lock().unwrap_or_else(|e| e.into_inner());
    (offset_for(&mut epochs, read_clocks(), since_boot) + since_boot).max(0) as u64
}

// ── what it runs and uses ──

fn strings(buf: &[u8]) -> impl Iterator<Item = String> + '_ {
    let buf = buf.strip_suffix(&[0]).unwrap_or(buf);
    buf.split(|&b| b == 0).filter(|_| !buf.is_empty()).map(|s| String::from_utf8_lossy(s).into_owned())
}

/// `/proc/<pid>/cmdline` and `environ`: argv and environment of a same-uid process. Linux shows the environment of
/// every program, also of `/bin/bash` (macOS hides it).
pub fn proc_args(pid: u32) -> Option<ProcArgs> {
    let read = |file: &str| fs::read(format!("/proc/{pid}/{file}")).unwrap_or_default();
    for _ in 0..4 {
        let (argv, env) = (read("cmdline"), read("environ"));
        if !(argv.is_empty() && env.is_empty()) {
            return Some(parse_args(&argv, &env));
        }
        // Both are empty for a moment while a program is started, and then its tag must not be missed.
        if Stat::read(pid).is_none_or(|s| s.ended()) {
            return None;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    None
}

fn parse_args(argv: &[u8], env: &[u8]) -> ProcArgs {
    let pair = |s: String| match s.split_once('=') {
        Some((k, v)) => (k.to_string(), v.to_string()),
        None => (s, String::new()),
    };
    ProcArgs { argv: strings(argv).collect(), env: strings(env).filter(|s| !s.is_empty()).map(pair).collect() }
}

/// Shared memory up to this size is not worth a closer look.
const SHARED_IS_LITTLE: u64 = 16 << 20;

fn kb_of(text: &str, key: &str) -> u64 {
    let line = text.lines().find_map(|l| l.strip_prefix(key)?.trim().strip_suffix("kB")?.trim().parse::<u64>().ok());
    line.unwrap_or(0) * 1024
}

/// The memory that is there because of the process: its own pages, also those that were swapped out, but not the
/// program files it maps. Of memory shared with others (a browser, a database) it gets its share.
fn footprint(pid: u32, status: &str) -> u64 {
    let own = kb_of(status, "RssAnon:") + kb_of(status, "VmSwap:");
    let shared = kb_of(status, "RssShmem:");
    if shared <= SHARED_IS_LITTLE {
        return own + shared;
    }
    // Only here: the kernel walks through all pages of the process for it.
    match fs::read_to_string(format!("/proc/{pid}/smaps_rollup")) {
        Ok(s) if s.contains("Pss_Shmem:") => own + kb_of(&s, "Pss_Shmem:"),
        _ => own + shared,
    }
}

pub fn rusage(pid: u32) -> Option<Rusage> {
    let s = Stat::read(pid).filter(|s| !s.ended())?;
    let status = fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    let io = fs::read_to_string(format!("/proc/{pid}/io")).unwrap_or_default();
    let bytes = |key: &str| io.lines().find_map(|l| l.strip_prefix(key)?.trim().parse().ok()).unwrap_or(0);
    Some(Rusage {
        phys_footprint: footprint(pid, &status),
        cpu_ns: s.cpu_ticks.saturating_mul(1_000_000_000 / ticks_per_second()),
        disk_read: bytes("read_bytes:"),
        disk_write: bytes("write_bytes:"),
    })
}

// ── priority ──

/// What a process in the background is moved down by, of 19: it gets about a tenth of a core others want too.
const BACKGROUND_NICE: i32 = 10;

const IOPRIO_WHO_PROCESS: libc::c_int = 1;
const IOPRIO_CLASS_SHIFT: i32 = 13;
/// Reads and writes only when nobody else does.
const IOPRIO_CLASS_IDLE: i32 = 3;

fn ioprio(tid: i32) -> io::Result<i32> {
    // SAFETY: plain syscall.
    let r = unsafe { libc::syscall(libc::SYS_ioprio_get, IOPRIO_WHO_PROCESS, tid) };
    if r < 0 { Err(io::Error::last_os_error()) } else { Ok(r as i32) }
}

fn set_ioprio(tid: i32, value: i32) -> io::Result<()> {
    // SAFETY: plain syscall.
    let r = unsafe { libc::syscall(libc::SYS_ioprio_set, IOPRIO_WHO_PROCESS, tid, value) };
    if r < 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

/// Lower priority for processor and disk on/off. A priority belongs to a thread here, so every thread gets it; those
/// that start later inherit it.
///
/// Going back up needs the right to (`LimitNICE=` in our unit files). Without it the process keeps the lower share of
/// the processor to its end, which it only notices while others want the processor too; the disk is always given back.
///
/// The I/O class remembers what was done: idle with level 1 means "the nice value was raised as well".
pub fn set_background(pid: u32, on: bool) -> io::Result<()> {
    c_pid(pid).filter(|&p| p > 1).ok_or_else(|| refuse("refusing to change priority of pid <= 1"))?;
    let gone = || io::Error::from_raw_os_error(libc::ESRCH);
    let mut any = false;
    for t in fs::read_dir(format!("/proc/{pid}/task")).map_err(|_| gone())?.flatten() {
        let Some(tid) = t.file_name().to_str().and_then(|n| n.parse::<i32>().ok()) else { continue };
        match set_thread_background(tid, on) {
            Ok(()) => any = true,
            // The thread ended meanwhile.
            Err(e) if e.raw_os_error() == Some(libc::ESRCH) => {}
            Err(e) => return Err(e),
        }
    }
    if any { Ok(()) } else { Err(gone()) }
}

fn set_thread_background(tid: i32, on: bool) -> io::Result<()> {
    let io_now = ioprio(tid)?;
    let idle = io_now >> IOPRIO_CLASS_SHIFT == IOPRIO_CLASS_IDLE;
    let nice = Stat::read(tid as u32).ok_or_else(|| io::Error::from_raw_os_error(libc::ESRCH))?.nice;
    let renice = |to: i32| {
        // SAFETY: plain syscall. The type of the first argument differs between C libraries.
        let r = unsafe { libc::setpriority(libc::PRIO_PROCESS as _, tid as libc::id_t, to) };
        if r == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
    };
    match (on, idle) {
        (true, false) => {
            // One that is as low already stays where its owner put it.
            let raise = nice < BACKGROUND_NICE;
            if raise {
                renice(nice + BACKGROUND_NICE)?;
            }
            set_ioprio(tid, IOPRIO_CLASS_IDLE << IOPRIO_CLASS_SHIFT | raise as i32)
        }
        (false, true) => {
            set_ioprio(tid, 0)?;
            if io_now & 1 == 0 {
                return Ok(());
            }
            match renice(nice - BACKGROUND_NICE) {
                Err(e) if matches!(e.raw_os_error(), Some(libc::EACCES | libc::EPERM)) => {
                    tracing::debug!(tid, "the system does not let us raise the priority again");
                    Ok(())
                }
                r => r,
            }
        }
        _ => Ok(()),
    }
}

// ── the machine ──

/// How many processors a list such as `0-3,8` names.
fn cpus_in(list: &str) -> u32 {
    let one = |part: &str| -> Option<u32> {
        let (a, b) = part.split_once('-').unwrap_or((part, part));
        Some((b.trim().parse::<u32>().ok()? + 1).saturating_sub(a.trim().parse().ok()?))
    };
    list.trim().split(',').filter_map(one).sum()
}

/// The name in `/proc/cpuinfo`; ARM has none there, then the one of the board, or else the architecture.
fn cpu_model() -> String {
    let info = fs::read_to_string("/proc/cpuinfo").unwrap_or_default();
    let name = |key: &str| info.lines().find_map(|l| Some(l.strip_prefix(key)?.trim_start().strip_prefix(':')?.trim().to_string()));
    let board = || fs::read_to_string("/sys/firmware/devicetree/base/model").ok().map(|s| s.trim_matches(['\0', '\n', ' ']).to_string());
    [name("model name"), name("Hardware"), board()].into_iter().flatten().find(|s| !s.is_empty()).unwrap_or_else(|| std::env::consts::ARCH.into())
}

/// Cores and memory that we may use: less than the machine has where a cgroup says so.
pub fn hardware() -> Hardware {
    let cores = std::thread::available_parallelism().map_or(1, |n| n.get() as u32);
    // Intel's processors with two kinds of cores. With only some of the cores for us nobody can say which.
    let small = fs::read_to_string("/sys/devices/cpu_atom/cpus").map_or(0, |l| cpus_in(&l));
    let all = sysconf(libc::_SC_NPROCESSORS_ONLN, 1) as u32;
    let efficiency_cores = if cores == all && small < cores { small } else { 0 };
    Hardware {
        cpu_model: cpu_model(),
        cores,
        perf_cores: cores - efficiency_cores,
        efficiency_cores,
        mem_bytes: mlc_protocol::machine::memory().map_or(0, |m| m.total),
    }
}

// ── notices ──

/// How often a wait looks for new processes. An ordinary user gets no message from the kernel about a fork, but the
/// number of the newest process is one short line to read.
const LOOK_FOR_FORKS: Duration = Duration::from_millis(25);
/// With more new processes than this between two looks, all processes are gone through instead.
const MANY: u32 = 4_096;

/// Exit notices through one pidfd per process, fork notices by looking at the processes that are new: faster than the
/// periodic scan, which finds what this misses. Not `Sync`; owned by the supervisor's scan thread.
pub struct ProcWatcher {
    watched: HashMap<u32, OwnedFd>,
    /// So many at most: each takes a descriptor, and sub-zero needs some for its own work.
    max: usize,
    newest: Option<u32>,
    /// `!Sync` marker.
    _not_sync: std::marker::PhantomData<std::cell::Cell<()>>,
}

/// The pid given out last: the end of the line in `/proc/loadavg`.
fn newest_pid() -> Option<u32> { fs::read_to_string("/proc/loadavg").ok()?.split_ascii_whitespace().next_back()?.parse().ok() }

impl ProcWatcher {
    pub fn new() -> io::Result<Self> {
        let mut lim = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
        // SAFETY: a valid out pointer.
        let r = unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut lim) };
        let files = if r == 0 { lim.rlim_cur.min(1 << 20) as usize } else { 1_024 };
        Ok(Self { watched: HashMap::new(), max: files / 2, newest: newest_pid(), _not_sync: std::marker::PhantomData })
    }

    /// Start watching `pid` (no-op if it already exited).
    pub fn watch(&mut self, pid: u32) -> io::Result<()> {
        let p = c_pid(pid).filter(|&p| p > 1).ok_or_else(|| refuse("refusing to watch pid <= 1"))?;
        if self.watched.len() >= self.max && !self.watched.contains_key(&pid) {
            return Err(io::Error::other("too many processes to watch one more; the scan sees it end"));
        }
        // SAFETY: plain syscall; the descriptor it returns is new, ours, and closed on exec.
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, p, 0) };
        if fd < 0 {
            let e = io::Error::last_os_error();
            return if e.raw_os_error() == Some(libc::ESRCH) { Ok(()) } else { Err(e) };
        }
        // SAFETY: as above.
        self.watched.insert(pid, unsafe { OwnedFd::from_raw_fd(fd as i32) });
        Ok(())
    }

    /// Wait up to `timeout` for notices.
    pub fn poll(&mut self, timeout: Duration) -> Vec<ProcNotice> {
        let end = Instant::now() + timeout;
        loop {
            let left = end.saturating_duration_since(Instant::now());
            let exited = self.wait_for_exits(left.min(LOOK_FOR_FORKS));
            // Before the exits: who forked and ended at once is still known as the parent.
            let mut out = self.forks();
            out.extend(exited.into_iter().map(|pid| {
                self.watched.remove(&pid);
                // Our own children, and others nobody has collected yet, still say how they ended.
                let status = bsd_info_ext(pid).and_then(|(_, ended)| ended).unwrap_or(-1);
                ProcNotice::Exited { pid, status }
            }));
            if !out.is_empty() || Instant::now() >= end {
                return out;
            }
        }
    }

    fn wait_for_exits(&self, timeout: Duration) -> Vec<u32> {
        let (pids, mut fds): (Vec<u32>, Vec<libc::pollfd>) =
            self.watched.iter().map(|(pid, fd)| (*pid, libc::pollfd { fd: fd.as_raw_fd(), events: libc::POLLIN, revents: 0 })).unzip();
        // Rounded up, or the last part of a millisecond would be spent in a loop that never sleeps.
        let ms = timeout.as_micros().div_ceil(1_000) as libc::c_int;
        // SAFETY: `fds` is valid for its length. An interrupted wait returns -1 and has found nothing.
        let n = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, ms) };
        if n <= 0 {
            return Vec::new();
        }
        pids.into_iter().zip(fds).filter(|(_, f)| f.revents != 0).map(|(pid, _)| pid).collect()
    }

    /// The watched processes with a child that is new since the last look.
    fn forks(&mut self) -> Vec<ProcNotice> {
        let Some(now) = newest_pid() else { return Vec::new() };
        let Some(before) = self.newest.replace(now) else { return Vec::new() };
        if now == before || self.watched.is_empty() {
            return Vec::new();
        }
        // The numbers start again at the bottom when they are used up.
        let new: Vec<u32> = if now > before && now - before <= MANY { (before + 1..=now).collect() } else { list_pids() };
        let mut parents: Vec<u32> = new
            .into_iter()
            .filter_map(|id| Some((id, Stat::read(id)?.ppid)))
            .filter(|(id, parent)| self.watched.contains_key(parent) && is_process(*id))
            .map(|(_, parent)| parent)
            .collect();
        parents.sort_unstable();
        parents.dedup();
        parents.into_iter().map(|pid| ProcNotice::Forked { pid }).collect()
    }
}

/// Threads get their numbers from the same row as processes.
fn is_process(id: u32) -> bool {
    let status = fs::read_to_string(format!("/proc/{id}/status")).unwrap_or_default();
    status.lines().find_map(|l| l.strip_prefix("Tgid:")?.trim().parse().ok()) == Some(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_arguments_and_environment() {
        let a = parse_args(b"sleep\0\x0030\0", b"A=1\0MLC_SZ=r/ui\0NOEQ\0");
        assert_eq!(a.argv, vec!["sleep", "", "30"], "an empty argument counts");
        assert_eq!((a.env_get("A"), a.env_get("MLC_SZ"), a.env_get("NOEQ")), (Some("1"), Some("r/ui"), Some("")));
        assert_eq!(parse_args(b"title without an end", b"").argv, vec!["title without an end"]);
    }

    #[test]
    fn refuses_dangerous_pids() {
        assert!(signal(0, 0).is_err());
        assert!(signal(1, 0).is_err());
        assert!(signal(u32::MAX, 0).is_err());
        assert!(signal_group(0, 0).is_err());
        assert!(signal_group(1, 0).is_err());
        let own = unsafe { libc::getpgrp() } as u32;
        assert!(signal_group(own, 0).is_err());
        assert!(set_background(0, true).is_err());
        assert!(set_background(1, true).is_err());
    }

    #[test]
    fn self_info() {
        let me = std::process::id();
        let b = bsd_info(me).unwrap();
        assert_eq!(b.pid, me);
        assert_eq!(b.uid, unsafe { libc::getuid() });
        assert!(list_pids().contains(&me));
        assert!(child_pids(b.ppid).contains(&me));
        // The kernel counts in hundredths of a second: use one.
        let end = Instant::now() + Duration::from_millis(60);
        while Instant::now() < end {
            std::hint::black_box(1u64.wrapping_mul(3));
        }
        let r = rusage(me).unwrap();
        assert!(r.phys_footprint > 0 && r.cpu_ns > 0, "{r:?}");
        let hw = hardware();
        assert!(hw.cores >= 1 && hw.mem_bytes > 0 && hw.perf_cores >= 1 && !hw.cpu_model.is_empty(), "{hw:?}");
        assert!(bsd_info(0).is_none() && rusage(u32::MAX).is_none() && proc_args(0).is_none());
    }

    #[test]
    fn a_child_started_just_now() {
        let before = clock_us(libc::CLOCK_REALTIME) as u64;
        let mut c = std::process::Command::new("/bin/sleep").arg("60").spawn().unwrap();
        let after = clock_us(libc::CLOCK_REALTIME) as u64;
        let start = bsd_info(c.id()).unwrap().start_us;
        // To the end of the hundredth it started in; never earlier than it was.
        assert!((before..=after + 10_000).contains(&start), "{before} {start} {after}");
        assert_eq!(bsd_info(c.id()).unwrap().start_us, start, "the same each time");
        c.kill().unwrap();
        c.wait().unwrap();
    }

    #[test]
    fn a_clock_that_is_set_changes_no_known_process() {
        let mut e = Vec::new();
        assert_eq!(offset_for(&mut e, Some((50, 1_000_000_000)), 10), 1_000_000_000);
        // Noise, and a reading that did not work.
        assert_eq!(offset_for(&mut e, Some((60, 1_000_000_900)), 10), 1_000_000_000);
        assert_eq!(offset_for(&mut e, None, 10), 1_000_000_000);
        // Windows slept for eight hours.
        let later = 1_000_000_000 + 8 * 3_600_000_000;
        assert_eq!(offset_for(&mut e, Some((5_000, later)), 10), 1_000_000_000);
        assert_eq!(offset_for(&mut e, Some((5_100, later + 3)), 5_050), later);
        assert_eq!(e.len(), 2);
        assert!(offset_for(&mut Vec::new(), None, 1) > 1_500_000_000_000_000);
    }

    #[test]
    fn counts_processors() {
        assert_eq!(cpus_in("0-3,8\n"), 5);
        assert_eq!(cpus_in("7"), 1);
        assert_eq!(cpus_in(""), 0);
    }

    #[test]
    fn an_ended_child_says_how_it_ended_until_it_is_collected() {
        let mut c = std::process::Command::new("/bin/sh").args(["-c", "exit 7"]).spawn().unwrap();
        let pid = c.id();
        let end = Instant::now() + Duration::from_secs(5);
        while peek_exit(pid).is_none() && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(5));
        }
        let (_, status) = bsd_info_ext(pid).expect("it is still in the list");
        assert_eq!(status, Some(7 << 8));
        assert!(rusage(pid).is_none(), "it uses nothing any more");
        c.wait().unwrap();
        assert!(bsd_info(pid).is_none());
    }

    #[test]
    fn the_background_reaches_every_thread_and_ends_again() {
        let me = std::process::id();
        let (go, wait) = std::sync::mpsc::channel::<()>();
        let (tell, tid) = std::sync::mpsc::channel();
        let t = std::thread::spawn(move || {
            tell.send(unsafe { libc::gettid() }).unwrap();
            let _ = wait.recv();
        });
        let tid = tid.recv().unwrap();
        let nice = |t: i32| Stat::read(t as u32).unwrap().nice;
        let before = nice(tid);
        set_background(me, true).unwrap();
        assert_eq!(ioprio(tid).unwrap() >> IOPRIO_CLASS_SHIFT, IOPRIO_CLASS_IDLE);
        assert_eq!(nice(tid), if before < BACKGROUND_NICE { before + BACKGROUND_NICE } else { before });
        set_background(me, true).unwrap();
        assert!(nice(tid) <= before.max(0) + BACKGROUND_NICE, "a second time adds nothing");
        set_background(me, false).unwrap();
        assert_ne!(ioprio(tid).unwrap() >> IOPRIO_CLASS_SHIFT, IOPRIO_CLASS_IDLE);
        let mut lim = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
        unsafe { libc::getrlimit(libc::RLIMIT_NICE, &mut lim) };
        if lim.rlim_cur as i64 >= 20 - before as i64 {
            assert_eq!(nice(tid), before, "we may go back up here");
        }
        drop(go);
        t.join().unwrap();
    }
}
