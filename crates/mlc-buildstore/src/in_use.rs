//! Does a program use a folder right now? Its working folder, its own file or an open file lies in it.

use std::path::{Path, PathBuf};

/// The first program found that uses something in one of `folders`: its number and what it uses. Programs of other users
/// cannot be asked and are not ours. The caller itself does not count.
pub fn in_use(folders: &[&Path]) -> Option<(i32, PathBuf)> {
    // What the kernel says has links resolved.
    let real: Vec<PathBuf> = folders.iter().map(|f| f.canonicalize().unwrap_or_else(|_| f.to_path_buf())).collect();
    let me = std::process::id() as i32;
    processes().into_iter().filter(|p| *p != me).find_map(|pid| uses(pid, &|p| real.iter().any(|f| p.starts_with(f))).map(|p| (pid, p)))
}

#[cfg(target_os = "macos")]
fn processes() -> Vec<i32> {
    // <sys/proc_info.h>
    const UID_ONLY: u32 = 4;
    let mut pids = vec![0i32; 4096];
    loop {
        let size = (pids.len() * size_of::<i32>()) as libc::c_int;
        // SAFETY: the kernel writes at most `size` bytes, which `pids` has.
        let got = unsafe { libc::proc_listpids(UID_ONLY, libc::getuid(), pids.as_mut_ptr().cast(), size) };
        if got == size {
            pids.resize(pids.len() * 2, 0);
            continue;
        }
        pids.truncate(usize::try_from(got).unwrap_or(0) / size_of::<i32>());
        pids.retain(|p| *p > 0);
        return pids;
    }
}

#[cfg(target_os = "macos")]
fn uses(pid: i32, is_inside: &dyn Fn(&Path) -> bool) -> Option<PathBuf> {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    /// `vnode_fdinfowithpath` of <sys/proc_info.h>, which libc does not have.
    #[repr(C)]
    struct OpenFile {
        openflags: u32,
        status: u32,
        offset: libc::off_t,
        kind: i32,
        guardflags: u32,
        vnode: libc::vnode_info_path,
    }
    const FD_VNODE_PATH: libc::c_int = 2;
    // SAFETY: the bytes of a path the kernel wrote (or zeros), as long as `MAXPATHLEN`.
    let path = |v: &libc::vnode_info_path| {
        let b = unsafe { std::slice::from_raw_parts((&raw const v.vip_path).cast::<u8>(), libc::PATH_MAX as usize) };
        PathBuf::from(OsStr::from_bytes(b.split(|c| *c == 0).next().unwrap_or_default()))
    };
    let mut exe = [0u8; 4 * libc::PATH_MAX as usize];
    // SAFETY: the kernel writes at most the size of the buffer.
    let n = unsafe { libc::proc_pidpath(pid, exe.as_mut_ptr().cast(), exe.len() as u32) };
    let exe = Path::new(OsStr::from_bytes(&exe[..usize::try_from(n).unwrap_or(0)]));
    if is_inside(exe) {
        return Some(exe.to_path_buf());
    }
    let size = size_of::<libc::proc_vnodepathinfo>() as libc::c_int;
    // SAFETY: zeros are a valid value of the struct, and the kernel writes at most its size.
    let mut cwd: libc::proc_vnodepathinfo = unsafe { std::mem::zeroed() };
    let got = unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDVNODEPATHINFO, 0, (&raw mut cwd).cast(), size) };
    if got == size {
        let cwd = path(&cwd.pvi_cdir);
        if is_inside(&cwd) {
            return Some(cwd);
        }
    }
    let mut fds: Vec<libc::proc_fdinfo> = Vec::new();
    // SAFETY: no buffer: the answer is the size it takes.
    let need = unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, std::ptr::null_mut(), 0) };
    fds.reserve(usize::try_from(need).unwrap_or(0) / size_of::<libc::proc_fdinfo>() + 16);
    // SAFETY: the kernel writes at most what was reserved, and says how much it wrote.
    unsafe {
        let got = libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, fds.as_mut_ptr().cast(), (fds.capacity() * size_of::<libc::proc_fdinfo>()) as libc::c_int);
        fds.set_len(usize::try_from(got).unwrap_or(0) / size_of::<libc::proc_fdinfo>());
    }
    fds.iter().filter(|f| f.proc_fdtype == libc::PROX_FDTYPE_VNODE as u32).find_map(|f| {
        let size = size_of::<OpenFile>() as libc::c_int;
        // SAFETY: zeros are a valid value of the struct, which has the layout the kernel writes, and at most its size.
        let mut open: OpenFile = unsafe { std::mem::zeroed() };
        let got = unsafe { libc::proc_pidfdinfo(pid, f.proc_fd, FD_VNODE_PATH, (&raw mut open).cast(), size) };
        let p = path(&open.vnode);
        (got == size && is_inside(&p)).then_some(p)
    })
}

#[cfg(target_os = "linux")]
fn processes() -> Vec<i32> { std::fs::read_dir("/proc").into_iter().flatten().flatten().filter_map(|e| e.file_name().to_str()?.parse().ok()).collect() }

#[cfg(target_os = "linux")]
fn uses(pid: i32, is_inside: &dyn Fn(&Path) -> bool) -> Option<PathBuf> {
    let of = PathBuf::from(format!("/proc/{pid}"));
    let fds = std::fs::read_dir(of.join("fd")).into_iter().flatten().flatten().map(|e| e.path());
    [of.join("cwd"), of.join("exe")].into_iter().chain(fds).filter_map(|l| std::fs::read_link(l).ok()).find(|p| is_inside(p))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::process::{Command, Stdio};

    /// A program that says it has started and then waits for its end.
    fn waits(script: &str, cwd: &Path) -> std::process::Child {
        let mut c = Command::new("/bin/sh").args(["-c", &format!("{script}; echo; read x")]).current_dir(cwd).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        c.stdout.as_mut().unwrap().read_exact(&mut [0]).unwrap();
        c
    }

    #[test]
    fn open_files_and_working_folders_are_seen() {
        let t = tempfile::tempdir().unwrap();
        let (a, b) = (t.path().join("a"), t.path().join("ab"));
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        std::fs::write(a.join("f"), "x").unwrap();
        assert_eq!(in_use(&[&a, &b]), None);
        for (script, cwd) in [("exec 5< a/f", t.path()), (":", a.as_path())] {
            let mut c = waits(script, cwd);
            let found = in_use(&[&a]);
            // A folder whose name only begins the same is not it.
            let other = in_use(&[&b]);
            drop(c.stdin.take());
            c.wait().unwrap();
            assert_eq!(found.map(|(pid, _)| pid), Some(c.id() as i32), "{script}");
            assert_eq!(other, None);
        }
        assert_eq!(in_use(&[&a]), None);
    }
}
