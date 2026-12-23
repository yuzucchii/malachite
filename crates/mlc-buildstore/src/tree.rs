//! What a folder consists of: every file, folder and link with what makes it what it is, and how it is made again.

use crate::sys::{self, Time};
use crate::{Error, Result, at};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::ffi::OsStr;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

/// One thing in a folder, the folder itself first (its path is empty). A folder comes before what is in it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    /// Below the folder; the bytes of the path.
    pub path: Vec<u8>,
    pub what: What,
    pub mode: u32,
    pub atime: Time,
    pub mtime: Time,
    pub born: Option<Time>,
    pub flags: u32,
    pub xattrs: Vec<(Vec<u8>, Vec<u8>)>,
    /// Its access control list, in the system's words (macOS).
    pub acl: Option<Vec<u8>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum What {
    Folder,
    /// Its length, and its pieces in order: ids that follow each other as the first of them and how many.
    File { len: u64, pieces: Vec<(u64, u32)> },
    /// A symbolic link and what it says.
    Link(Vec<u8>),
    /// The same file as an entry before it (a hard link).
    Same(u32),
}

/// What tells that something changed since it was looked at: whatever is done to a file changes its `ctime`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Seen {
    path: Vec<u8>,
    ino: u64,
    len: u64,
    mtime: Time,
    ctime: Time,
}

/// A folder as it was found.
pub struct Tree {
    pub entries: Vec<Entry>,
    pub seen: Vec<Seen>,
    /// The bytes of its files.
    pub len: u64,
    /// Bytes on disk that removing it frees (hard links once, what clones share not at all).
    pub frees: u64,
    /// Files and bytes that were left out.
    pub left_out: (u64, u64),
}

fn time(s: i64, ns: i64) -> Time { (s, u32::try_from(ns).unwrap_or(0)) }

pub fn path_in(root: &Path, rel: &[u8]) -> PathBuf { if rel.is_empty() { root.to_path_buf() } else { root.join(OsStr::from_bytes(rel)) } }

/// Everything in `root`. What `skip` names (a path below it) is not looked at.
pub fn read(root: &Path, skip: &dyn Fn(&str) -> bool) -> Result<Tree> {
    let md = std::fs::symlink_metadata(root).map_err(at(root))?;
    if !md.is_dir() {
        return Err(Error::Refused(format!("{} is no folder", root.display())));
    }
    let mut t = Tree { entries: Vec::new(), seen: Vec::new(), len: 0, frees: 0, left_out: (0, 0) };
    let mut links = HashMap::new();
    add(&mut t, &mut links, root, md.dev(), Vec::new(), &md, skip)?;
    for ((_, _), (i, there, found)) in &links {
        // The file has a name outside of the folder: it stays when these go.
        if found < there {
            t.frees -= on_disk(&path_in(root, &t.entries[*i as usize].path));
        }
    }
    Ok(t)
}

fn on_disk(p: &Path) -> u64 {
    let blocks = std::fs::symlink_metadata(p).map_or(0, |m| m.blocks() * 512);
    sys::private_size(p).map_or(blocks, |own| own.min(blocks))
}

type Links = HashMap<(u64, u64), (u32, u64, u64)>;

fn add(t: &mut Tree, links: &mut Links, root: &Path, dev: u64, rel: Vec<u8>, md: &std::fs::Metadata, skip: &dyn Fn(&str) -> bool) -> Result<()> {
    let path = path_in(root, &rel);
    if md.dev() != dev {
        return Err(Error::Refused(format!("{} is another disk", path.display())));
    }
    let (flags, stays) = sys::flags(md);
    if stays {
        return Err(Error::Refused(format!("{} is locked", path.display())));
    }
    let kind = md.file_type();
    let here = t.entries.len() as u32;
    let what = if kind.is_dir() {
        What::Folder
    } else if kind.is_symlink() {
        What::Link(std::fs::read_link(&path).map_err(at(&path))?.into_os_string().into_vec())
    } else if kind.is_file() {
        let again = (md.nlink() > 1).then(|| {
            let l = links.entry((md.dev(), md.ino())).or_insert((here, md.nlink(), 0));
            l.2 += 1;
            l.0
        });
        match again {
            Some(first) if first != here => What::Same(first),
            _ => {
                t.len += md.len();
                t.frees += on_disk(&path);
                What::File { len: md.len(), pieces: Vec::new() }
            }
        }
    } else {
        return Err(Error::Refused(format!("{} is no file, folder or link (a program may use it)", path.display())));
    };
    let folder = what == What::Folder;
    t.seen.push(Seen {
        path: rel.clone(),
        ino: md.ino(),
        len: if folder { 0 } else { md.len() },
        mtime: time(md.mtime(), md.mtime_nsec()),
        ctime: time(md.ctime(), md.ctime_nsec()),
    });
    t.entries.push(Entry {
        path: rel.clone(),
        what,
        mode: md.mode() & 0o7777,
        atime: time(md.atime(), md.atime_nsec()),
        mtime: time(md.mtime(), md.mtime_nsec()),
        born: born(md),
        flags,
        xattrs: sys::xattrs(&path).map_err(at(&path))?,
        acl: sys::acl(&path).map_err(at(&path))?,
    });
    if !folder {
        return Ok(());
    }
    let mut names = std::fs::read_dir(&path).and_then(|d| d.map(|e| e.map(|e| e.file_name())).collect::<std::io::Result<Vec<_>>>()).map_err(at(&path))?;
    names.sort();
    for name in names {
        let mut below = rel.clone();
        if !below.is_empty() {
            below.push(b'/');
        }
        below.extend_from_slice(name.as_bytes());
        let path = path_in(root, &below);
        if skip(&String::from_utf8_lossy(&below)) {
            let (files, bytes) = weigh(&path);
            t.left_out.0 += files;
            t.left_out.1 += bytes;
            t.frees += bytes;
            continue;
        }
        let md = std::fs::symlink_metadata(&path).map_err(at(&path))?;
        add(t, links, root, dev, below, &md, skip)?;
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn born(md: &std::fs::Metadata) -> Option<Time> {
    use std::os::macos::fs::MetadataExt;
    Some(time(md.st_birthtime(), md.st_birthtime_nsec()))
}

#[cfg(not(target_os = "macos"))]
fn born(_: &std::fs::Metadata) -> Option<Time> { None }

/// Files below `p` (or `p` itself) and the bytes that removing them frees.
pub fn weigh(p: &Path) -> (u64, u64) {
    let Ok(md) = std::fs::symlink_metadata(p) else { return (0, 0) };
    if !md.is_dir() {
        return (1, if md.nlink() > 1 { on_disk(p) / md.nlink() } else { on_disk(p) });
    }
    let below = std::fs::read_dir(p).into_iter().flatten().flatten().map(|e| weigh(&e.path()));
    below.fold((0, 0), |a, b| (a.0 + b.0, a.1 + b.1))
}

/// The bytes on the disk that removing the folder frees, and all that its files take (each hard link once).
pub fn sizes(root: &Path) -> (u64, u64) {
    fn add(p: &Path, seen: &mut std::collections::HashSet<u64>, sum: &mut (u64, u64)) {
        for e in std::fs::read_dir(p).into_iter().flatten().flatten() {
            let Ok(md) = e.path().symlink_metadata() else { continue };
            if md.is_dir() {
                add(&e.path(), seen, sum);
            } else if md.nlink() == 1 || seen.insert(md.ino()) {
                sum.0 += on_disk(&e.path());
                sum.1 += md.blocks() * 512;
            }
        }
    }
    let mut sum = (0, 0);
    add(root, &mut Default::default(), &mut sum);
    sum
}

/// Is `root` still what [`read`] found? What was read since changed no `ctime`.
pub fn unchanged(root: &Path, t: &Tree, skip: &dyn Fn(&str) -> bool) -> bool { read(root, skip).is_ok_and(|now| now.seen == t.seen) }

/// The same of a folder that was moved, which changes its own `ctime` and nothing in it.
pub fn unchanged_in(root: &Path, t: &Tree, skip: &dyn Fn(&str) -> bool) -> bool {
    read(root, skip).is_ok_and(|mut now| {
        now.seen.iter_mut().zip(&t.seen).take(1).for_each(|(n, t)| n.ctime = t.ctime);
        now.seen == t.seen
    })
}

/// Give `path` everything about `e` but its contents.
pub fn dress(path: &Path, e: &Entry) -> std::io::Result<()> {
    for (name, value) in &e.xattrs {
        sys::set_xattr(path, name, value)?;
    }
    if e.flags != 0 {
        sys::set_flags(path, e.flags)?;
    }
    if !matches!(e.what, What::Link(_)) {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(e.mode))?;
    }
    sys::set_times(path, e.atime, e.mtime, e.born)?;
    // Last: it may forbid all of the above.
    e.acl.as_ref().map_or(Ok(()), |acl| sys::set_acl(path, Some(acl)))
}

/// Move `folder` with `go` to `to`, also when its own permissions forbid that (macOS asks the folder itself). It has them
/// again afterwards, wherever it is then.
pub fn moving(folder: &Path, to: &Path, go: impl Fn() -> std::io::Result<()>) -> std::io::Result<()> {
    match go() {
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            let (mode, acl) = (std::fs::symlink_metadata(folder)?.permissions(), sys::acl(folder)?);
            open(folder);
            let moved = go();
            let at = if moved.is_ok() { to } else { folder };
            std::fs::set_permissions(at, mode)?;
            if acl.is_some() {
                sys::set_acl(at, acl.as_deref())?;
            }
            moved
        }
        r => r,
    }
}

/// Change something in the folders `dirs`, also when their own permissions forbid that. They have them again afterwards.
pub fn in_folders(dirs: &[&Path], go: impl Fn() -> std::io::Result<()>) -> std::io::Result<()> {
    match go() {
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            let before = dirs.iter().map(|d| Ok((std::fs::symlink_metadata(d)?.permissions(), sys::acl(d)?))).collect::<std::io::Result<Vec<_>>>()?;
            dirs.iter().for_each(|d| open(d));
            let done = go();
            for (d, (mode, acl)) in dirs.iter().zip(before) {
                std::fs::set_permissions(d, mode)?;
                if acl.is_some() {
                    sys::set_acl(d, acl.as_deref())?;
                }
            }
            done
        }
        r => r,
    }
}

/// Move what is in the folder `from` into the folder `to`. What `to` has stays as it is, and so do its times. Interrupted, it
/// can be done again with a new `from`.
pub fn fill(from: &Path, to: &Path) -> std::io::Result<()> {
    let before = std::fs::symlink_metadata(to)?;
    let kind = |p: &Path| std::fs::symlink_metadata(p).map(|m| m.file_type());
    for e in std::fs::read_dir(from)? {
        let name = e?.file_name();
        let a = from.join(&name);
        let put = |b: &Path| in_folders(&[from, to], || moving(&a, b, || sys::rename_new(&a, b)));
        match put(&to.join(&name)) {
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            r => {
                r?;
                continue;
            }
        }
        let b = to.join(&name);
        let (mine, theirs) = (kind(&a)?, kind(&b)?);
        if mine.is_dir() && theirs.is_dir() {
            fill(&a, &b)?;
        } else if mine.is_dir() || theirs.is_dir() {
            // Neither is a newer version of the other: both stay.
            let beside = |n: u32| to.join(format!("{} (restored{})", name.to_string_lossy(), if n == 1 { String::new() } else { format!(" {n}") }));
            let free = (1..).map(beside).find(|p| std::fs::symlink_metadata(p).is_err());
            free.map_or(Ok(()), |p| put(&p))?;
        }
    }
    sys::set_times(to, time(before.atime(), before.atime_nsec()), time(before.mtime(), before.mtime_nsec()), None)
}

/// Let its owner do everything with it. What cannot be opened shows when it is used.
fn open(p: &Path) {
    let _ = sys::set_acl(p, None);
    let _ = std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o700));
}

/// Remove a folder with everything in it, also what is write-protected. Nothing outside is touched: links are not followed.
pub fn remove(p: &Path) -> std::io::Result<()> {
    match std::fs::remove_dir_all(p) {
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            open_up(p);
            std::fs::remove_dir_all(p)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        r => r,
    }
}

fn open_up(p: &Path) {
    let Ok(md) = std::fs::symlink_metadata(p) else { return };
    if !md.is_dir() {
        let _ = sys::set_acl(p, None);
        return;
    }
    open(p);
    for e in std::fs::read_dir(p).into_iter().flatten().flatten() {
        open_up(&e.path());
    }
}

/// Does `path` match `pattern`, or lie in a folder that does? `*` is anything but a slash, `**` any folders between.
pub fn matches(pattern: &str, path: &str) -> bool { is_exactly(pattern, path) || is_exactly(&format!("{pattern}/**"), path) }

/// Does `path` itself match `pattern`? A `**` at the end is everything below.
pub fn is_exactly(pattern: &str, path: &str) -> bool {
    let mut want: Vec<&str> = pattern.split('/').collect();
    // Below is at least one name.
    if want.last() == Some(&"**") {
        want.insert(want.len() - 1, "*");
    }
    let name = |want: &&str, name: &&str| like(want.as_bytes(), name.as_bytes(), |c| *c == b'*', |a, b| a == b);
    like(&want, &path.split('/').collect::<Vec<_>>(), |p| *p == "**", name)
}

/// Is `all` what `want` says, where some of `want` stand for any number of things? Only the last of those is ever tried
/// again, so a pattern full of them takes no longer than its length times that of the text.
fn like<P, S>(want: &[P], all: &[S], any: impl Fn(&P) -> bool, same: impl Fn(&P, &S) -> bool) -> bool {
    let (mut w, mut a) = (0, 0);
    // Behind the last of those, and where what it stands for ends.
    let mut again: Option<(usize, usize)> = None;
    while a < all.len() {
        if want.get(w).is_some_and(&any) {
            w += 1;
            again = Some((w, a));
        } else if want.get(w).is_some_and(|p| same(p, &all[a])) {
            (w, a) = (w + 1, a + 1);
        } else if let Some((behind, end)) = again {
            (w, a) = (behind, end + 1);
            again = Some((w, a));
        } else {
            return false;
        }
    }
    want[w..].iter().all(any)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patterns_name_a_place_and_everything_in_it() {
        for (p, s, is) in [
            ("*/incremental", "debug/incremental", true),
            ("*/incremental", "debug/incremental/x/y", true),
            ("*/incremental", "incremental", false),
            ("*/incremental", "debug/deps/incremental", false),
            ("**/__pycache__", "__pycache__", true),
            ("**/__pycache__", "a/b/__pycache__/c.pyc", true),
            ("**/__pycache__", "a/b", false),
            ("lib*.rlib", "libfoo.rlib", true),
            ("lib*.rlib", "libfoo.rlib.d", false),
            (".cache", ".cache/babel", true),
        ] {
            assert_eq!(matches(p, s), is, "{p} {s}");
        }
        for (p, s, is) in [("*/*", "debug/app", true), ("*/*", "debug/deps/app-1", false), ("*/*", "debug", false), ("dist/**", "dist/a/b.js", true), ("dist/**", "dist", false), ("**/*.app/**", "x/y/My.app/z", true)] {
            assert_eq!(is_exactly(p, s), is, "{p} {s}");
        }
    }

    #[test]
    fn a_pattern_full_of_stars_takes_no_time() {
        let started = std::time::Instant::now();
        let name = "a".repeat(255);
        assert!(!is_exactly(&format!("{}b", "*a".repeat(40)), &name) && is_exactly(&"*a".repeat(40), &name));
        let deep = vec!["a"; 200].join("/");
        assert!(!matches(&format!("{}b", "**/a/".repeat(40)), &deep) && matches(&format!("{}a", "**/a/".repeat(40)), &deep));
        assert!(started.elapsed() < std::time::Duration::from_secs(1), "{:?}", started.elapsed());
    }

    #[test]
    fn what_has_a_name_elsewhere_is_not_freed() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().join("f");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(t.path().join("outside"), vec![1; 1 << 20]).unwrap();
        std::fs::hard_link(t.path().join("outside"), root.join("shared")).unwrap();
        std::fs::write(root.join("own"), vec![2; 1 << 20]).unwrap();
        std::fs::hard_link(root.join("own"), root.join("own-too")).unwrap();
        crate::sys::sync_volume(t.path()).unwrap();
        let tree = read(&root, &|_| false).unwrap();
        assert_eq!(tree.len, 2 << 20);
        assert!((1 << 20..(1 << 20) + 65536).contains(&tree.frees), "{}", tree.frees);
        assert_eq!(tree.entries[2].what, What::Same(1), "{:?}", tree.entries);
    }

    #[test]
    fn a_write_protected_folder_goes_too() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().join("f");
        std::fs::create_dir_all(root.join("a/b")).unwrap();
        std::fs::write(root.join("a/b/c"), "x").unwrap();
        for p in ["a/b", "a"] {
            std::fs::set_permissions(root.join(p), std::fs::Permissions::from_mode(0o555)).unwrap();
        }
        remove(&root).unwrap();
        assert!(!root.exists());
        remove(&root).unwrap();
    }
}
