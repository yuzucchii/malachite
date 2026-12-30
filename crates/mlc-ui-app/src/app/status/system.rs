//! System telemetry for the status bar: this process's memory footprint, the
//! volume holding the data dir, the process tree under the UI and the local
//! clock. macOS reads them with libc; other targets show "—" everywhere.
//!
//! [`Sample::read`] blocks briefly (a few syscalls): call it on the background
//! executor. Compare samples with [`Sample::key`], which rounds the jittery
//! values (memory to 1 MB, disk to 1 %), so a tick that changes nothing visible
//! doesn't re-render anything.

/// One reading. `None` = unavailable (never shown as zero).
#[derive(Clone, Debug, Default, PartialEq)]
pub(in crate::app) struct Sample {
    /// Physical footprint in bytes (what Activity Monitor shows as "Memory").
    pub memory: Option<u64>,
    /// `(volume name, used bytes, total bytes)` of the data dir's volume.
    pub volume: Option<(String, u64, u64)>,
    /// `(processes in the tree including this one, direct children)`.
    pub processes: Option<(usize, usize)>,
    /// Local time, minutes since midnight.
    pub time: Option<u16>,
}

/// What the status bar shows of a [`Sample`]: two samples with the same key
/// render the same.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::app) struct SampleKey {
    memory_mb: Option<u64>,
    volume: Option<(String, u64)>,
    processes: Option<(usize, usize)>,
    time: Option<u16>,
}

impl Sample {
    pub(in crate::app) fn key(&self) -> SampleKey {
        SampleKey {
            memory_mb: self.memory.map(|m| m >> 20),
            volume: self.volume.as_ref().map(|(name, used, total)| (name.clone(), percent(*used, *total))),
            processes: self.processes,
            time: self.time,
        }
    }
}

/// `used` as a whole percentage of `total` (0 when `total` is 0).
pub(in crate::app) fn percent(used: u64, total: u64) -> u64 {
    if total == 0 { 0 } else { ((used as u128 * 100 + total as u128 / 2) / total as u128) as u64 }
}

/// `(tree size including root, direct children of root)` from `(pid, parent)`
/// edges. Cycles and unrelated processes are ignored.
#[cfg(any(test, target_os = "macos", windows))]
fn counts(root: u32, edges: &[(u32, u32)]) -> (usize, usize) {
    let mut seen = std::collections::HashSet::from([root]);
    let mut queue = vec![root];
    let mut direct = 0;
    while let Some(parent) = queue.pop() {
        for &(pid, ppid) in edges {
            if ppid == parent && seen.insert(pid) {
                direct += usize::from(parent == root);
                queue.push(pid);
            }
        }
    }
    (seen.len(), direct)
}

#[cfg(target_os = "macos")]
mod os {
    use super::{Sample, counts};
    use std::ffi::{CStr, CString, c_void};
    use std::mem;
    use std::os::unix::ffi::OsStrExt as _;
    use std::path::Path;

    /// Stop walking the tree past this many processes (a fork bomb must not
    /// stall the sampler).
    const MAX_TREE: usize = 4096;

    /// `proc_listchildpids` with a buffer that grows if it came back full
    /// (same shape as sub-zero's `pid_buffer_call`).
    fn child_pids(pid: libc::pid_t) -> Vec<u32> {
        let call = |buf: *mut c_void, size: libc::c_int| unsafe { libc::proc_listchildpids(pid, buf, size) };
        let n = call(std::ptr::null_mut(), 0);
        let mut cap = if n > 0 { n as usize } else { 0 };
        cap += cap / 4 + 16;
        for _ in 0..4 {
            let mut buf: Vec<libc::pid_t> = vec![0; cap];
            let bytes = (cap * mem::size_of::<libc::pid_t>()).min(i32::MAX as usize) as libc::c_int;
            // SAFETY (in `call`): the pointer/size pair describes `buf`, a valid writable allocation.
            let ret = call(buf.as_mut_ptr().cast(), bytes);
            if ret < 0 {
                return Vec::new();
            }
            let count = ret as usize;
            if count < cap {
                return buf[..count].iter().filter(|&&p| p > 0).map(|&p| p as u32).collect();
            }
            cap *= 2;
        }
        Vec::new()
    }

    fn tree() -> Option<(usize, usize)> {
        let root = std::process::id();
        let mut edges = Vec::new();
        let mut queue = vec![root];
        let mut seen = std::collections::HashSet::from([root]);
        while let Some(parent) = queue.pop() {
            let pid = libc::pid_t::try_from(parent).ok()?;
            for child in child_pids(pid) {
                edges.push((child, parent));
                if seen.insert(child) && seen.len() < MAX_TREE {
                    queue.push(child);
                }
            }
        }
        Some(counts(root, &edges))
    }

    fn memory() -> Option<u64> {
        // SAFETY: plain old data; zeroed is a valid value.
        let mut ri: libc::rusage_info_v4 = unsafe { mem::zeroed() };
        // SAFETY: the kernel writes a rusage_info_v4 into the pointed-to buffer
        // (libc types the buffer as `*mut rusage_info_t`).
        let ret = unsafe {
            libc::proc_pid_rusage(
                std::process::id() as libc::c_int,
                libc::RUSAGE_INFO_V4,
                (&mut ri as *mut libc::rusage_info_v4).cast::<libc::rusage_info_t>(),
            )
        };
        (ret == 0).then_some(ri.ri_phys_footprint)
    }

    /// The volume holding the data dir (its nearest existing ancestor).
    fn volume() -> Option<(String, u64, u64)> {
        let dir = mlc_protocol::paths::data_dir();
        let existing = dir.ancestors().find(|p| p.exists())?;
        let path = CString::new(existing.as_os_str().as_bytes()).ok()?;
        // SAFETY: plain old data; zeroed is a valid value.
        let mut st: libc::statfs = unsafe { mem::zeroed() };
        // SAFETY: `path` is NUL-terminated and outlives the call; `st` is writable.
        if unsafe { libc::statfs(path.as_ptr(), &mut st) } != 0 {
            return None;
        }
        let block = u64::from(st.f_bsize);
        let total = st.f_blocks.saturating_mul(block);
        let free = st.f_bavail.saturating_mul(block);
        if total == 0 {
            return None;
        }
        // SAFETY: the kernel NUL-terminates `f_mntonname`.
        let mount = unsafe { CStr::from_ptr(st.f_mntonname.as_ptr()) }.to_string_lossy().into_owned();
        Some((volume_name(&mount), total.saturating_sub(free), total))
    }

    /// "Disk" for the system volumes, else the mount point's last component.
    fn volume_name(mount: &str) -> String {
        match mount {
            "/" | "/System/Volumes/Data" => "Disk".into(),
            other => Path::new(other).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "Disk".into()),
        }
    }

    fn local_minutes() -> Option<u16> {
        // SAFETY: a null argument only asks for the return value.
        let t = unsafe { libc::time(std::ptr::null_mut()) };
        // SAFETY: plain old data; zeroed is a valid value.
        let mut tm: libc::tm = unsafe { mem::zeroed() };
        // SAFETY: both pointers are valid for the duration of the call.
        if unsafe { libc::localtime_r(&t, &mut tm) }.is_null() {
            return None;
        }
        u16::try_from(tm.tm_hour * 60 + tm.tm_min).ok()
    }

    impl Sample {
        pub(in crate::app) fn read() -> Self {
            Sample { memory: memory(), volume: volume(), processes: tree(), time: local_minutes() }
        }
    }

    #[cfg(test)]
    mod tests {
        #[test]
        fn names_volumes_by_mount_point() {
            assert_eq!(super::volume_name("/"), "Disk");
            assert_eq!(super::volume_name("/System/Volumes/Data"), "Disk");
            assert_eq!(super::volume_name("/Volumes/Backup"), "Backup");
        }

        #[test]
        fn reads_this_process() {
            let s = super::Sample::read();
            assert!(s.memory.is_some_and(|m| m > 0));
            let (tree, direct) = s.processes.unwrap();
            assert!(tree > direct);
            assert!(s.time.is_some_and(|m| m < 24 * 60));
        }
    }
}

#[cfg(windows)]
mod os {
    use super::{Sample, counts};
    use std::ffi::c_void;
    use std::mem;
    use std::os::windows::ffi::OsStrExt as _;
    use std::path::{Component, Path};

    /// `PROCESS_MEMORY_COUNTERS_EX2`.
    #[repr(C)]
    struct MemoryCounters {
        cb: u32,
        page_faults: u32,
        /// Peak working set, working set, four pool quotas, page file and its peak, private usage.
        other: [usize; 9],
        private_working_set: usize,
        shared_commit: u64,
    }

    /// `PROCESSENTRY32W`.
    #[repr(C)]
    struct ProcessEntry {
        size: u32,
        usage: u32,
        pid: u32,
        heap: usize,
        module: u32,
        threads: u32,
        parent: u32,
        priority: i32,
        flags: u32,
        exe: [u16; 260],
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> *mut c_void;
        fn K32GetProcessMemoryInfo(process: *mut c_void, counters: *mut MemoryCounters, size: u32) -> i32;
        fn GetDiskFreeSpaceExW(dir: *const u16, available: *mut u64, total: *mut u64, free: *mut u64) -> i32;
        fn CreateToolhelp32Snapshot(flags: u32, pid: u32) -> *mut c_void;
        fn Process32FirstW(snapshot: *mut c_void, entry: *mut ProcessEntry) -> i32;
        fn Process32NextW(snapshot: *mut c_void, entry: *mut ProcessEntry) -> i32;
        fn CloseHandle(handle: *mut c_void) -> i32;
    }

    /// What Task Manager shows as "Memory": the private working set.
    fn memory() -> Option<u64> {
        // SAFETY: plain old data; zeroed is a valid value.
        let mut m: MemoryCounters = unsafe { mem::zeroed() };
        m.cb = mem::size_of::<MemoryCounters>() as u32;
        // SAFETY: `m` is writable and `cb` is its size; the pseudo handle needs no closing.
        let ok = unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut m, m.cb) } != 0;
        (ok && m.private_working_set > 0).then_some(m.private_working_set as u64)
    }

    /// The drive the app runs from: the disk of mlcd's Linux is beside the app, unless that folder was read-only.
    fn volume() -> Option<(String, u64, u64)> {
        let exe = std::env::current_exe().ok()?;
        let Some(Component::Prefix(drive)) = exe.components().next() else { return None };
        let name = drive.as_os_str().to_string_lossy().trim_start_matches(r"\\?\").to_string();
        let root: Vec<u16> = Path::new(&format!("{name}\\")).as_os_str().encode_wide().chain([0]).collect();
        let (mut available, mut total) = (0, 0);
        // SAFETY: `root` ends in NUL and outlives the call; the two numbers are writable, a null pointer skips the third.
        let ok = unsafe { GetDiskFreeSpaceExW(root.as_ptr(), &mut available, &mut total, std::ptr::null_mut()) } != 0;
        (ok && total > 0).then(|| (name, total.saturating_sub(available), total))
    }

    fn tree() -> Option<(usize, usize)> {
        const SNAP_PROCESS: u32 = 2;
        // SAFETY: a snapshot of all processes; checked below and closed at the end.
        let snapshot = unsafe { CreateToolhelp32Snapshot(SNAP_PROCESS, 0) };
        if snapshot.is_null() || snapshot as isize == -1 {
            return None;
        }
        // SAFETY: plain old data; zeroed is a valid value.
        let mut entry: ProcessEntry = unsafe { mem::zeroed() };
        entry.size = mem::size_of::<ProcessEntry>() as u32;
        let mut edges = Vec::new();
        // SAFETY: the handle is open and `entry` is writable with its size set.
        let mut more = unsafe { Process32FirstW(snapshot, &mut entry) } != 0;
        while more {
            edges.push((entry.pid, entry.parent));
            // SAFETY: as above.
            more = unsafe { Process32NextW(snapshot, &mut entry) } != 0;
        }
        // SAFETY: opened above, closed once.
        unsafe { CloseHandle(snapshot) };
        Some(counts(std::process::id(), &edges))
    }

    impl Sample {
        pub(in crate::app) fn read() -> Self {
            Sample { memory: memory(), volume: volume(), processes: tree(), time: crate::app::accounts::local_minutes() }
        }
    }
}

#[cfg(not(any(target_os = "macos", windows)))]
impl Sample {
    pub(in crate::app) fn read() -> Self {
        Self::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn includes_root_and_descendants_but_only_counts_immediate_children() {
        assert_eq!(counts(42, &[(43, 42), (44, 42), (45, 43), (3, 1), (42, 45)]), (4, 2));
        assert_eq!(counts(42, &[]), (1, 0));
    }

    #[test]
    fn keys_ignore_jitter_below_what_is_shown() {
        let a = Sample { memory: Some((128 << 20) + 10), volume: Some(("Disk".into(), 501, 1000)), processes: Some((3, 1)), time: Some(600) };
        let b = Sample { memory: Some((128 << 20) + 900_000), volume: Some(("Disk".into(), 504, 1000)), ..a.clone() };
        assert_ne!(a, b);
        assert_eq!(a.key(), b.key());
        let later = Sample { time: Some(601), ..a.clone() };
        assert_ne!(a.key(), later.key());
        let grown = Sample { memory: Some(130 << 20), ..a.clone() };
        assert_ne!(a.key(), grown.key());
        assert_eq!(percent(1, 0), 0);
        assert_eq!(percent(15, 20), 75);
    }
}
