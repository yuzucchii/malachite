//! How much memory this Linux gives us: the machine's, or less where a cgroup (a container, a service with a limit)
//! allows less. Asked by sub-zero for its budget and by mlcd before it starts more agents. (For the cores,
//! `std::thread::available_parallelism` knows the limits of a cgroup already.)

use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Memory {
    pub total: u64,
    /// What can still be used without swapping; files kept in memory only to be fast count as free.
    pub available: u64,
    /// Memory is short: hardly anything is left, or programs already wait for it.
    pub pressed: bool,
}

/// Below this many percent memory is short.
const LOW_PERCENT: u64 = 5;
/// Programs waited for memory for this share of the last ten seconds: it is short, however much looks free.
const STALLED_PERCENT: f64 = 10.0;

pub fn memory() -> Option<Memory> {
    let info = std::fs::read_to_string("/proc/meminfo").ok()?;
    let groups = std::fs::read_to_string("/proc/self/cgroup").unwrap_or_default();
    read(&info, &groups, Path::new("/sys/fs/cgroup"), &std::fs::read_to_string("/proc/pressure/memory").unwrap_or_default())
}

fn read(meminfo: &str, groups: &str, mount: &Path, pressure: &str) -> Option<Memory> {
    let kb = |key: &str| meminfo.lines().find_map(|l| l.strip_prefix(key)?.trim().strip_suffix("kB")?.trim().parse::<u64>().ok());
    let mut total = kb("MemTotal:")? * 1024;
    let mut available = kb("MemAvailable:")? * 1024;
    let mut stalled = stalled(pressure);
    for (dir, files) in limits_of(groups, mount) {
        let number = |name: &str| std::fs::read_to_string(dir.join(name)).ok()?.trim().parse::<u64>().ok();
        // "max" is no number: no limit here. Version 1 says so with a number larger than any memory.
        let Some(limit) = number(files.limit).filter(|l| *l < total) else { continue };
        total = limit;
        let used = number(files.used).unwrap_or(0);
        let stat = std::fs::read_to_string(dir.join("memory.stat")).unwrap_or_default();
        let cache = stat.lines().find_map(|l| l.strip_prefix(files.cache)?.trim().parse::<u64>().ok()).unwrap_or(0);
        available = available.min(limit.saturating_sub(used.saturating_sub(cache)));
        stalled |= self::stalled(&std::fs::read_to_string(dir.join("memory.pressure")).unwrap_or_default());
    }
    Some(Memory { total, available, pressed: stalled || available * 100 / total.max(1) < LOW_PERCENT })
}

/// `some avg10=12.34 …` of `/proc/pressure/memory`.
fn stalled(pressure: &str) -> bool {
    let ten = pressure.lines().find_map(|l| l.strip_prefix("some avg10=")?.split(' ').next()?.parse::<f64>().ok());
    ten.is_some_and(|p| p >= STALLED_PERCENT)
}

struct Files {
    limit: &'static str,
    used: &'static str,
    /// The line of `memory.stat` with the files the kernel drops first when memory gets short.
    cache: &'static str,
}

const V2: Files = Files { limit: "memory.max", used: "memory.current", cache: "inactive_file " };
const V1: Files = Files { limit: "memory.limit_in_bytes", used: "memory.usage_in_bytes", cache: "total_inactive_file " };

/// The folders with a limit for us: our own cgroup and all above it. `groups` is `/proc/self/cgroup`.
fn limits_of(groups: &str, mount: &Path) -> Vec<(PathBuf, Files)> {
    let mut out = Vec::new();
    for line in groups.lines() {
        let mut parts = line.splitn(3, ':');
        let (Some(_), Some(kinds), Some(path)) = (parts.next(), parts.next(), parts.next()) else { continue };
        let (root, v1) = match kinds {
            "" => (mount.to_path_buf(), false),
            k if k.split(',').any(|k| k == "memory") => (mount.join("memory"), true),
            _ => continue,
        };
        // From inside a container the path may name folders of the machine outside; those that are not here say nothing.
        for dir in root.join(path.trim_start_matches('/')).ancestors().take_while(|d| d.starts_with(&root)) {
            out.push((dir.to_path_buf(), if v1 { V1 } else { V2 }));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    const INFO: &str = "MemTotal:       16777216 kB\nMemFree:  1 kB\nMemAvailable:    8388608 kB\n";
    const GIB: u64 = 1 << 30;

    struct Dir(PathBuf);
    impl Drop for Dir {
        fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); }
    }
    fn dir(name: &str) -> Dir {
        let d = std::env::temp_dir().join(format!("mlc-machine-{}-{name}", std::process::id()));
        fs::create_dir_all(&d).unwrap();
        Dir(d)
    }

    #[test]
    fn without_a_limit_it_is_the_machine() {
        let d = dir("free");
        fs::write(d.0.join("memory.max"), "max\n").unwrap();
        let m = read(INFO, "0::/\n", &d.0, "").unwrap();
        assert_eq!(m, Memory { total: 16 * GIB, available: 8 * GIB, pressed: false });
        assert!(read("", "", &d.0, "").is_none());
    }

    #[test]
    fn the_smallest_limit_above_us_counts() {
        let d = dir("v2");
        fs::create_dir_all(d.0.join("a/b")).unwrap();
        for (at, max, used, cache) in [("a", 4 * GIB, 3 * GIB, GIB), ("a/b", 6 * GIB, 0, 0)] {
            fs::write(d.0.join(at).join("memory.max"), max.to_string()).unwrap();
            fs::write(d.0.join(at).join("memory.current"), used.to_string()).unwrap();
            fs::write(d.0.join(at).join("memory.stat"), format!("anon 5\ninactive_file {cache}\n")).unwrap();
        }
        let m = read(INFO, "0::/a/b\n", &d.0, "").unwrap();
        // 3 GiB are used, 1 GiB of it by files that can go.
        assert_eq!(m, Memory { total: 4 * GIB, available: 2 * GIB, pressed: false });
    }

    #[test]
    fn version_1_and_paths_from_outside() {
        let d = dir("v1");
        fs::create_dir_all(d.0.join("memory")).unwrap();
        fs::write(d.0.join("memory/memory.limit_in_bytes"), (2 * GIB).to_string()).unwrap();
        fs::write(d.0.join("memory/memory.usage_in_bytes"), (2 * GIB - 1024).to_string()).unwrap();
        let m = read(INFO, "5:cpu,cpuacct:/x\n4:memory:/docker/abc\n", &d.0, "").unwrap();
        assert_eq!((m.total, m.available, m.pressed), (2 * GIB, 1024, true));
    }

    #[test]
    fn waiting_for_memory_is_pressure() {
        let d = dir("psi");
        let line = |v: &str| format!("some avg10={v} avg60=0.00 avg300=0.00 total=0\nfull avg10=0.00 avg60=0.00 avg300=0.00 total=0\n");
        assert!(!read(INFO, "", &d.0, &line("3.10")).unwrap().pressed);
        assert!(read(INFO, "", &d.0, &line("22.50")).unwrap().pressed);
    }

    #[test]
    fn this_machine() {
        let m = memory().unwrap();
        assert!(m.total > 0 && m.available <= m.total, "{m:?}");
    }
}
