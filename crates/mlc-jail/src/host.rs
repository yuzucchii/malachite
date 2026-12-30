//! What the sandbox has to know about this machine: Windows around it, its mounts, its sockets, who may write where.

use std::ffi::{CString, OsStr};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

/// Does this Linux run inside Windows (WSL)? There the drives of the PC are mounted, and any `.exe` starts on Windows.
pub fn is_wsl() -> bool {
    static WSL: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *WSL.get_or_init(|| {
        let interop = std::fs::read_dir("/proc/sys/fs/binfmt_misc")
            .is_ok_and(|d| d.flatten().any(|e| e.file_name().to_string_lossy().starts_with("WSLInterop")));
        interop || std::fs::read_to_string("/proc/sys/kernel/osrelease").is_ok_and(|r| r.to_ascii_lowercase().contains("microsoft"))
    })
}

/// The mount points of a `mountinfo` whose file system is a drive of Windows. A folder of a drive that is mounted a second
/// time somewhere else has the same type, so it is found too.
pub(crate) fn windows_drives(mountinfo: &str) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = mountinfo
        .lines()
        .filter_map(|l| {
            let (left, right) = l.split_once(" - ")?;
            let kind = right.split(' ').next()?;
            matches!(kind, "9p" | "drvfs" | "virtiofs").then(|| unescape(left.split(' ').nth(4).unwrap_or("/")))
        })
        .filter(|p| p != Path::new("/"))
        .collect();
    v.sort();
    v.dedup();
    v
}

/// `mountinfo` writes a space as `\040`.
fn unescape(s: &str) -> PathBuf {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let code = (b[i] == b'\\').then(|| s.get(i + 1..i + 4).and_then(|o| u8::from_str_radix(o, 8).ok())).flatten();
        out.push(code.unwrap_or(b[i]));
        i += if code.is_some() { 4 } else { 1 };
    }
    PathBuf::from(std::ffi::OsString::from_vec(out))
}

/// The files of the Unix sockets that exist now (`/proc/net/unix`; `@…` are abstract and have none).
pub(crate) fn socket_files(table: &[u8]) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = table
        .split(|b| *b == b'\n')
        .filter_map(|l| {
            let i = l.iter().position(|b| *b == b'/')?;
            // A slash inside a name is one of an abstract socket.
            (i > 0 && l[i - 1] == b' ').then(|| PathBuf::from(OsStr::from_bytes(&l[i..])))
        })
        .collect();
    v.sort();
    v.dedup();
    v
}

/// May this process write in `dir`? Only then can the owner's other programs, which run as the same user, replace or add
/// something there.
pub(crate) fn can_write(dir: &Path) -> bool {
    let Ok(c) = CString::new(dir.as_os_str().as_bytes()) else { return false };
    // SAFETY: a NUL-terminated path and a constant.
    unsafe { libc::access(c.as_ptr(), libc::W_OK) == 0 }
}

/// Like `realpath`, for a path whose end does not have to exist.
pub(crate) fn real(p: &Path) -> PathBuf {
    let mut missing = Vec::new();
    let mut at = p;
    loop {
        if let Ok(c) = std::fs::canonicalize(at) {
            return missing.iter().rev().fold(c, |acc, n| acc.join(n));
        }
        match (at.parent(), at.file_name()) {
            (Some(parent), Some(name)) => {
                missing.push(name.to_os_string());
                at = parent;
            }
            _ => return p.to_path_buf(),
        }
    }
}

/// Version of Landlock in this kernel (0: none).
pub(crate) fn landlock_abi() -> i64 {
    // SAFETY: with these arguments the call only returns a number.
    unsafe { libc::syscall(libc::SYS_landlock_create_ruleset, std::ptr::null::<u8>(), 0usize, 1u32) }.max(0) as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drives_of_windows_are_found_by_type() {
        let info = "61 60 0:52 / /mnt/c rw,noatime - 9p C:\\ rw,aname=drvfs;path=C:\\\n\
                    62 60 0:52 /Users/x /home/u/my\\040files rw - 9p C:\\ rw\n\
                    63 60 8:32 / / rw,relatime shared:1 - ext4 /dev/sdc rw\n\
                    64 60 0:60 / /mnt/d rw - virtiofs drvfsd rw\n\
                    65 60 0:61 / /mnt/wsl rw - tmpfs none rw\n";
        assert_eq!(windows_drives(info), [Path::new("/home/u/my files"), Path::new("/mnt/c"), Path::new("/mnt/d")]);
    }

    #[test]
    fn sockets_with_a_file() {
        let t = b"Num       RefCount Protocol Flags    Type St Inode Path\n\
                  0: 00000002 00000000 00010000 0001 01 1 /run/a b.sock\n\
                  0: 00000002 00000000 00010000 0001 01 2 @abstract/x\n\
                  0: 00000003 00000000 00000000 0001 03 3\n";
        assert_eq!(socket_files(t), [Path::new("/run/a b.sock")]);
    }

    #[test]
    fn a_missing_end_stays() {
        let t = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(t.path()).unwrap();
        std::fs::create_dir(root.join("a")).unwrap();
        std::os::unix::fs::symlink(root.join("a"), root.join("l")).unwrap();
        assert_eq!(real(&root.join("l/x/y")), root.join("a/x/y"));
    }
}
