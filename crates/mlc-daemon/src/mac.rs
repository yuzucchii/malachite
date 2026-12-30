//! What this machine has left for a swarm (docs/specs/pragma-engine.md §10.2): memory, disk, cores. Behind a trait
//! ([`crate::DaemonConfig::mac`]), so that tests say what there is.

use parking_lot::Mutex;
use std::path::Path;
use std::time::{Duration, Instant};

/// Memory right now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MemoryNow {
    /// The system itself says that memory is short.
    pub pressed: bool,
    /// Bytes that can still be used.
    pub free: u64,
}

/// `None` is a reading that could not be taken: it never holds anything up.
pub trait Mac: Send + Sync {
    fn memory(&self) -> Option<MemoryNow>;
    /// Free bytes on the volume of `dir`.
    fn disk_free(&self, dir: &Path) -> Option<u64>;
    fn cores(&self) -> usize;
    /// Bytes of RAM.
    fn ram(&self) -> u64;
}

/// Readings are kept this long.
const KEEP: Duration = Duration::from_secs(2);

/// The machine mlcd runs on (the names are from when that was always a Mac).
#[derive(Default)]
pub struct ThisMac {
    memory: Mutex<Option<(Instant, Option<MemoryNow>)>>,
    disk: Mutex<Option<(Instant, Option<u64>)>>,
}

fn kept<T: Copy>(slot: &Mutex<Option<(Instant, Option<T>)>>, read: impl FnOnce() -> Option<T>) -> Option<T> {
    let mut s = slot.lock();
    if let Some((at, v)) = *s
        && at.elapsed() < KEEP
    {
        return v;
    }
    let v = read();
    *s = Some((Instant::now(), v));
    v
}

/// A number of the kernel (4 or 8 bytes wide).
#[cfg(target_os = "macos")]
fn sysctl(name: &std::ffi::CStr) -> Option<u64> {
    let mut buf = [0u8; 8];
    let mut len = buf.len();
    // SAFETY: `buf` is `len` bytes long and the kernel writes at most that many.
    let rc = unsafe { libc::sysctlbyname(name.as_ptr(), buf.as_mut_ptr().cast(), &mut len, std::ptr::null_mut(), 0) };
    match (rc, len) {
        (0, 4) => Some(u32::from_ne_bytes(buf[..4].try_into().ok()?).into()),
        (0, 8) => Some(u64::from_ne_bytes(buf)),
        _ => None,
    }
}

/// Bytes of RAM.
#[cfg(target_os = "macos")]
fn ram_bytes() -> Option<u64> { sysctl(c"hw.memsize") }

#[cfg(target_os = "macos")]
fn memory_now(ram: u64) -> Option<MemoryNow> {
    let level = sysctl(c"kern.memorystatus_level")?;
    // 1 is normal, 2 a warning, 4 critical.
    let pressed = sysctl(c"kern.memorystatus_vm_pressure_level").is_some_and(|p| p != 1);
    Some(MemoryNow { pressed, free: ram / 100 * level.min(100) })
}

/// The memory of a container or a service with a limit is that limit.
#[cfg(target_os = "linux")]
fn ram_bytes() -> Option<u64> { mlc_protocol::machine::memory().map(|m| m.total) }

#[cfg(target_os = "linux")]
fn memory_now(ram: u64) -> Option<MemoryNow> {
    let m = mlc_protocol::machine::memory()?;
    Some(MemoryNow { pressed: m.pressed, free: m.available.min(ram) })
}

impl Mac for ThisMac {
    fn memory(&self) -> Option<MemoryNow> {
        kept(&self.memory, || memory_now(self.ram()))
    }

    fn disk_free(&self, dir: &Path) -> Option<u64> {
        kept(&self.disk, || {
            use std::os::unix::ffi::OsStrExt;
            let path = std::ffi::CString::new(dir.as_os_str().as_bytes()).ok()?;
            // SAFETY: a zeroed statvfs is valid, the path ends in NUL and both live through the call.
            let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
            let rc = unsafe { libc::statvfs(path.as_ptr(), &mut st) };
            #[allow(clippy::unnecessary_cast)]
            (rc == 0).then(|| st.f_bavail as u64 * st.f_frsize as u64)
        })
    }

    fn cores(&self) -> usize { std::thread::available_parallelism().map_or(4, |n| n.get()) }

    fn ram(&self) -> u64 {
        static RAM: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
        *RAM.get_or_init(|| ram_bytes().unwrap_or(16 << 30))
    }
}

/// A Mac that always has room: what a daemon in a test runs on unless the test says otherwise. How busy the machine is
/// that runs the tests is nothing they are about.
pub struct RoomyMac;

impl Mac for RoomyMac {
    fn memory(&self) -> Option<MemoryNow> { Some(MemoryNow { pressed: false, free: 256 << 30 }) }
    fn disk_free(&self, _: &Path) -> Option<u64> { Some(1 << 40) }
    fn cores(&self) -> usize { 10 }
    fn ram(&self) -> u64 { 512 << 30 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn this_mac_can_be_read() {
        let m = ThisMac::default();
        assert!(m.ram() >= 4 << 30, "{}", m.ram());
        assert!((1..=1024).contains(&m.cores()));
        let now = m.memory().expect("memory");
        assert!(now.free <= m.ram(), "{now:?}");
        // Kept: the same answer a moment later.
        assert_eq!(m.memory(), Some(now));
        assert!(m.disk_free(Path::new("/")).is_some_and(|d| d > 0));
        // A folder that is not there cannot be read, which says nothing.
        assert_eq!(ThisMac::default().disk_free(Path::new("/no/such/folder")), None);
    }
}
