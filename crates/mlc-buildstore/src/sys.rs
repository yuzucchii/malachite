//! What the system calls differently on macOS and Linux: extended attributes, times, flags, sharing of blocks, flushing.

use std::ffi::{CStr, CString};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

/// Seconds and nanoseconds, as the file system keeps them.
pub type Time = (i64, u32);

pub fn c_path(p: &Path) -> io::Result<CString> { CString::new(p.as_os_str().as_bytes()).map_err(|_| io::ErrorKind::InvalidInput.into()) }

fn ok(rc: libc::c_int) -> io::Result<()> { if rc == 0 { Ok(()) } else { Err(io::Error::last_os_error()) } }

/// The system writes this one itself, refuses it from anybody else, and no tool reads it.
const OF_THE_SYSTEM: &[u8] = b"com.apple.provenance";

/// The extended attributes of `p` itself (a link is not followed).
pub fn xattrs(p: &Path) -> io::Result<Vec<(Vec<u8>, Vec<u8>)>> {
    let path = c_path(p)?;
    let names = grow(|buf, len| {
        // SAFETY: the path ends in NUL, and the kernel writes at most `len` bytes to `buf` (none when it is null).
        #[cfg(target_os = "macos")]
        unsafe {
            libc::listxattr(path.as_ptr(), buf.cast(), len, libc::XATTR_NOFOLLOW)
        }
        // SAFETY: as above.
        #[cfg(not(target_os = "macos"))]
        unsafe {
            libc::llistxattr(path.as_ptr(), buf.cast(), len)
        }
    });
    let names = match names {
        Ok(n) => n,
        Err(e) if e.raw_os_error() == Some(libc::ENOTSUP) => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut out = Vec::new();
    for name in names.split_inclusive(|b| *b == 0) {
        let Ok(c) = CStr::from_bytes_with_nul(name) else { continue };
        if c.to_bytes() == OF_THE_SYSTEM {
            continue;
        }
        let value = grow(|buf, len| {
            // SAFETY: path and name end in NUL, and the kernel writes at most `len` bytes to `buf`.
            #[cfg(target_os = "macos")]
            unsafe {
                libc::getxattr(path.as_ptr(), c.as_ptr(), buf.cast(), len, 0, libc::XATTR_NOFOLLOW)
            }
            // SAFETY: as above.
            #[cfg(not(target_os = "macos"))]
            unsafe {
                libc::lgetxattr(path.as_ptr(), c.as_ptr(), buf.cast(), len)
            }
        })?;
        out.push((c.to_bytes().to_vec(), value));
    }
    out.sort();
    Ok(out)
}

/// Ask for the size, then for the bytes; again when it grew in between.
fn grow(call: impl Fn(*mut u8, usize) -> isize) -> io::Result<Vec<u8>> {
    loop {
        let n = call(std::ptr::null_mut(), 0);
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        if n == 0 {
            return Ok(Vec::new());
        }
        let mut buf = vec![0u8; n as usize];
        let got = call(buf.as_mut_ptr(), buf.len());
        if got >= 0 {
            buf.truncate(got as usize);
            return Ok(buf);
        }
        let e = io::Error::last_os_error();
        if e.raw_os_error() != Some(libc::ERANGE) {
            return Err(e);
        }
    }
}

pub fn set_xattr(p: &Path, name: &[u8], value: &[u8]) -> io::Result<()> {
    let (path, name) = (c_path(p)?, CString::new(name).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?);
    // SAFETY: path and name end in NUL, and `value` is read for its length.
    #[cfg(target_os = "macos")]
    let rc = unsafe { libc::setxattr(path.as_ptr(), name.as_ptr(), value.as_ptr().cast(), value.len(), 0, libc::XATTR_NOFOLLOW) };
    // SAFETY: as above.
    #[cfg(not(target_os = "macos"))]
    let rc = unsafe { libc::lsetxattr(path.as_ptr(), name.as_ptr(), value.as_ptr().cast(), value.len(), 0) };
    ok(rc)
}

/// Access and change time of `p` itself, and when it was made (macOS).
pub fn set_times(p: &Path, atime: Time, mtime: Time, born: Option<Time>) -> io::Result<()> {
    let path = c_path(p)?;
    let spec = |t: Time| libc::timespec { tv_sec: t.0, tv_nsec: t.1.into() };
    #[cfg(target_os = "macos")]
    if let Some(born) = born {
        // SAFETY: a zeroed attrlist is valid; the kernel reads one timespec, which is what the list names.
        let rc = unsafe {
            let mut list: libc::attrlist = std::mem::zeroed();
            list.bitmapcount = libc::ATTR_BIT_MAP_COUNT;
            list.commonattr = libc::ATTR_CMN_CRTIME;
            let mut t = spec(born);
            libc::setattrlist(path.as_ptr(), (&raw mut list).cast(), (&raw mut t).cast(), size_of::<libc::timespec>(), libc::FSOPT_NOFOLLOW)
        };
        ok(rc)?;
    }
    #[cfg(not(target_os = "macos"))]
    let _ = born;
    let times = [spec(atime), spec(mtime)];
    // SAFETY: the path ends in NUL and `times` holds the two entries the call reads.
    ok(unsafe { libc::utimensat(libc::AT_FDCWD, path.as_ptr(), times.as_ptr(), libc::AT_SYMLINK_NOFOLLOW) })
}

/// The flags of a file (`chflags`) that come back with it, and whether one of them says that it must stay.
#[cfg(target_os = "macos")]
pub fn flags(md: &std::fs::Metadata) -> (u32, bool) {
    use std::os::macos::fs::MetadataExt;
    let f = md.st_flags();
    (f & (libc::UF_NODUMP | libc::UF_OPAQUE | libc::UF_HIDDEN), f & (libc::UF_IMMUTABLE | libc::UF_APPEND | libc::SF_IMMUTABLE | libc::SF_APPEND) != 0)
}

#[cfg(not(target_os = "macos"))]
pub fn flags(_: &std::fs::Metadata) -> (u32, bool) { (0, false) }

#[cfg(target_os = "macos")]
pub fn set_flags(p: &Path, flags: u32) -> io::Result<()> {
    let path = c_path(p)?;
    // SAFETY: the path ends in NUL.
    ok(unsafe { libc::lchflags(path.as_ptr(), flags) })
}

#[cfg(not(target_os = "macos"))]
pub fn set_flags(_: &Path, _: u32) -> io::Result<()> { Ok(()) }

#[cfg(target_os = "macos")]
mod acls {
    use std::ffi::{c_char, c_int, c_uint, c_void};
    // <sys/acl.h>; libc does not have them.
    unsafe extern "C" {
        pub fn acl_get_link_np(path: *const c_char, kind: c_uint) -> *mut c_void;
        pub fn acl_set_link_np(path: *const c_char, kind: c_uint, acl: *mut c_void) -> c_int;
        pub fn acl_to_text(acl: *mut c_void, len: *mut isize) -> *mut c_char;
        pub fn acl_from_text(text: *const c_char) -> *mut c_void;
        pub fn acl_init(count: c_int) -> *mut c_void;
        pub fn acl_free(what: *mut c_void) -> c_int;
    }
    pub const EXTENDED: c_uint = 0x100;
}

/// The access control list of `p` itself, in the system's words; `None` when it has none.
#[cfg(target_os = "macos")]
pub fn acl(p: &Path) -> io::Result<Option<Vec<u8>>> {
    let path = c_path(p)?;
    // SAFETY: the path ends in NUL.
    let acl = unsafe { acls::acl_get_link_np(path.as_ptr(), acls::EXTENDED) };
    if acl.is_null() {
        let e = io::Error::last_os_error();
        return if matches!(e.raw_os_error(), Some(libc::ENOENT | libc::ENOTSUP)) { Ok(None) } else { Err(e) };
    }
    // SAFETY: `acl` is one; the text ends in NUL and is copied before it is freed. Each is freed once.
    unsafe {
        let text = acls::acl_to_text(acl, std::ptr::null_mut());
        let out = if text.is_null() { Err(io::Error::last_os_error()) } else { Ok(Some(CStr::from_ptr(text).to_bytes().to_vec())) };
        if !text.is_null() {
            acls::acl_free(text.cast());
        }
        acls::acl_free(acl);
        out
    }
}

/// `None` takes the list away.
#[cfg(target_os = "macos")]
pub fn set_acl(p: &Path, text: Option<&[u8]>) -> io::Result<()> {
    let path = c_path(p)?;
    let text = text.map(CString::new).transpose().map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
    // SAFETY: path and text end in NUL; `acl` is one the system made, and is freed once.
    unsafe {
        let acl = text.map_or_else(|| acls::acl_init(0), |t| acls::acl_from_text(t.as_ptr()));
        if acl.is_null() {
            return Err(io::Error::last_os_error());
        }
        let done = ok(acls::acl_set_link_np(path.as_ptr(), acls::EXTENDED, acl));
        acls::acl_free(acl);
        done
    }
}

/// Linux keeps them as extended attributes.
#[cfg(not(target_os = "macos"))]
pub fn acl(_: &Path) -> io::Result<Option<Vec<u8>>> { Ok(None) }

#[cfg(not(target_os = "macos"))]
pub fn set_acl(_: &Path, _: Option<&[u8]>) -> io::Result<()> { Ok(()) }

/// The bytes that removing `p` would free: what it does not share with a clone. `None`: the file system does not say.
#[cfg(target_os = "macos")]
pub fn private_size(p: &Path) -> Option<u64> {
    #[repr(C, packed(4))]
    struct Answer {
        length: u32,
        size: i64,
    }
    let path = c_path(p).ok()?;
    let mut answer = Answer { length: 0, size: 0 };
    // SAFETY: a zeroed attrlist is valid, and the kernel writes at most the size of `answer`, which has the layout of the
    // one attribute asked for behind the length.
    let rc = unsafe {
        let mut list: libc::attrlist = std::mem::zeroed();
        list.bitmapcount = libc::ATTR_BIT_MAP_COUNT;
        list.forkattr = libc::ATTR_CMNEXT_PRIVATESIZE;
        libc::getattrlist(path.as_ptr(), (&raw mut list).cast(), (&raw mut answer).cast(), size_of::<Answer>(), libc::FSOPT_NOFOLLOW | libc::FSOPT_ATTR_CMN_EXTENDED)
    };
    let (length, size) = (answer.length, answer.size);
    (rc == 0 && length as usize == size_of::<Answer>()).then(|| u64::try_from(size).unwrap_or(0))
}

#[cfg(not(target_os = "macos"))]
pub fn private_size(_: &Path) -> Option<u64> { None }

/// Everything written to the volume of `p` is on the disk itself when this returns.
#[cfg(target_os = "macos")]
pub fn sync_volume(p: &Path) -> io::Result<()> {
    // <unistd.h>; libc does not have it.
    unsafe extern "C" {
        fn sync_volume_np(path: *const libc::c_char, flags: libc::c_int) -> libc::c_int;
    }
    const FULLSYNC_AND_WAIT: libc::c_int = 0x01 | 0x02;
    let path = c_path(p)?;
    // SAFETY: the path ends in NUL.
    ok(unsafe { sync_volume_np(path.as_ptr(), FULLSYNC_AND_WAIT) })
}

#[cfg(target_os = "linux")]
pub fn sync_volume(p: &Path) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    let f = std::fs::File::open(p)?;
    // SAFETY: `f` is open.
    ok(unsafe { libc::syncfs(f.as_raw_fd()) })
}

/// Two folders change places, at once: whoever looks sees one or the other.
pub fn exchange(a: &Path, b: &Path) -> io::Result<()> {
    let (a, b) = (c_path(a)?, c_path(b)?);
    // SAFETY: both paths end in NUL.
    #[cfg(target_os = "macos")]
    let rc = unsafe { libc::renamex_np(a.as_ptr(), b.as_ptr(), libc::RENAME_SWAP) };
    // SAFETY: as above.
    #[cfg(target_os = "linux")]
    let rc = unsafe { libc::renameat2(libc::AT_FDCWD, a.as_ptr(), libc::AT_FDCWD, b.as_ptr(), libc::RENAME_EXCHANGE) };
    ok(rc)
}

/// Give `a` the name `b`, unless something is called that already (then nothing happens, and the error says so).
pub fn rename_new(a: &Path, b: &Path) -> io::Result<()> {
    let (a, b) = (c_path(a)?, c_path(b)?);
    // SAFETY: both paths end in NUL.
    #[cfg(target_os = "macos")]
    let rc = unsafe { libc::renamex_np(a.as_ptr(), b.as_ptr(), libc::RENAME_EXCL) };
    // SAFETY: as above.
    #[cfg(target_os = "linux")]
    let rc = unsafe { libc::renameat2(libc::AT_FDCWD, a.as_ptr(), libc::AT_FDCWD, b.as_ptr(), libc::RENAME_NOREPLACE) };
    ok(rc)
}

/// The name of this start of the machine: what was written before another one may not have reached the disk.
#[cfg(target_os = "macos")]
pub fn boot() -> String {
    let mut buf = [0u8; 64];
    let mut len = buf.len();
    // SAFETY: `buf` is `len` bytes long and the kernel writes at most that many.
    let rc = unsafe { libc::sysctlbyname(c"kern.bootsessionuuid".as_ptr(), buf.as_mut_ptr().cast(), &mut len, std::ptr::null_mut(), 0) };
    if rc == 0 { CStr::from_bytes_until_nul(&buf).map(|s| s.to_string_lossy().into_owned()).unwrap_or_default() } else { String::new() }
}

#[cfg(target_os = "linux")]
pub fn boot() -> String { std::fs::read_to_string("/proc/sys/kernel/random/boot_id").unwrap_or_default().trim().to_string() }

/// What this file reads or writes is not kept in memory: packing must not push out what programs at work use.
pub fn uncached(f: &std::fs::File) {
    #[cfg(target_os = "macos")]
    {
        use std::os::fd::AsRawFd;
        // SAFETY: `f` is open. When it fails, more is cached.
        unsafe { libc::fcntl(f.as_raw_fd(), libc::F_NOCACHE, 1) };
    }
    #[cfg(not(target_os = "macos"))]
    let _ = f;
}

/// This thread works when nobody else needs the machine.
pub fn step_back() {
    #[cfg(target_os = "macos")]
    {
        // <sys/resource.h>; libc does not have it.
        unsafe extern "C" {
            fn setiopolicy_np(iotype: libc::c_int, scope: libc::c_int, policy: libc::c_int) -> libc::c_int;
        }
        const DISK: libc::c_int = 0;
        const THIS_THREAD: libc::c_int = 1;
        const UTILITY: libc::c_int = 4;
        // SAFETY: both calls only change this thread's own priority.
        unsafe {
            libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_UTILITY, 0);
            setiopolicy_np(DISK, THIS_THREAD, UTILITY);
        }
    }
    // SAFETY: on Linux the nice value belongs to the calling thread.
    #[cfg(target_os = "linux")]
    unsafe {
        libc::setpriority(libc::PRIO_PROCESS, 0, 10);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_start_of_the_machine_has_a_name() {
        assert!(!boot().is_empty());
        assert_eq!(boot(), boot());
    }

    #[test]
    fn two_folders_change_places() {
        let t = tempfile::tempdir().unwrap();
        let (a, b) = (t.path().join("a"), t.path().join("b"));
        std::fs::create_dir_all(a.join("in-a")).unwrap();
        std::fs::create_dir_all(b.join("in-b")).unwrap();
        exchange(&a, &b).unwrap();
        assert!(a.join("in-b").is_dir() && b.join("in-a").is_dir());
        assert!(exchange(&a, &t.path().join("none")).is_err());
        sync_volume(t.path()).unwrap();
        // One that is taken is not replaced.
        assert_eq!(rename_new(&a, &b).unwrap_err().kind(), io::ErrorKind::AlreadyExists);
        rename_new(&a, &t.path().join("c")).unwrap();
        assert!(t.path().join("c/in-b").is_dir() && b.join("in-a").is_dir() && !a.exists());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_clone_shares_what_it_does_not_own() {
        let t = tempfile::tempdir().unwrap();
        let (a, b) = (t.path().join("a"), t.path().join("b"));
        std::fs::write(&a, vec![7u8; 1 << 20]).unwrap();
        sync_volume(t.path()).unwrap();
        let alone = private_size(&a).unwrap();
        assert!(alone >= 1 << 20, "{alone}");
        let (from, to) = (c_path(&a).unwrap(), c_path(&b).unwrap());
        // SAFETY: both paths end in NUL.
        assert_eq!(unsafe { libc::clonefile(from.as_ptr(), to.as_ptr(), 0) }, 0);
        assert!(private_size(&b).unwrap() < 1 << 16);
        assert_eq!(private_size(&t.path().join("none")), None);
    }
}
