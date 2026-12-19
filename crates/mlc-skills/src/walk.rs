//! A directory walk that never follows a symlink: every entry is classified with `symlink_metadata`.

use std::io;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    File,
    Dir,
    Symlink,
    /// A fifo, socket or device.
    Other,
}

#[derive(Clone, Debug)]
pub struct Entry {
    /// `/`-separated, relative to the walked root (lossy for names that are not UTF-8: see `name_ok`).
    pub rel: String,
    pub kind: Kind,
    pub size: u64,
    pub mode: u32,
    /// Number of path components of `rel`.
    pub depth: usize,
    /// False when a component is not valid UTF-8.
    pub name_ok: bool,
}

impl Entry {
    pub fn executable(&self) -> bool { self.mode & 0o111 != 0 }
    pub fn file_name(&self) -> &str { self.rel.rsplit('/').next().unwrap_or(&self.rel) }
}

pub struct Walk {
    /// Sorted by `rel` (byte order). Directories and files both appear.
    pub entries: Vec<Entry>,
    /// The walk stopped at `max_entries`.
    pub truncated: bool,
}

/// List `root` recursively. `skip` names (matched on the file name at any depth) are left out and not entered.
/// The root itself must be a real directory (not a symlink).
pub fn walk(root: &Path, max_entries: usize, skip: &[&str]) -> io::Result<Walk> {
    let md = std::fs::symlink_metadata(root)?;
    if !md.file_type().is_dir() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a directory (or a symlink)"));
    }
    let mut entries = Vec::new();
    let mut truncated = false;
    let mut stack = vec![(root.to_path_buf(), String::new(), 0usize, true)];
    'outer: while let Some((dir, prefix, depth, ok)) = stack.pop() {
        let mut names: Vec<_> = std::fs::read_dir(&dir)?.collect::<Result<Vec<_>, _>>()?;
        names.sort_by_key(|e| e.file_name());
        for e in names {
            let os = e.file_name();
            let (name, name_ok) = match os.to_str() {
                Some(s) => (s.to_string(), true),
                None => (os.to_string_lossy().into_owned(), false),
            };
            if skip.contains(&name.as_str()) {
                continue;
            }
            if entries.len() >= max_entries {
                truncated = true;
                break 'outer;
            }
            let md = e.metadata()?;
            let ft = md.file_type();
            let kind = if ft.is_symlink() {
                Kind::Symlink
            } else if ft.is_dir() {
                Kind::Dir
            } else if ft.is_file() {
                Kind::File
            } else {
                Kind::Other
            };
            let rel = if prefix.is_empty() { name.clone() } else { format!("{prefix}/{name}") };
            let ent = Entry { rel: rel.clone(), kind, size: md.len(), mode: md.permissions().mode(), depth: depth + 1, name_ok: ok && name_ok };
            if kind == Kind::Dir {
                stack.push((e.path(), rel, depth + 1, ent.name_ok));
            }
            entries.push(ent);
        }
    }
    entries.sort_by(|a, b| a.rel.as_bytes().cmp(b.rel.as_bytes()));
    Ok(Walk { entries, truncated })
}

/// (device, inode) of a file.
pub fn identity(md: &std::fs::Metadata) -> (u64, u64) { (md.dev(), md.ino()) }

/// Open a regular file for reading without being tricked by a symlink swapped in between the check and the open: the
/// path must be a regular file by `lstat`, and the opened handle must be the same file (device and inode).
pub fn open_regular(path: &Path) -> io::Result<std::fs::File> {
    let before = std::fs::symlink_metadata(path)?;
    if !before.file_type().is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a regular file"));
    }
    let f = std::fs::File::open(path)?;
    let after = f.metadata()?;
    if !after.file_type().is_file() || identity(&before) != identity(&after) {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "the file changed while it was opened"));
    }
    Ok(f)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn symlinks_are_listed_not_followed() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path();
        std::fs::create_dir_all(root.join("a/b")).unwrap();
        std::fs::write(root.join("a/b/f.txt"), "x").unwrap();
        std::fs::create_dir(root.join("out")).unwrap();
        std::fs::write(root.join("out/secret"), "s").unwrap();
        std::os::unix::fs::symlink(root.join("out"), root.join("a/link")).unwrap();
        std::os::unix::fs::symlink("nowhere", root.join("dangling")).unwrap();
        std::fs::create_dir(root.join(".git")).unwrap();
        let w = walk(&root.join("a"), 100, &[".git"]).unwrap();
        let rels: Vec<_> = w.entries.iter().map(|e| (e.rel.as_str(), e.kind)).collect();
        assert_eq!(rels, vec![("b", Kind::Dir), ("b/f.txt", Kind::File), ("link", Kind::Symlink)]);
        let w = walk(root, 100, &[".git"]).unwrap();
        assert!(w.entries.iter().all(|e| !e.rel.starts_with(".git")));
        assert!(w.entries.iter().any(|e| e.rel == "dangling" && e.kind == Kind::Symlink));
        assert!(!w.entries.iter().any(|e| e.rel.starts_with("a/link/")), "never descends into a symlinked dir");
        let w = walk(root, 2, &[]).unwrap();
        assert!(w.truncated && w.entries.len() == 2);
        // a symlinked root is refused
        assert!(walk(&root.join("a/link"), 10, &[]).is_err());
    }
}
