//! How many files mlcd may have open. launchd starts it with a soft limit of 256: a few dozen agents (a socket and pipes
//! each, their stores, the files of a commit) reach that, and then every commit and every new process fails.
//!
//! The soft limit is raised once, at the start, and only to [`ENOUGH`]. Children inherit it, so it stays a number they can
//! live with: some close every possible descriptor when they start, which takes seconds at "unlimited", and 10,240 is what
//! macOS itself calls the most a process has (`OPEN_MAX`). The hard limit is not touched.

/// `OPEN_MAX` of macOS: `setrlimit` refuses more with a hard limit of "unlimited".
const ENOUGH: u64 = 10_240;

/// The soft limit to ask for; `None`: it is high enough, or cannot be higher.
fn target(soft: u64, hard: u64, per_process: Option<u64>) -> Option<u64> {
    let most = ENOUGH.min(hard).min(per_process.filter(|n| *n > 0).unwrap_or(u64::MAX));
    (most > soft).then_some(most)
}

/// `kern.maxfilesperproc`.
#[cfg(target_os = "macos")]
fn per_process() -> Option<u64> {
    let mut n: libc::c_int = 0;
    let mut len = std::mem::size_of::<libc::c_int>();
    // SAFETY: the name is a C string, and `n` and `len` are valid for the call, which writes at most `len` bytes to `n`.
    let r = unsafe { libc::sysctlbyname(c"kern.maxfilesperproc".as_ptr(), (&raw mut n).cast(), &mut len, std::ptr::null_mut(), 0) };
    (r == 0).then(|| u64::try_from(n).ok()).flatten()
}

#[cfg(not(target_os = "macos"))]
fn per_process() -> Option<u64> { None }

/// Raise the soft limit of this process and say so in the log. mlcd starts with what it has when that fails.
pub fn raise() {
    let mut lim = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    // SAFETY: `lim` is valid for the call, which only writes into it.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut lim) } != 0 {
        tracing::warn!("open files: the limit could not be read: {}", std::io::Error::last_os_error());
        return;
    }
    let before = lim.rlim_cur;
    let Some(want) = target(before, lim.rlim_max, per_process()) else {
        tracing::info!("open files: the limit is {before}");
        return;
    };
    lim.rlim_cur = want;
    // SAFETY: `lim` is a valid `rlimit` that the call only reads.
    if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &lim) } != 0 {
        tracing::warn!("open files: the limit stays {before}, it could not be raised to {want}: {}", std::io::Error::last_os_error());
        return;
    }
    tracing::info!("open files: the limit was raised from {before} to {want}");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_limit_goes_up_as_far_as_the_system_lets_it_and_never_down() {
        let unlimited = libc::RLIM_INFINITY;
        assert_eq!(target(256, unlimited, Some(184_320)), Some(ENOUGH));
        assert_eq!(target(256, 4_096, Some(184_320)), Some(4_096));
        assert_eq!(target(256, unlimited, Some(2_000)), Some(2_000));
        assert_eq!(target(256, unlimited, None), Some(ENOUGH));
        assert_eq!(target(256, unlimited, Some(0)), Some(ENOUGH), "a figure nobody can mean");
        for (soft, hard) in [(ENOUGH, unlimited), (unlimited, unlimited), (65_536, unlimited), (256, 256)] {
            assert_eq!(target(soft, hard, Some(184_320)), None, "{soft} {hard}");
        }
    }
}
