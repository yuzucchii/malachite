//! Thin, safe wrappers over the macOS process APIs (libproc / sysctl / kqueue).
//! Every function is best-effort: a process that vanished or is not ours
//! yields `None` / `Err`, never a panic.

use mlc_protocol::subzero::Hardware;
use std::collections::HashSet;
use std::ffi::{c_void, CStr, CString};
use std::io;
use std::mem;
use std::sync::OnceLock;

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

/// `p_stat` value of a zombie (exited, not yet reaped) process.
const SZOMB: u32 = 5;

/// A pid as the C APIs want it, refusing values that would change meaning
/// (`0` = self / own group, negative = group / everyone).
fn c_pid(pid: u32) -> Option<libc::pid_t> {
    if pid == 0 || pid > i32::MAX as u32 {
        None
    } else {
        Some(pid as libc::pid_t)
    }
}

fn pid_buffer_call(f: impl Fn(*mut c_void, libc::c_int) -> libc::c_int) -> Vec<u32> {
    // libproc's `proc_listallpids` / `proc_listchildpids` return a pid *count*
    // (the sizing call with a null buffer returns an estimate). Leave slack for
    // processes born in between and grow if the buffer came back full.
    let n = f(std::ptr::null_mut(), 0);
    let mut cap = if n > 0 { n as usize } else { 0 };
    cap += cap / 4 + 64;
    for _ in 0..4 {
        let mut buf: Vec<libc::pid_t> = vec![0; cap];
        let bytes = (cap * mem::size_of::<libc::pid_t>()).min(i32::MAX as usize) as libc::c_int;
        let ret = f(buf.as_mut_ptr().cast(), bytes);
        if ret < 0 {
            return Vec::new();
        }
        let count = ret as usize;
        if count < cap {
            let mut out: Vec<u32> = buf[..count].iter().filter(|&&p| p > 0).map(|&p| p as u32).collect();
            out.sort_unstable();
            out.dedup();
            return out;
        }
        cap *= 2;
    }
    Vec::new()
}

/// All pids on the system (`proc_listallpids`).
pub fn list_pids() -> Vec<u32> {
    // SAFETY: the buffer pointer/size pair always describes a valid allocation (or null/0).
    pid_buffer_call(|buf, size| unsafe { libc::proc_listallpids(buf, size) })
}

/// Direct children of `pid` (`proc_listchildpids`).
pub fn child_pids(pid: u32) -> Vec<u32> {
    let Some(p) = c_pid(pid) else { return Vec::new() };
    // SAFETY: as above.
    pid_buffer_call(|buf, size| unsafe { libc::proc_listchildpids(p, buf, size) })
}

/// Raw `PROC_PIDTBSDINFO` (zombies included).
fn raw_bsdinfo(pid: u32) -> Option<libc::proc_bsdinfo> {
    let p = c_pid(pid)?;
    // SAFETY: proc_bsdinfo is plain old data; zeroed is a valid value.
    let mut info: libc::proc_bsdinfo = unsafe { mem::zeroed() };
    let size = mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    // SAFETY: buffer is a valid, writable proc_bsdinfo of `size` bytes.
    let ret = unsafe { libc::proc_pidinfo(p, libc::PROC_PIDTBSDINFO, 0, (&mut info as *mut libc::proc_bsdinfo).cast(), size) };
    if ret != size {
        return None;
    }
    Some(info)
}

fn cstr_field(chars: &[libc::c_char]) -> String {
    let bytes: Vec<u8> = chars.iter().take_while(|&&c| c != 0).map(|&c| c as u8).collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

fn to_bsd(info: &libc::proc_bsdinfo) -> BsdInfo {
    let name = cstr_field(&info.pbi_name);
    BsdInfo {
        pid: info.pbi_pid,
        ppid: info.pbi_ppid,
        pgid: info.pbi_pgid,
        uid: info.pbi_uid,
        start_us: info.pbi_start_tvsec.saturating_mul(1_000_000).saturating_add(info.pbi_start_tvusec),
        comm: if name.is_empty() { cstr_field(&info.pbi_comm) } else { name },
    }
}

pub fn bsd_info(pid: u32) -> Option<BsdInfo> {
    raw_bsdinfo(pid).map(|i| to_bsd(&i))
}

/// [`bsd_info`] plus, for a zombie (exited but not yet reaped), its wait status.
pub fn bsd_info_ext(pid: u32) -> Option<(BsdInfo, Option<i32>)> {
    let raw = raw_bsdinfo(pid)?;
    let zombie = (raw.pbi_status == SZOMB).then_some(raw.pbi_xstatus as i32);
    Some((to_bsd(&raw), zombie))
}

fn argmax() -> usize {
    static ARGMAX: OnceLock<usize> = OnceLock::new();
    *ARGMAX.get_or_init(|| {
        let mut mib = [libc::CTL_KERN, libc::KERN_ARGMAX];
        let mut v: libc::c_int = 0;
        let mut len = mem::size_of::<libc::c_int>();
        // SAFETY: mib/out pointers are valid for the given sizes.
        let ret = unsafe { libc::sysctl(mib.as_mut_ptr(), 2, (&mut v as *mut libc::c_int).cast(), &mut len, std::ptr::null_mut(), 0) };
        if ret == 0 && v > 0 {
            v as usize
        } else {
            1 << 20
        }
    })
}

pub fn proc_args(pid: u32) -> Option<ProcArgs> {
    let p = c_pid(pid)?;
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, p];
    // A fresh zeroed allocation is lazily mapped: only the bytes the kernel
    // writes become resident, and it is released on return.
    let max = argmax();
    let mut buf: Vec<u8> = vec![0; max];
    let mut len = max;
    // SAFETY: buf is writable for `len` bytes; mib is valid for 3 entries.
    let ret = unsafe { libc::sysctl(mib.as_mut_ptr(), 3, buf.as_mut_ptr().cast(), &mut len, std::ptr::null_mut(), 0) };
    if ret != 0 {
        return None;
    }
    buf.truncate(len.min(max));
    parse_procargs2(&buf)
}

/// Parse a `KERN_PROCARGS2` buffer: `int argc`, exec path, NUL padding,
/// `argc` argument strings, then environment strings (up to an empty string).
pub fn parse_procargs2(buf: &[u8]) -> Option<ProcArgs> {
    if buf.len() < mem::size_of::<libc::c_int>() {
        return None;
    }
    let argc = i32::from_ne_bytes(buf[..4].try_into().ok()?);
    if argc < 0 {
        return None;
    }
    let mut pos = 4;
    // Exec path.
    let end = buf[pos..].iter().position(|&b| b == 0).map(|i| pos + i).unwrap_or(buf.len());
    pos = end;
    // Padding NULs.
    while pos < buf.len() && buf[pos] == 0 {
        pos += 1;
    }
    let next = |pos: &mut usize| -> Option<String> {
        if *pos >= buf.len() {
            return None;
        }
        let end = buf[*pos..].iter().position(|&b| b == 0).map(|i| *pos + i).unwrap_or(buf.len());
        let s = String::from_utf8_lossy(&buf[*pos..end]).into_owned();
        *pos = end + 1;
        Some(s)
    };
    let mut out = ProcArgs::default();
    for _ in 0..argc {
        match next(&mut pos) {
            Some(s) => out.argv.push(s),
            None => return Some(out),
        }
    }
    while let Some(s) = next(&mut pos) {
        if s.is_empty() {
            break;
        }
        match s.split_once('=') {
            Some((k, v)) => out.env.push((k.to_string(), v.to_string())),
            None => out.env.push((s, String::new())),
        }
    }
    Some(out)
}

/// `mach_timebase_info_data_t` (declared here: libc's binding is deprecated).
#[repr(C)]
struct MachTimebase {
    numer: u32,
    denom: u32,
}

unsafe extern "C" {
    fn mach_timebase_info(info: *mut MachTimebase) -> libc::c_int;
}

/// Mach absolute time units → nanoseconds (`ri_user_time` / `ri_system_time`
/// are in mach units: 125/3 ns per tick on Apple silicon, 1:1 on Intel).
fn mach_to_ns(t: u64) -> u64 {
    static TB: OnceLock<(u32, u32)> = OnceLock::new();
    let (numer, denom) = *TB.get_or_init(|| {
        let mut info = MachTimebase { numer: 0, denom: 0 };
        // SAFETY: valid out pointer.
        let ret = unsafe { mach_timebase_info(&mut info) };
        if ret == 0 && info.numer > 0 && info.denom > 0 {
            (info.numer, info.denom)
        } else {
            (1, 1)
        }
    });
    let ns = (t as u128) * (numer as u128) / (denom as u128);
    ns.min(u64::MAX as u128) as u64
}

pub fn rusage(pid: u32) -> Option<Rusage> {
    let p = c_pid(pid)?;
    // SAFETY: plain old data.
    let mut ri: libc::rusage_info_v4 = unsafe { mem::zeroed() };
    // SAFETY: the kernel writes a rusage_info_v4 into the pointed-to buffer
    // (the libc signature types the buffer as `*mut rusage_info_t`).
    let ret = unsafe {
        libc::proc_pid_rusage(p, libc::RUSAGE_INFO_V4, (&mut ri as *mut libc::rusage_info_v4).cast::<libc::rusage_info_t>())
    };
    if ret != 0 {
        return None;
    }
    Some(Rusage {
        phys_footprint: ri.ri_phys_footprint,
        cpu_ns: mach_to_ns(ri.ri_user_time).saturating_add(mach_to_ns(ri.ri_system_time)),
        disk_read: ri.ri_diskio_bytesread,
        disk_write: ri.ri_diskio_byteswritten,
    })
}

fn refuse(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, what.to_string())
}

/// Background QoS on/off (`setpriority(PRIO_DARWIN_PROCESS, pid, PRIO_DARWIN_BG | 0)`):
/// efficiency cores + throttled I/O.
pub fn set_background(pid: u32, on: bool) -> io::Result<()> {
    let p = c_pid(pid).filter(|&p| p > 1).ok_or_else(|| refuse("refusing to change priority of pid <= 1"))?;
    let prio = if on { libc::PRIO_DARWIN_BG } else { 0 };
    // SAFETY: plain syscall.
    let ret = unsafe { libc::setpriority(libc::PRIO_DARWIN_PROCESS, p as libc::id_t, prio) };
    if ret == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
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

fn sysctl_raw(name: &str) -> Option<Vec<u8>> {
    let c = CString::new(name).ok()?;
    let mut len: libc::size_t = 0;
    // SAFETY: sizing call with null output.
    let ret = unsafe { libc::sysctlbyname(c.as_ptr(), std::ptr::null_mut(), &mut len, std::ptr::null_mut(), 0) };
    if ret != 0 || len == 0 || len > 1 << 16 {
        return None;
    }
    let mut buf = vec![0u8; len];
    // SAFETY: buf writable for len bytes.
    let ret = unsafe { libc::sysctlbyname(c.as_ptr(), buf.as_mut_ptr().cast(), &mut len, std::ptr::null_mut(), 0) };
    if ret != 0 {
        return None;
    }
    buf.truncate(len);
    Some(buf)
}

fn sysctl_u64(name: &str) -> Option<u64> {
    let b = sysctl_raw(name)?;
    match b.len() {
        4 => Some(u32::from_ne_bytes(b[..4].try_into().ok()?) as u64),
        8 => Some(u64::from_ne_bytes(b[..8].try_into().ok()?)),
        _ => None,
    }
}

fn sysctl_string(name: &str) -> Option<String> {
    let b = sysctl_raw(name)?;
    let s = CStr::from_bytes_until_nul(&b).ok().map(|c| c.to_string_lossy().into_owned())
        .unwrap_or_else(|| String::from_utf8_lossy(&b).into_owned());
    Some(s.trim().to_string())
}

/// Machine description (`hw.ncpu`, `hw.perflevel{0,1}.physicalcpu`, `hw.memsize`,
/// `machdep.cpu.brand_string`).
pub fn hardware() -> Hardware {
    let cores = sysctl_u64("hw.ncpu")
        .or_else(|| std::thread::available_parallelism().ok().map(|n| n.get() as u64))
        .unwrap_or(1) as u32;
    let (perf_cores, efficiency_cores) = match sysctl_u64("hw.perflevel0.physicalcpu") {
        Some(p) => (p as u32, sysctl_u64("hw.perflevel1.physicalcpu").unwrap_or(0) as u32),
        // Intel / no perf levels: every core is a performance core.
        None => (sysctl_u64("hw.physicalcpu").map(|p| p as u32).unwrap_or(cores), 0),
    };
    Hardware {
        cpu_model: sysctl_string("machdep.cpu.brand_string").unwrap_or_else(|| "unknown".into()),
        cores,
        perf_cores,
        efficiency_cores,
        mem_bytes: sysctl_u64("hw.memsize").unwrap_or(0),
    }
}

/// kqueue `EVFILT_PROC` (`NOTE_EXIT | NOTE_FORK`) watcher: fast exit/fork notices
/// on top of the periodic scan. Not `Sync`; owned by the supervisor's scan thread.
/// The kqueue descriptor is closed on drop.
pub struct ProcWatcher {
    _kq: i32,
    /// Pids registered with `NOTE_EXITSTATUS` (our children): their exit status is real.
    with_status: HashSet<u32>,
    /// `!Sync` marker.
    _not_sync: std::marker::PhantomData<std::cell::Cell<()>>,
}

/// One kqueue notice.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProcNotice {
    /// `status` is the wait(2) status when known (the process was a child of
    /// the watcher's process), `-1` otherwise.
    Exited { pid: u32, status: i32 },
    /// `pid` forked a child (the child's pid is not reported by kqueue: rescan
    /// `child_pids(pid)`).
    Forked { pid: u32 },
}

impl ProcWatcher {
    pub fn new() -> io::Result<Self> {
        // SAFETY: plain syscall.
        let kq = unsafe { libc::kqueue() };
        if kq < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: kq is a valid fd we own.
        unsafe { libc::fcntl(kq, libc::F_SETFD, libc::FD_CLOEXEC) };
        Ok(Self { _kq: kq, with_status: HashSet::new(), _not_sync: std::marker::PhantomData })
    }

    fn register(&self, pid: libc::pid_t, fflags: u32) -> io::Result<()> {
        let ev = libc::kevent {
            ident: pid as libc::uintptr_t,
            filter: libc::EVFILT_PROC,
            flags: libc::EV_ADD | libc::EV_ENABLE | libc::EV_CLEAR,
            fflags,
            data: 0,
            udata: std::ptr::null_mut(),
        };
        // SAFETY: one valid change, no event list.
        let ret = unsafe { libc::kevent(self._kq, &ev, 1, std::ptr::null_mut(), 0, std::ptr::null()) };
        if ret < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    /// Start watching `pid` (no-op if it already exited).
    pub fn watch(&mut self, pid: u32) -> io::Result<()> {
        let p = c_pid(pid).filter(|&p| p > 1).ok_or_else(|| refuse("refusing to watch pid <= 1"))?;
        let base = libc::NOTE_EXIT | libc::NOTE_FORK;
        match self.register(p, base | libc::NOTE_EXITSTATUS) {
            Ok(()) => {
                self.with_status.insert(pid);
                Ok(())
            }
            Err(e) if e.raw_os_error() == Some(libc::ESRCH) => Ok(()),
            // NOTE_EXITSTATUS is only allowed for our own children.
            Err(_) => match self.register(p, base) {
                Ok(()) => {
                    self.with_status.remove(&pid);
                    Ok(())
                }
                Err(e) if e.raw_os_error() == Some(libc::ESRCH) => Ok(()),
                Err(e) => Err(e),
            },
        }
    }

    /// Wait up to `timeout` for notices.
    pub fn poll(&mut self, timeout: std::time::Duration) -> Vec<ProcNotice> {
        const N: usize = 64;
        let ts = libc::timespec {
            tv_sec: timeout.as_secs().min(i64::MAX as u64) as libc::time_t,
            tv_nsec: timeout.subsec_nanos() as libc::c_long,
        };
        // SAFETY: kevent is plain old data (null udata is valid).
        let mut evs: [libc::kevent; N] = unsafe { mem::zeroed() };
        // SAFETY: event list is valid for N entries.
        let n = unsafe { libc::kevent(self._kq, std::ptr::null(), 0, evs.as_mut_ptr(), N as libc::c_int, &ts) };
        if n <= 0 {
            return Vec::new();
        }
        let mut out = Vec::new();
        for ev in &evs[..n as usize] {
            if ev.filter != libc::EVFILT_PROC || ev.flags & libc::EV_ERROR != 0 {
                continue;
            }
            let pid = ev.ident as u32;
            if ev.fflags & libc::NOTE_FORK != 0 {
                out.push(ProcNotice::Forked { pid });
            }
            if ev.fflags & libc::NOTE_EXIT != 0 {
                let status = if self.with_status.remove(&pid) && ev.fflags & libc::NOTE_EXITSTATUS != 0 {
                    ev.data as i32
                } else {
                    -1
                };
                out.push(ProcNotice::Exited { pid, status });
            }
        }
        out
    }
}

impl Drop for ProcWatcher {
    fn drop(&mut self) {
        // SAFETY: we own the descriptor and close it exactly once.
        unsafe { libc::close(self._kq) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build(argc: i32, exec: &str, argv: &[&str], env: &[&str], tail: &[&str]) -> Vec<u8> {
        let mut b = argc.to_ne_bytes().to_vec();
        b.extend_from_slice(exec.as_bytes());
        b.extend_from_slice(&[0, 0, 0, 0]);
        for s in argv.iter().chain(env) {
            b.extend_from_slice(s.as_bytes());
            b.push(0);
        }
        b.push(0);
        for s in tail {
            b.extend_from_slice(s.as_bytes());
            b.push(0);
        }
        b
    }

    #[test]
    fn parses_procargs2() {
        let b = build(2, "/bin/sleep", &["sleep", "30"], &["A=1", "MLC_SZ=r/ui", "NOEQ"], &["apple=1"]);
        let a = parse_procargs2(&b).unwrap();
        assert_eq!(a.argv, vec!["sleep", "30"]);
        assert_eq!(a.env_get("A"), Some("1"));
        assert_eq!(a.env_get("MLC_SZ"), Some("r/ui"));
        assert_eq!(a.env_get("NOEQ"), Some(""));
        assert_eq!(a.env_get("apple"), None);
    }

    #[test]
    fn parses_truncated_procargs2() {
        assert!(parse_procargs2(&[1, 0]).is_none());
        assert!(parse_procargs2(&(-1i32).to_ne_bytes()).is_none());
        let b = build(5, "/x", &["a"], &[], &[]);
        let a = parse_procargs2(&b).unwrap();
        assert_eq!(a.argv[0], "a");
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
        assert!(b.start_us > 1_600_000_000_000_000);
        assert!(list_pids().contains(&me));
        assert!(child_pids(b.ppid).contains(&me));
        let r = rusage(me).unwrap();
        assert!(r.phys_footprint > 0 && r.cpu_ns > 0);
        let hw = hardware();
        assert!(hw.cores >= 1 && hw.mem_bytes > 0 && hw.perf_cores >= 1);
        assert!(bsd_info(0).is_none() && rusage(u32::MAX).is_none() && proc_args(0).is_none());
    }
}
