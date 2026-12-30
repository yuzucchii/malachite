//! Questions about processes that more than one crate asks the system: sub-zero, and the backends that run `claude` and
//! ADK in a process group of their own.

/// Does the process group still have a member that runs?
///
/// A member that has ended but was not collected yet does not count. `killpg(group, 0)` alone cannot say that on every
/// system: when only such members are left macOS answers "not permitted", but Linux answers "success", and whoever
/// waits for the group to end before it collects the leader would wait for ever.
pub fn group_alive(pgid: u32) -> bool {
    if pgid <= 1 || pgid > i32::MAX as u32 {
        return false;
    }
    // SAFETY: signal 0 only checks for existence and permission.
    (unsafe { libc::killpg(pgid as libc::pid_t, 0) }) == 0 && has_running_member(pgid)
}

#[cfg(not(target_os = "linux"))]
fn has_running_member(_: u32) -> bool { true }

#[cfg(target_os = "linux")]
fn has_running_member(pgid: u32) -> bool {
    let runs = |pid: u32| Stat::read(pid).is_some_and(|s| s.pgid == pgid && !s.ended());
    // The leader first: while it runs there is no need to look at every process.
    runs(pgid) || pids().into_iter().any(runs)
}

/// Every process of the system that `/proc` shows us.
#[cfg(target_os = "linux")]
pub fn pids() -> Vec<u32> {
    let Ok(dir) = std::fs::read_dir("/proc") else { return Vec::new() };
    let mut out: Vec<u32> = dir.flatten().filter_map(|e| e.file_name().to_str()?.parse().ok()).collect();
    out.sort_unstable();
    out
}

/// `/proc/<pid>/stat`: the fields Malachite uses.
#[cfg(target_os = "linux")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stat {
    pub pid: u32,
    /// At most 15 bytes.
    pub comm: String,
    /// `R`, `S`, `D`, `T`, … `Z` (ended, not collected), `X` (going away).
    pub state: char,
    pub ppid: u32,
    pub pgid: u32,
    /// User and system time of all threads, in clock ticks.
    pub cpu_ticks: u64,
    /// Of the first thread; the number of another thread asks for that one.
    pub nice: i32,
    pub threads: u64,
    /// Clock ticks from the start of the system to the start of the process.
    pub start_ticks: u64,
    /// How it ended, as `wait` gives it. Zero while it runs, and when we may not see it.
    pub exit_code: i32,
}

#[cfg(target_os = "linux")]
impl Stat {
    pub fn read(pid: u32) -> Option<Self> { Self::parse(&std::fs::read(format!("/proc/{pid}/stat")).ok()?) }

    pub fn parse(text: &[u8]) -> Option<Self> {
        let text = String::from_utf8_lossy(text);
        // `pid (name) state …`: a program chooses its name, so it may hold spaces and brackets. The last `)` ends it.
        let (pid, rest) = text.split_once(" (")?;
        let (comm, rest) = rest.rsplit_once(") ")?;
        let f: Vec<&str> = rest.split_ascii_whitespace().collect();
        // Numbered as in proc(5), where `state` is field 3.
        let field = |n: usize| f.get(n - 3).copied();
        let num = |n: usize| field(n)?.parse::<u64>().ok();
        Some(Self {
            pid: pid.trim().parse().ok()?,
            comm: comm.to_string(),
            state: field(3)?.chars().next()?,
            ppid: num(4)? as u32,
            pgid: num(5)? as u32,
            cpu_ticks: num(14)?.saturating_add(num(15)?),
            nice: field(19)?.parse().ok()?,
            threads: num(20)?,
            start_ticks: num(22)?,
            exit_code: field(52).and_then(|v| v.parse().ok()).unwrap_or(0),
        })
    }

    /// Has it ended? A program whose first thread has finished while others still work shows `Z` too, but it runs.
    pub fn ended(&self) -> bool { matches!(self.state, 'X' | 'x') || (self.state == 'Z' && self.threads <= 1) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    fn sleeper() -> std::process::Child {
        Command::new("/bin/sleep").arg("60").stdin(Stdio::null()).process_group(0).spawn().expect("sleep")
    }

    /// Until the process has ended; it stays uncollected (`WNOWAIT`).
    fn wait_ended(pid: u32) {
        // SAFETY: siginfo_t is plain old data and we own the child.
        let r = unsafe {
            let mut info: libc::siginfo_t = std::mem::zeroed();
            libc::waitid(libc::P_PID, pid as libc::id_t, &mut info, libc::WEXITED | libc::WNOWAIT)
        };
        assert_eq!(r, 0, "{}", std::io::Error::last_os_error());
    }

    #[test]
    fn a_group_of_ended_uncollected_processes_is_not_alive() {
        let mut child = sleeper();
        let pgid = child.id();
        assert!(group_alive(pgid));
        child.kill().unwrap();
        wait_ended(pgid);
        assert!(!group_alive(pgid), "the only member has ended; nobody has collected it");
        child.wait().unwrap();
        assert!(!group_alive(pgid));
    }

    #[test]
    fn an_ended_leader_does_not_hide_a_member_that_runs() {
        let mut leader = sleeper();
        let pgid = leader.id();
        let mut member = Command::new("/bin/sleep").arg("60").process_group(pgid as i32).spawn().expect("sleep");
        leader.kill().unwrap();
        wait_ended(pgid);
        assert!(group_alive(pgid));
        member.kill().unwrap();
        member.wait().unwrap();
        let end = Instant::now() + Duration::from_secs(5);
        while group_alive(pgid) && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!group_alive(pgid));
        leader.wait().unwrap();
    }

    #[test]
    fn groups_that_cannot_be_asked_about() {
        for g in [0, 1, u32::MAX] {
            assert!(!group_alive(g));
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn reads_the_line_of_a_process() {
        let line = "42 (a) b (c) S 7 40 40 0 -1 4194304 90 0 0 0 12 34 0 0 20 0 3 0 5566 1000 20 18446744073709551615 1 1 0 0 0 0 0 0 0 0 0 0 17 3 0 0 0 0 0 0 0 0 0 0 0 0 9\n";
        let s = Stat::parse(line.as_bytes()).unwrap();
        assert_eq!((s.pid, s.comm.as_str(), s.state, s.ppid, s.pgid), (42, "a) b (c", 'S', 7, 40));
        assert_eq!((s.cpu_ticks, s.threads, s.start_ticks, s.exit_code), (46, 3, 5566, 9));
        assert!(!s.ended());
        let z = Stat { state: 'Z', ..s };
        assert!(!z.ended(), "two other threads still run");
        assert!(Stat { threads: 1, ..z }.ended());
        assert!(Stat::parse(b"").is_none() && Stat::parse(b"42 (x) S").is_none());

        let me = Stat::read(std::process::id()).unwrap();
        assert!(me.ppid > 0 && me.start_ticks > 0 && pids().contains(&me.pid));
    }
}
