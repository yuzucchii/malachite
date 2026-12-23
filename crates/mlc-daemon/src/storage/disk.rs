//! Reading folders for their sizes: names and numbers, never contents. On macOS one call answers for hundreds of files,
//! with what APFS alone knows: which files share their blocks, and how much of a file is its own.

use mlc_protocol::DiskSpace;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::Path;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum What {
    File,
    Folder,
    /// Links, sockets, pipes: never followed, next to no space.
    Else,
}

#[derive(Clone, Debug)]
pub(crate) struct Entry {
    pub name: String,
    pub what: What,
    pub inode: u64,
    pub links: u32,
    /// Blocks on disk, in bytes.
    pub size: u64,
    /// Of those, the ones no other file uses.
    pub own: u64,
    /// The same for every file with the same blocks, and how many files that are. (`0, 1`: nobody shares.)
    pub clone: (u64, u32),
    pub modified_ns: i64,
    /// Nobody may change or remove it until that is taken back (the Finder's "Locked").
    pub locked: bool,
}

/// Blocks next to each other on the disk: where they begin and how many bytes they are.
pub(crate) type Run = (u64, u64);

/// An open folder. Everything goes from folder to folder by name, so a link is never followed and a path is never too
/// long.
pub(crate) struct Folder(OwnedFd);

const OPEN: i32 = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;

fn c(name: &std::ffi::OsStr) -> io::Result<std::ffi::CString> {
    use std::os::unix::ffi::OsStrExt;
    std::ffi::CString::new(name.as_bytes()).map_err(io::Error::other)
}

impl Folder {
    pub fn open(path: &Path) -> io::Result<Folder> {
        let path = c(path.as_os_str())?;
        // SAFETY: a valid C string; the answer is checked.
        Self::of(unsafe { libc::open(path.as_ptr(), OPEN) })
    }

    pub fn open_in(&self, name: &str) -> io::Result<Folder> {
        let name = c(name.as_ref())?;
        // SAFETY: the descriptor is open as long as `self` lives, the name is a valid C string.
        Self::of(unsafe { libc::openat(self.0.as_raw_fd(), name.as_ptr(), OPEN) })
    }

    /// The folder at `rel` below this one (`""`: this one), without following a link on the way.
    pub fn descend(&self, rel: &str) -> io::Result<Folder> {
        let mut at = Folder(self.0.try_clone()?);
        for name in rel.split('/').filter(|n| !n.is_empty()) {
            at = at.open_in(name)?;
        }
        Ok(at)
    }

    fn of(fd: i32) -> io::Result<Folder> {
        // SAFETY: a descriptor the kernel just gave, owned by nobody else.
        if fd < 0 { Err(io::Error::last_os_error()) } else { Ok(Folder(unsafe { OwnedFd::from_raw_fd(fd) })) }
    }

    /// The volume it is on.
    pub fn device(&self) -> io::Result<u64> {
        #[allow(clippy::unnecessary_cast)]
        self.stat("").map(|st| st.st_dev as u64)
    }

    /// When something last came into the folder at `rel` below this one or went out of it. `None`: it is not there.
    pub fn modified_in(&self, rel: &str) -> Option<i64> {
        self.stat(rel).ok().map(|st| st.st_mtime.saturating_mul(1_000_000_000).saturating_add(st.st_mtime_nsec))
    }

    /// Where the blocks of the file `name` are on the disk, in order of the disk. That is how one sees what a file still
    /// shares after it was changed: the clone id is only the same for files that have everything in common.
    #[cfg(target_os = "macos")]
    pub fn runs(&self, name: &str) -> io::Result<Vec<Run>> {
        /// APFS gives out blocks of this size.
        const UNIT: i64 = 4096;
        let name = c(name.as_ref())?;
        // SAFETY: the descriptor is open, the name a valid C string; a pipe or device would not be waited for.
        let fd = unsafe { libc::openat(self.0.as_raw_fd(), name.as_ptr(), libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: a descriptor the kernel just gave, owned by nobody else.
        let file = std::fs::File::from(unsafe { OwnedFd::from_raw_fd(fd) });
        let len = file.metadata()?.len() as i64;
        let (mut at, mut out) = (0, Vec::new());
        while at < len {
            let mut ask = libc::log2phys { l2p_flags: 0, l2p_contigbytes: len - at, l2p_devoffset: at };
            // SAFETY: the kernel reads and writes one `log2phys`, which lives through the call.
            let known = unsafe { libc::fcntl(fd, libc::F_LOG2PHYS_EXT, &raw mut ask) } == 0;
            let (from, n) = (ask.l2p_devoffset, (ask.l2p_contigbytes + UNIT - 1) / UNIT * UNIT);
            if known && from >= 0 && n > 0 {
                out.push((from as u64, n as u64));
                at += n;
                continue;
            }
            // A hole: on to what comes after it.
            // SAFETY: only moves the place in the descriptor, which nobody else uses.
            let next = unsafe { libc::lseek(fd, at, libc::SEEK_DATA) };
            if next <= at {
                break;
            }
            at = next;
        }
        out.sort_unstable();
        Ok(out)
    }

    /// Nothing is shared there (see `read`), so nobody asks.
    #[cfg(not(target_os = "macos"))]
    pub fn runs(&self, _name: &str) -> io::Result<Vec<Run>> { Ok(Vec::new()) }

    fn stat(&self, rel: &str) -> io::Result<libc::stat> {
        let rel = c(if rel.is_empty() { "." } else { rel }.as_ref())?;
        // SAFETY: zeroed is a valid stat; the descriptor is open and the path a valid C string.
        unsafe {
            let mut st: libc::stat = std::mem::zeroed();
            if libc::fstatat(self.0.as_raw_fd(), rel.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) == 0 { Ok(st) } else { Err(io::Error::last_os_error()) }
        }
    }
}

#[cfg(target_os = "macos")]
mod mac {
    use super::*;

    // <sys/attr.h>; with FSOPT_ATTR_CMN_EXTENDED the fork group asks for these.
    const FSOPT_NOFOLLOW: u64 = 0x1;
    const FSOPT_ATTR_CMN_EXTENDED: u64 = 0x20;
    const EXT_PRIVATESIZE: u32 = 0x8;
    const EXT_CLONEID: u32 = 0x100;
    const EXT_CLONE_REFCNT: u32 = 0x1000;
    const ATTR_CMN_ERROR: u32 = 0x2000_0000;
    // <sys/vnode.h>
    const VREG: u32 = 1;
    const VDIR: u32 = 2;

    /// One attribute after the other, as the kernel packs them.
    struct Reader<'a>(&'a [u8]);

    impl<'a> Reader<'a> {
        fn take(&mut self, n: usize) -> io::Result<&'a [u8]> {
            let (head, rest) = self.0.split_at_checked(n).ok_or_else(|| io::Error::other("a folder's answer is cut off"))?;
            self.0 = rest;
            Ok(head)
        }
        fn u32(&mut self) -> io::Result<u32> { Ok(u32::from_ne_bytes(self.take(4)?.try_into().expect("4 bytes"))) }
        fn u64(&mut self) -> io::Result<u64> { Ok(u64::from_ne_bytes(self.take(8)?.try_into().expect("8 bytes"))) }
    }

    impl Folder {
        /// Everything in it. Something that vanished while it was read is left out.
        pub fn read(&self, buf: &mut Vec<u8>) -> io::Result<Vec<Entry>> {
            // SAFETY: zeroed is a valid attrlist (every group empty).
            let mut ask: libc::attrlist = unsafe { std::mem::zeroed() };
            ask.bitmapcount = libc::ATTR_BIT_MAP_COUNT;
            ask.commonattr = libc::ATTR_CMN_RETURNED_ATTRS
                | ATTR_CMN_ERROR
                | libc::ATTR_CMN_NAME
                | libc::ATTR_CMN_OBJTYPE
                | libc::ATTR_CMN_MODTIME
                | libc::ATTR_CMN_FLAGS
                | libc::ATTR_CMN_FILEID;
            ask.fileattr = libc::ATTR_FILE_LINKCOUNT | libc::ATTR_FILE_ALLOCSIZE;
            ask.forkattr = EXT_PRIVATESIZE | EXT_CLONEID | EXT_CLONE_REFCNT;
            buf.resize(128 * 1024, 0);
            let mut out = Vec::new();
            loop {
                // SAFETY: the descriptor is open, the list and the buffer live through the call and are as long as said.
                let n = unsafe {
                    libc::getattrlistbulk(self.0.as_raw_fd(), (&raw mut ask).cast(), buf.as_mut_ptr().cast(), buf.len(), FSOPT_NOFOLLOW | FSOPT_ATTR_CMN_EXTENDED)
                };
                if n < 0 {
                    return Err(io::Error::last_os_error());
                }
                if n == 0 {
                    return Ok(out);
                }
                let mut at = 0;
                for _ in 0..n {
                    let len = Reader(&buf[at..]).u32()? as usize;
                    let one = buf.get(at..at + len).ok_or_else(|| io::Error::other("a folder's answer is cut off"))?;
                    out.extend(entry(one)?);
                    at += len;
                }
            }
        }
    }

    fn entry(one: &[u8]) -> io::Result<Option<Entry>> {
        let mut r = Reader(one);
        r.u32()?;
        // Which of the attributes follow: common, volume, dir, file, fork.
        let (common, _, _, file, fork) = (r.u32()?, r.u32()?, r.u32()?, r.u32()?, r.u32()?);
        if common & ATTR_CMN_ERROR != 0 && r.u32()? != 0 {
            return Ok(None);
        }
        let mut e = Entry { name: String::new(), what: What::Else, inode: 0, links: 1, size: 0, own: 0, clone: (0, 1), modified_ns: 0, locked: false };
        if common & libc::ATTR_CMN_NAME != 0 {
            let here = one.len() - r.0.len();
            let (offset, len) = (r.u32()? as i32, r.u32()? as usize);
            let start = here.saturating_add_signed(offset as isize);
            // The length counts the NUL.
            let name = one.get(start..(start + len).saturating_sub(1)).ok_or_else(|| io::Error::other("a file's name is cut off"))?;
            e.name = String::from_utf8_lossy(name).into_owned();
        }
        if common & libc::ATTR_CMN_OBJTYPE != 0 {
            e.what = match r.u32()? {
                VREG => What::File,
                VDIR => What::Folder,
                _ => What::Else,
            };
        }
        if common & libc::ATTR_CMN_MODTIME != 0 {
            let (s, ns) = (r.u64()? as i64, r.u64()? as i64);
            e.modified_ns = s.saturating_mul(1_000_000_000).saturating_add(ns);
        }
        if common & libc::ATTR_CMN_FLAGS != 0 {
            e.locked = r.u32()? & (libc::UF_IMMUTABLE | libc::UF_APPEND | libc::SF_IMMUTABLE | libc::SF_APPEND) != 0;
        }
        if common & libc::ATTR_CMN_FILEID != 0 {
            e.inode = r.u64()?;
        }
        if file & libc::ATTR_FILE_LINKCOUNT != 0 {
            e.links = r.u32()?;
        }
        if file & libc::ATTR_FILE_ALLOCSIZE != 0 {
            e.size = r.u64()?;
        }
        // A volume that knows nothing of clones shares nothing.
        e.own = e.size;
        if fork & EXT_PRIVATESIZE != 0 {
            e.own = r.u64()?.min(e.size);
        }
        if fork & EXT_CLONEID != 0 {
            e.clone.0 = r.u64()?;
        }
        if fork & EXT_CLONE_REFCNT != 0 {
            e.clone.1 = r.u32()?;
        }
        Ok(Some(e))
    }
}

#[cfg(not(target_os = "macos"))]
impl Folder {
    pub fn read(&self, _buf: &mut Vec<u8>) -> io::Result<Vec<Entry>> {
        use std::os::unix::fs::MetadataExt;
        // `/proc/self/fd` keeps the promise not to follow a link: the folder is the one that was opened.
        let mut out = Vec::new();
        for e in std::fs::read_dir(format!("/proc/self/fd/{}", self.0.as_raw_fd()))?.flatten() {
            let Ok(md) = e.metadata() else { continue };
            let ty = md.file_type();
            let what = if ty.is_file() { What::File } else if ty.is_dir() { What::Folder } else { What::Else };
            let size = md.blocks() * 512;
            out.push(Entry {
                name: e.file_name().to_string_lossy().into_owned(),
                what,
                inode: md.ino(),
                links: u32::try_from(md.nlink()).unwrap_or(u32::MAX),
                size,
                own: size,
                clone: (0, 1),
                modified_ns: md.mtime().saturating_mul(1_000_000_000).saturating_add(md.mtime_nsec()),
                locked: false,
            });
        }
        Ok(out)
    }
}

/// How much a look at the disk may get in the way.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Manners {
    /// Somebody waits for the numbers: the efficient cores, the disk after everybody else.
    Waited,
    /// Nobody does.
    Whenever,
}

/// The calling thread works like that from now on (for good: give it a thread of its own).
pub(crate) fn behave(m: Manners) {
    #[cfg(target_os = "macos")]
    {
        // <sys/resource.h>
        const IOPOL_TYPE_DISK: i32 = 0;
        const IOPOL_SCOPE_THREAD: i32 = 1;
        const IOPOL_THROTTLE: i32 = 3;
        const IOPOL_UTILITY: i32 = 4;
        unsafe extern "C" {
            fn setiopolicy_np(iotype: libc::c_int, scope: libc::c_int, policy: libc::c_int) -> libc::c_int;
        }
        let (qos, disk) = match m {
            Manners::Waited => (libc::qos_class_t::QOS_CLASS_UTILITY, IOPOL_UTILITY),
            Manners::Whenever => (libc::qos_class_t::QOS_CLASS_BACKGROUND, IOPOL_THROTTLE),
        };
        // SAFETY: both only change the calling thread's scheduling.
        unsafe {
            libc::pthread_set_qos_class_self_np(qos, 0);
            setiopolicy_np(IOPOL_TYPE_DISK, IOPOL_SCOPE_THREAD, disk);
        }
    }
    #[cfg(target_os = "linux")]
    {
        let nice = if m == Manners::Waited { 5 } else { 15 };
        // SAFETY: on Linux 0 is the calling thread.
        unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, nice) };
    }
}

/// The disk `dir` is on.
pub(crate) fn space(dir: &Path) -> Option<DiskSpace> {
    let path = c(dir.as_os_str()).ok()?;
    // SAFETY: a zeroed statvfs is valid, the path ends in NUL and both live through the call.
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(path.as_ptr(), &mut st) } != 0 {
        return None;
    }
    #[allow(clippy::unnecessary_cast)]
    let unit = st.f_frsize as u64;
    #[allow(clippy::unnecessary_cast)]
    let (total, free) = (st.f_blocks as u64 * unit, st.f_bavail as u64 * unit);
    Some(DiskSpace { name: volume_name(&path).unwrap_or_else(|| "This disk".into()), total, free })
}

/// The name the Finder shows. The data volume of a Mac is called after its system volume ("Macintosh HD").
#[cfg(target_os = "macos")]
fn volume_name(path: &std::ffi::CStr) -> Option<String> {
    fn of(path: &std::ffi::CStr) -> Option<String> {
        #[repr(C)]
        struct Answer {
            len: u32,
            name: libc::attrreference_t,
            text: [u8; 1024],
        }
        // SAFETY: zeroed is valid for both; the buffer is as long as said.
        unsafe {
            let mut ask: libc::attrlist = std::mem::zeroed();
            ask.bitmapcount = libc::ATTR_BIT_MAP_COUNT;
            ask.volattr = libc::ATTR_VOL_INFO | libc::ATTR_VOL_NAME;
            let mut out: Answer = std::mem::zeroed();
            if libc::getattrlist(path.as_ptr(), (&raw mut ask).cast(), (&raw mut out).cast(), size_of::<Answer>(), 0) != 0 {
                return None;
            }
            let name = std::ffi::CStr::from_bytes_until_nul(&out.text).ok()?;
            Some(name.to_string_lossy().into_owned()).filter(|n| !n.is_empty())
        }
    }
    // SAFETY: zeroed is a valid statfs; the path ends in NUL.
    let mount = unsafe {
        let mut st: libc::statfs = std::mem::zeroed();
        if libc::statfs(path.as_ptr(), &mut st) != 0 {
            return None;
        }
        std::ffi::CStr::from_ptr(st.f_mntonname.as_ptr()).to_owned()
    };
    of(if mount.as_c_str() == c"/System/Volumes/Data" { c"/" } else { &mount })
}

#[cfg(not(target_os = "macos"))]
fn volume_name(_path: &std::ffi::CStr) -> Option<String> { None }

#[cfg(test)]
mod tests {
    use super::*;

    fn read(dir: &Path) -> Vec<Entry> {
        let mut v = Folder::open(dir).unwrap().read(&mut Vec::new()).unwrap();
        v.sort_by(|a, b| a.name.cmp(&b.name));
        v
    }

    #[test]
    fn a_folder_is_read_with_its_sizes() {
        let t = tempfile::tempdir().unwrap();
        let d = t.path();
        std::fs::create_dir(d.join("sub")).unwrap();
        std::fs::write(d.join("a file with ümlauts.txt"), vec![1u8; 10_000]).unwrap();
        std::fs::write(d.join("empty"), "").unwrap();
        std::os::unix::fs::symlink("sub", d.join("link")).unwrap();
        for i in 0..900 {
            std::fs::write(d.join("sub").join(format!("file number {i} with quite a long name so that one answer is not enough")), "x").unwrap();
        }
        // SAFETY: no arguments. Blocks are counted once they are on disk.
        unsafe { libc::sync() };
        let v = read(d);
        assert_eq!(v.iter().map(|e| e.what).collect::<Vec<_>>(), [What::File, What::File, What::Else, What::Folder]);
        assert_eq!(v[0].name, "a file with ümlauts.txt");
        assert_eq!((v[0].size, v[0].own, v[1].size), (12_288, 12_288, 0));
        assert!(v[0].modified_ns > 1_700_000_000_000_000_000 && v[0].inode != 0);
        let sub = read(&d.join("sub"));
        assert_eq!(sub.len(), 900);
        assert!(sub.iter().all(|e| e.size == 4096 && e.links == 1));
        assert!(Folder::open(&d.join("link")).is_err(), "a link is not followed");
        assert!(Folder::open(d).unwrap().descend("link").is_err() && Folder::open(d).unwrap().descend("sub").is_ok());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn clones_and_links_say_so() {
        let t = tempfile::tempdir().unwrap();
        let d = t.path();
        std::fs::write(d.join("a"), vec![7u8; 1 << 20]).unwrap();
        std::fs::copy(d.join("a"), d.join("b")).unwrap();
        std::fs::hard_link(d.join("a"), d.join("c")).unwrap();
        // SAFETY: no arguments.
        unsafe { libc::sync() };
        let v = read(d);
        assert!(v.iter().all(|e| (e.size, e.own, e.clone.1) == (1 << 20, 0, 2)), "{v:?}");
        assert!(v.iter().all(|e| e.clone.0 == v[0].clone.0));
        assert_eq!(v.iter().map(|e| e.links).collect::<Vec<_>>(), [2, 1, 2]);
        assert_eq!(v[0].inode, v[2].inode);
        assert!(v.iter().all(|e| !e.locked));
        let locked = std::process::Command::new("/usr/bin/chflags").arg("uchg").arg(d.join("b")).status().unwrap();
        assert!(locked.success() && read(d).iter().map(|e| e.locked).eq([false, true, false]));
        std::process::Command::new("/usr/bin/chflags").arg("nouchg").arg(d.join("b")).status().unwrap();
    }

    /// Two files that have the same blocks say the same places; one that was written to has some of its own.
    #[cfg(target_os = "macos")]
    #[test]
    fn blocks_have_places() {
        use std::os::unix::fs::FileExt;
        let t = tempfile::tempdir().unwrap();
        let d = t.path();
        std::fs::write(d.join("a"), vec![7u8; 5 << 20]).unwrap();
        std::fs::copy(d.join("a"), d.join("b")).unwrap();
        std::fs::copy(d.join("a"), d.join("c")).unwrap();
        std::fs::OpenOptions::new().write(true).open(d.join("c")).unwrap().write_all_at(b"x", 1 << 20).unwrap();
        std::fs::File::create(d.join("holes")).unwrap().set_len(1 << 30).unwrap();
        // SAFETY: no arguments.
        unsafe { libc::sync() };
        let f = Folder::open(d).unwrap();
        let runs = |n: &str| f.runs(n).unwrap();
        let all = |r: &[Run]| r.iter().map(|r| r.1).sum::<u64>();
        assert_eq!((runs("a"), all(&runs("a")), all(&runs("c"))), (runs("b"), 5 << 20, 5 << 20));
        assert_ne!(runs("a"), runs("c"));
        assert!(runs("holes").is_empty() && f.runs("none").is_err());
    }

    #[test]
    fn the_disk_has_a_name_and_a_size() {
        let s = space(&std::env::temp_dir()).unwrap();
        assert!(s.free > 0 && s.free < s.total && !s.name.is_empty(), "{s:?}");
        assert_eq!(space(Path::new("/no/such/folder")), None);
    }
}
