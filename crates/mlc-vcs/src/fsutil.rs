//! Filesystem helpers: atomic writes, path validation, ignore-aware walking,
//! APFS clonefile.

use crate::error::{IoCtx, Result, VcsError};
use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// Write `data` to `path` atomically (tmp file + rename).
pub(crate) fn atomic_write(path: &Path, data: &[u8]) -> Result<()> {
    write_replace(path, data, false)
}

/// [`atomic_write`] that is also durable: the tmp file is fsynced before the
/// rename and the directory after it, so a power loss leaves either the old
/// or the complete new file (never an empty one behind the new name). For
/// files whose loss costs correctness, not just time (the object index
/// checkpoint after a GC sweep, `objects/gc.state`).
pub(crate) fn atomic_write_durable(path: &Path, data: &[u8]) -> Result<()> {
    write_replace(path, data, true)
}

fn write_replace(path: &Path, data: &[u8], durable: bool) -> Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir).at(dir)?;
    static C: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = C.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = dir.join(format!(
        ".{}.tmp-{}-{n}",
        path.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default(),
        std::process::id()
    ));
    let written = (|| -> Result<()> {
        let mut f = std::fs::File::create(&tmp).at(&tmp)?;
        f.write_all(data).at(&tmp)?;
        if durable {
            fsync(&f).at(&tmp)?;
        }
        Ok(())
    })();
    if let Err(e) = written.and_then(|()| std::fs::rename(&tmp, path).at(path)) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    if durable {
        std::fs::File::open(dir).and_then(|d| fsync(&d)).at(dir)?;
    }
    Ok(())
}

/// `fsync(2)` (not `F_FULLFSYNC`, which std uses on Apple platforms and which
/// costs milliseconds per call). Same trade-off as SQLite's default on macOS.
pub(crate) fn fsync(f: &std::fs::File) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    // SAFETY: the fd is valid for the lifetime of `f`.
    if unsafe { libc::fsync(f.as_raw_fd()) } == 0 { Ok(()) } else { Err(std::io::Error::last_os_error()) }
}

/// Validate and normalize a repo-relative path (`/`-separated, no `..`, not absolute).
pub fn normalize_rel_path(p: &str) -> Result<String> {
    let p = p.replace('\\', "/");
    let mut parts: Vec<&str> = Vec::new();
    for c in Path::new(&p).components() {
        match c {
            Component::Normal(s) => {
                let s = s.to_str().ok_or_else(|| VcsError::InvalidPath(p.clone()))?;
                parts.push(s);
            }
            Component::CurDir => {}
            _ => return Err(VcsError::InvalidPath(p.clone())),
        }
    }
    let out = parts.join("/");
    if out.is_empty() {
        return Err(VcsError::InvalidPath(p));
    }
    Ok(out)
}

/// A file found while walking a directory.
#[derive(Debug, Clone)]
pub(crate) struct WalkedFile {
    pub rel: String,
    pub abs: PathBuf,
    pub is_symlink: bool,
}

/// Walk `root`, honoring `.gitignore`/`.ignore`/`.git/info/exclude`, including hidden
/// files, skipping `.git` (and `skip_dirs` at the top level). Returns files and symlinks.
/// A folder that cannot be read is left out: for an agent's working copy use [`walk_all`].
pub(crate) fn walk(root: &Path) -> Result<Vec<WalkedFile>> {
    walk_with(root, |_, _| Ok(()))
}

/// [`walk`] that fails on a folder it cannot read (permissions, too many open files): what is missing from the
/// answer is really gone, so the caller may record it as deleted. Something that vanished during the walk is gone.
pub(crate) fn walk_all(root: &Path) -> Result<Vec<WalkedFile>> {
    walk_with(root, |path, source| Err(VcsError::Io { path, source }))
}

/// What a working copy records: everything but what its ignore files name.
fn rules(root: &Path) -> ignore::WalkBuilder {
    let mut b = ignore::WalkBuilder::new(root);
    b.hidden(false).git_ignore(true).git_global(false).git_exclude(true).ignore(true).parents(false).require_git(false).follow_links(false);
    b
}

/// Is the file `rel` below `root` there, and left out by the ignore files ([`walk`] does not list it)? A commit then
/// does not record it, unless the branch has it already.
pub fn is_ignored(root: &Path, rel: &str) -> bool {
    let file = root.join(rel);
    if !file.is_file() {
        return false;
    }
    let mut b = rules(root);
    let to = file.clone();
    // Only the folders that lead to it are read.
    b.filter_entry(move |e| e.file_name() != ".git" && to.starts_with(e.path()));
    !b.build().flatten().any(|e| e.path() == file)
}

/// For each of `folders` (paths below `root`, none inside another): a file in it that a commit records because no ignore
/// file names it. `None`: it holds nothing of the project. What cannot be read counts as such a file.
pub fn recorded_in(root: &Path, folders: &[&str]) -> Vec<Option<String>> {
    let tops: HashMap<PathBuf, usize> = folders.iter().enumerate().map(|(i, f)| (root.join(f), i)).collect();
    let ways: HashSet<PathBuf> = tops.keys().flat_map(|t| t.ancestors().skip(1)).filter(|a| a.starts_with(root)).map(Path::to_path_buf).collect();
    let tops = Arc::new(tops);
    let top = |tops: &HashMap<PathBuf, usize>, p: &Path| p.ancestors().find_map(|a| tops.get(a).copied());
    // One file is enough: the rest of its folder is not read.
    let known: Arc<Vec<AtomicBool>> = Arc::new(folders.iter().map(|_| AtomicBool::new(false)).collect());
    let mut b = rules(root);
    let (t, k) = (tops.clone(), known.clone());
    b.filter_entry(move |e| {
        let wanted = || top(&t, e.path()).is_some_and(|i| !k[i].load(Ordering::Relaxed));
        e.file_name() != ".git" && (ways.contains(e.path()) || wanted())
    });
    let mut out = vec![None; folders.len()];
    for ent in b.build() {
        let path = match &ent {
            Ok(e) if e.file_type().is_some_and(|t| !t.is_dir()) => e.path(),
            Ok(_) => continue,
            Err(e) if e.io_error().is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) => continue,
            Err(e) => path_of(e).unwrap_or(root),
        };
        if let Some(i) = top(&tops, path)
            && !known[i].swap(true, Ordering::Relaxed)
        {
            out[i] = Some(path.strip_prefix(root).unwrap_or(path).to_string_lossy().into_owned());
        }
    }
    out
}

fn walk_with(root: &Path, unreadable: impl Fn(PathBuf, std::io::Error) -> Result<()>) -> Result<Vec<WalkedFile>> {
    let mut b = rules(root);
    b.filter_entry(|e| e.file_name() != ".git");
    let mut out = Vec::new();
    for ent in b.build() {
        let ent = match ent {
            Ok(e) => e,
            Err(err) => {
                tracing::debug!("walk error: {err}");
                let path = path_of(&err).unwrap_or(root).to_path_buf();
                match err.into_io_error() {
                    Some(e) if e.kind() != std::io::ErrorKind::NotFound => unreadable(path, e)?,
                    _ => {}
                }
                continue;
            }
        };
        let Some(ft) = ent.file_type() else { continue };
        if !(ft.is_file() || ft.is_symlink()) {
            continue;
        }
        let abs = ent.path().to_path_buf();
        let Ok(rel) = abs.strip_prefix(root) else { continue };
        let Some(rel) = rel.to_str() else {
            tracing::warn!("skipping non-UTF-8 path {}", abs.display());
            continue;
        };
        out.push(WalkedFile { rel: rel.replace('\\', "/"), abs, is_symlink: ft.is_symlink() });
    }
    Ok(out)
}

/// The path a walk error is about.
fn path_of(e: &ignore::Error) -> Option<&Path> {
    match e {
        ignore::Error::WithPath { path, .. } => Some(path),
        ignore::Error::WithDepth { err, .. } | ignore::Error::WithLineNumber { err, .. } => path_of(err),
        _ => None,
    }
}

/// Read a file (or a symlink's target) as blob content.
pub(crate) fn read_content(abs: &Path, is_symlink: bool) -> Result<Vec<u8>> {
    if is_symlink {
        let t = std::fs::read_link(abs).at(abs)?;
        Ok(t.as_os_str().as_encoded_bytes().to_vec())
    } else {
        std::fs::read(abs).at(abs)
    }
}

pub(crate) fn is_exec(md: &std::fs::Metadata) -> bool {
    md.permissions().mode() & 0o111 != 0
}

pub(crate) fn mtime_ns(md: &std::fs::Metadata) -> i128 {
    md.mtime() as i128 * 1_000_000_000 + md.mtime_nsec() as i128
}

pub(crate) fn now_ns() -> i128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as i128)
        .unwrap_or(0)
}

/// Write a file (or symlink) at `abs`, creating parents and clearing whatever
/// was in the way.
pub(crate) fn write_entry(abs: &Path, data: &[u8], exec: bool, symlink: bool) -> Result<()> {
    if let Some(parent) = abs.parent() {
        ensure_dir(parent)?;
    }
    match std::fs::symlink_metadata(abs) {
        Ok(md) if md.is_dir() => std::fs::remove_dir_all(abs).at(abs)?,
        Ok(md) if md.file_type().is_symlink() || symlink => std::fs::remove_file(abs).at(abs)?,
        _ => {}
    }
    if symlink {
        use std::os::unix::ffi::OsStrExt;
        let target = std::ffi::OsStr::from_bytes(data);
        std::os::unix::fs::symlink(target, abs).at(abs)?;
        return Ok(());
    }
    std::fs::write(abs, data).at(abs)?;
    let mode = if exec { 0o755 } else { 0o644 };
    std::fs::set_permissions(abs, std::fs::Permissions::from_mode(mode)).at(abs)?;
    Ok(())
}

/// Make sure `dir` is a directory, replacing files found on the way.
fn ensure_dir(dir: &Path) -> Result<()> {
    match std::fs::create_dir_all(dir) {
        Ok(()) => Ok(()),
        Err(_) => {
            // Some ancestor is a file: walk down and replace it.
            let mut cur = PathBuf::new();
            for c in dir.components() {
                cur.push(c);
                if let Ok(md) = std::fs::symlink_metadata(&cur)
                    && !md.is_dir()
                {
                    std::fs::remove_file(&cur).at(&cur)?;
                }
            }
            std::fs::create_dir_all(dir).at(dir)
        }
    }
}

/// What is at a path below a folder ([`find`]).
pub(crate) enum Found {
    Nothing,
    /// A file, or a symlink as such.
    File(std::fs::Metadata),
    Folder,
    /// Nothing can be there: this path above it is a file or a symlink.
    Below(String),
}

/// Look what is at `rel` below `root`. A symlink on the way is not followed: behind it
/// is something else, which is never ours to read or change.
pub(crate) fn find(root: &Path, rel: &str) -> Result<Found> {
    let ends = rel.match_indices('/').map(|(i, _)| i).chain([rel.len()]);
    for end in ends {
        let at = root.join(&rel[..end]);
        match std::fs::symlink_metadata(&at) {
            Ok(md) if md.is_dir() => {}
            Ok(md) if end == rel.len() => return Ok(Found::File(md)),
            Ok(_) => return Ok(Found::Below(rel[..end].to_string())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Found::Nothing),
            Err(e) => return Err(e).at(at),
        }
    }
    Ok(Found::Folder)
}

/// Make `dir` a real directory: a file or symlink in its place goes. Its parent is there.
pub(crate) fn real_dir(dir: &Path) -> Result<()> {
    match std::fs::symlink_metadata(dir) {
        Ok(md) if md.is_dir() => return Ok(()),
        Ok(_) => std::fs::remove_file(dir).at(dir)?,
        Err(_) => {}
    }
    std::fs::create_dir(dir).at(dir)
}

/// The file at `rel` below `root` as [`walk`] would list it if no ignore file named it.
pub(crate) fn file_at(root: &Path, rel: &str) -> Option<WalkedFile> {
    let Ok(Found::File(md)) = find(root, rel) else { return None };
    Some(WalkedFile { rel: rel.to_string(), abs: root.join(rel), is_symlink: md.file_type().is_symlink() })
}

/// Is there a file or symlink at `rel` below `root`, whatever ignore files say? One that cannot be
/// looked at is there.
pub fn is_there(root: &Path, rel: &str) -> bool {
    matches!(find(root, rel), Ok(Found::File(_)) | Err(_))
}

/// Remove a file and then any now-empty parent directories up to `root`.
pub(crate) fn remove_entry(root: &Path, rel: &str) -> Result<()> {
    let abs = root.join(rel);
    match std::fs::symlink_metadata(&abs) {
        Ok(md) if md.is_dir() => std::fs::remove_dir_all(&abs).at(&abs)?,
        Ok(_) => std::fs::remove_file(&abs).at(&abs)?,
        Err(_) => return Ok(()),
    }
    let mut p = abs.parent();
    while let Some(dir) = p {
        if dir == root || !dir.starts_with(root) {
            break;
        }
        if std::fs::remove_dir(dir).is_err() {
            break;
        }
        p = dir.parent();
    }
    Ok(())
}

/// Make room for a file at `abs`: its parent becomes a directory (replacing
/// files found on the way) and a directory at `abs` is removed. A file or
/// symlink at `abs` is left for the caller to rename over.
pub(crate) fn clear_for_file(abs: &Path) -> Result<()> {
    if let Some(parent) = abs.parent() {
        ensure_dir(parent)?;
    }
    if let Ok(md) = std::fs::symlink_metadata(abs)
        && md.is_dir()
    {
        std::fs::remove_dir_all(abs).at(abs)?;
    }
    Ok(())
}

/// Clone the file `src` to `dst` (which must not exist) with APFS
/// `clonefile(2)`: `dst` shares `src`'s blocks and gets its mode and times.
/// `Ok(false)` if cloning is unsupported here (other OS, filesystem or
/// volume), so callers copy instead.
pub(crate) fn clone_file(src: &Path, dst: &Path) -> std::io::Result<bool> {
    #[cfg(target_os = "macos")]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let s = CString::new(src.as_os_str().as_bytes()).map_err(std::io::Error::other)?;
        let d = CString::new(dst.as_os_str().as_bytes()).map_err(std::io::Error::other)?;
        const CLONE_NOFOLLOW: u32 = 0x0001;
        // SAFETY: both pointers are valid NUL-terminated C strings.
        if unsafe { libc::clonefile(s.as_ptr(), d.as_ptr(), CLONE_NOFOLLOW) } == 0 {
            return Ok(true);
        }
        let err = std::io::Error::last_os_error();
        match err.raw_os_error() {
            Some(libc::ENOTSUP) | Some(libc::EXDEV) => Ok(false),
            _ => Err(err),
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (src, dst);
        Ok(false)
    }
}

/// Does the file carry extended attributes of its own? macOS itself marks files with where they came from
/// (`com.apple.provenance`), which means nothing here.
pub(crate) fn has_own_xattrs(p: &Path) -> bool {
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::ffi::OsStrExt;
        let Ok(c) = std::ffi::CString::new(p.as_os_str().as_bytes()) else { return true };
        let mut names = [0u8; 256];
        // SAFETY: valid C string; the kernel writes at most `names.len()` bytes.
        let n = unsafe { libc::listxattr(c.as_ptr(), names.as_mut_ptr().cast(), names.len(), libc::XATTR_NOFOLLOW) };
        // More names than fit are an error too: that file has its own.
        usize::try_from(n).map_or(true, |n| names[..n].split(|b| *b == 0).any(|x| !x.is_empty() && x != b"com.apple.provenance"))
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = p;
        false
    }
}

/// Set a file's access and modification times to now (not following symlinks).
pub(crate) fn touch_now(p: &Path) -> Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(p.as_os_str().as_bytes()).map_err(|_| VcsError::InvalidPath(p.display().to_string()))?;
    // SAFETY: valid C string; a null `times` means "now".
    if unsafe { libc::utimensat(libc::AT_FDCWD, c.as_ptr(), std::ptr::null(), libc::AT_SYMLINK_NOFOLLOW) } == 0 {
        Ok(())
    } else {
        Err(VcsError::Io { path: p.to_path_buf(), source: std::io::Error::last_os_error() })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize() {
        assert_eq!(normalize_rel_path("./a/b/../c").ok(), None);
        assert_eq!(normalize_rel_path("a//b/./c").unwrap(), "a/b/c");
        assert!(normalize_rel_path("/etc/passwd").is_err());
        assert!(normalize_rel_path("").is_err());
    }

    #[test]
    fn a_folder_is_recorded_from_unless_all_of_it_is_ignored() {
        let t = tempfile::tempdir().unwrap();
        for (p, text) in [(".gitignore", "target/\nnode_modules/*\n!node_modules/ours\n"), ("target/debug/a", "a"), ("node_modules/x/i.js", "i"), ("web/node_modules/ours", "o"), ("web/node_modules/x/i.js", "i"), ("dist/a.js", "a")] {
            std::fs::create_dir_all(t.path().join(p).parent().unwrap()).unwrap();
            std::fs::write(t.path().join(p), text).unwrap();
        }
        std::fs::write(t.path().join("web/.gitignore"), "node_modules/*\n!node_modules/ours\n").unwrap();
        let recorded: Vec<&str> = ["target", "node_modules", "web/node_modules", "dist", "none"].into_iter().filter(|p| recorded_in(t.path(), &[p]) != [None]).collect();
        assert_eq!(recorded, ["web/node_modules", "dist"]);
    }

    #[test]
    fn ignored_files_are_the_ones_the_walk_leaves_out() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path();
        for (p, text) in [(".gitignore", "out/\n*.log\n!keep.log\n"), ("out/a.txt", "a"), ("b.log", "b"), ("keep.log", "k"), ("src/.gitignore", "/gen.rs\n"), ("src/gen.rs", "g"), ("src/lib.rs", "l"), ("gen.rs", "r")] {
            std::fs::create_dir_all(root.join(p).parent().unwrap()).unwrap();
            std::fs::write(root.join(p), text).unwrap();
        }
        let ignored: Vec<&str> = ["out/a.txt", "b.log", "keep.log", "src/gen.rs", "src/lib.rs", "gen.rs", ".gitignore", "missing.log"].into_iter().filter(|p| is_ignored(root, p)).collect();
        assert_eq!(ignored, ["out/a.txt", "b.log", "src/gen.rs"]);
        let walked: std::collections::BTreeSet<String> = walk(root).unwrap().into_iter().map(|f| f.rel).collect();
        assert!(ignored.iter().all(|p| !walked.contains(*p)) && walked.len() == 5, "{walked:?}");
    }

    /// A folder holds nothing of the project when an ignore file names it, or when one in it names everything.
    #[test]
    fn a_folder_with_something_a_commit_records_says_what() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path();
        let files = [".gitignore", "target/debug/app", "web/.gitignore", "web/build/app.js", "env/.gitignore", "env/bin/python", "jvm/build/src/App.java", "jvm/build/x.log", "kept/out/a", "kept/out/b"];
        for p in files {
            std::fs::create_dir_all(root.join(p).parent().unwrap()).unwrap();
            std::fs::write(root.join(p), if p == "env/.gitignore" { "*\n" } else { "" }).unwrap();
        }
        std::fs::write(root.join(".gitignore"), "target/\n*.log\nkept/out/*\n!kept/out/b\n").unwrap();
        std::fs::write(root.join("web/.gitignore"), "/build\n").unwrap();
        let found = recorded_in(root, &["target", "web/build", "env", "jvm/build", "kept/out", "not/there"]);
        assert_eq!(found, [None, None, None, Some("jvm/build/src/App.java".into()), Some("kept/out/b".into()), None]);
    }
}
