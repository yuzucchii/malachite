//! Tree algorithms with structural sharing: build, flatten, patch, diff.

use crate::error::{Result, VcsError};
use crate::filelog::VersionCtx;
use crate::id::{ObjectId, ObjectKind};
use crate::object::{EntryKind, Tree, TreeEntry};
use crate::store::{ObjectStore, WriteSession};
use std::collections::BTreeMap;

/// A file (or symlink) in a flattened tree.
///
/// `==` compares the version too; use [`FileMeta::same_content`] for "the
/// working copy would look the same" (contents, kind and mode).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct FileMeta {
    /// `File` or `Symlink`.
    pub kind: EntryKind,
    /// Fingerprint: the blob id of the contents.
    pub hash: ObjectId,
    pub exec: bool,
    /// The entry's file version as stored in the tree (`None`: written before
    /// file versions existed, or not committed yet, e.g. a working-copy file).
    pub version: Option<ObjectId>,
}

impl FileMeta {
    /// A file or symlink not yet committed (no version).
    pub fn new(kind: EntryKind, hash: ObjectId, exec: bool) -> FileMeta {
        FileMeta { kind, hash, exec, version: None }
    }

    /// Same contents, kind and mode (versions ignored).
    pub fn same_content(&self, other: &FileMeta) -> bool {
        self.kind == other.kind && self.hash == other.hash && self.exec == other.exec
    }

    pub(crate) fn of_entry(e: &TreeEntry) -> FileMeta {
        FileMeta { kind: e.kind, hash: e.hash, exec: e.exec, version: e.version }
    }
}

/// Two listings hold the same files with the same contents and modes
/// (versions ignored).
pub(crate) fn same_files(a: &FlatTree, b: &FlatTree) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|((pa, ma), (pb, mb))| pa == pb && ma.same_content(mb))
}

/// Can no file be put at `path` in `files`, because a folder with files is
/// there or a part of the way to it is a file?
pub(crate) fn blocked(files: &FlatTree, path: &str) -> bool {
    let below = format!("{path}/");
    files.range(below.clone()..).next().is_some_and(|(p, _)| p.starts_with(&below))
        || path.match_indices('/').any(|(i, _)| files.contains_key(&path[..i]))
}

/// `path → file` for a whole snapshot.
pub type FlatTree = BTreeMap<String, FileMeta>;

/// One changed path between two trees: `(path, before, after)`.
pub type TreeChange = (String, Option<FileMeta>, Option<FileMeta>);

pub(crate) fn read_tree(store: &ObjectStore, id: &ObjectId) -> Result<Tree> {
    if id.is_null() {
        return Ok(Tree::default());
    }
    Tree::decode(&store.get_kind(id, ObjectKind::Tree)?)
}

/// Longest path a snapshot from outside may hold, in bytes (what macOS can open). It
/// also bounds how deep the functions here recurse.
pub(crate) const MAX_PATH: usize = 1024;

/// What it costs to read a directory, in bytes. Even the smallest one takes its time.
pub(crate) fn tree_cost(store: &ObjectStore, id: &ObjectId) -> Result<u64> {
    if id.is_null() { Ok(0) } else { Ok(store.body_len(id)? + 1024) }
}

/// Reads directories for one piece of work until its budget is used up. One that
/// contains the same directory many times over takes a few bytes to store, and
/// going through all of it would never end.
pub(crate) struct Trees<'a> {
    store: &'a ObjectStore,
    left: u64,
}

impl<'a> Trees<'a> {
    /// Room for a few million files.
    const BUDGET: u64 = 512 << 20;

    pub(crate) fn new(store: &'a ObjectStore) -> Self {
        Trees { store, left: Self::BUDGET }
    }

    pub(crate) fn read(&mut self, id: &ObjectId) -> Result<Tree> {
        self.spend(tree_cost(self.store, id)?)?;
        read_tree(self.store, id)
    }

    fn spend(&mut self, bytes: u64) -> Result<()> {
        let too_large = || VcsError::TooLarge("more files and directories than there is room for (a few million)".into());
        self.left = self.left.checked_sub(bytes).ok_or_else(too_large)?;
        Ok(())
    }
}

/// Store a tree; the empty tree is represented by [`ObjectId::NULL`] and not stored.
pub(crate) fn write_tree(w: &mut WriteSession<'_>, t: &Tree) -> Result<ObjectId> {
    if t.entries.is_empty() {
        return Ok(ObjectId::NULL);
    }
    w.put(ObjectKind::Tree, &t.encode())
}

fn file_of(e: &TreeEntry) -> Option<FileMeta> {
    (e.kind != EntryKind::Dir).then(|| FileMeta::of_entry(e))
}

fn dir_of(e: Option<&TreeEntry>) -> ObjectId {
    match e {
        Some(e) if e.kind == EntryKind::Dir => e.hash,
        _ => ObjectId::NULL,
    }
}

pub(crate) fn flatten(store: &ObjectStore, root: &ObjectId) -> Result<FlatTree> {
    let mut out = FlatTree::new();
    flatten_rec(&mut Trees::new(store), root, "", &mut out)?;
    Ok(out)
}

fn flatten_rec(trees: &mut Trees<'_>, id: &ObjectId, prefix: &str, out: &mut FlatTree) -> Result<()> {
    for e in trees.read(id)?.entries {
        let path = join(prefix, &e.name);
        match e.kind {
            EntryKind::Dir => flatten_rec(trees, &e.hash, &path, out)?,
            _ => {
                trees.spend(path.len() as u64)?;
                out.insert(path, FileMeta::of_entry(&e));
            }
        }
    }
    Ok(())
}

fn join(prefix: &str, name: &str) -> String {
    if prefix.is_empty() { name.to_string() } else { format!("{prefix}/{name}") }
}

/// Find the entry at `path` (file or dir).
pub(crate) fn lookup(store: &ObjectStore, root: &ObjectId, path: &str) -> Result<Option<TreeEntry>> {
    let mut trees = Trees::new(store);
    let mut cur = *root;
    let parts: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    for (i, part) in parts.iter().enumerate() {
        let t = trees.read(&cur)?;
        let Some(e) = t.get(part) else { return Ok(None) };
        if i + 1 == parts.len() {
            return Ok(Some(e.clone()));
        }
        if e.kind != EntryKind::Dir {
            return Ok(None);
        }
        cur = e.hash;
    }
    Ok(None)
}

/// The files at `paths` in `root`, in order; a path naming a directory
/// stands for every file below it, a missing path for nothing.
pub(crate) fn lookup_files<'a>(
    store: &ObjectStore,
    root: &ObjectId,
    paths: impl IntoIterator<Item = &'a String>,
) -> Result<Vec<FileMeta>> {
    let mut out = Vec::new();
    for p in paths {
        match lookup(store, root, p)? {
            Some(e) if e.kind == EntryKind::Dir => out.extend(flatten(store, &e.hash)?.into_values()),
            Some(e) => out.push(FileMeta::of_entry(&e)),
            None => {}
        }
    }
    Ok(out)
}

/// Apply `path → Some(file) | None (delete)` changes to `root`, rewriting only
/// the directories on changed paths.
///
/// With `versions`, every file written gets a file version
/// ([`VersionCtx::version_for`]: kept if its contents did not change, else a
/// new one derived from the version it replaces or, for a new path, from a
/// moved file). Without, entries keep the version their [`FileMeta`] names.
pub(crate) fn apply_changes(
    store: &ObjectStore,
    w: &mut WriteSession<'_>,
    root: &ObjectId,
    changes: &BTreeMap<String, Option<FileMeta>>,
    versions: Option<&mut VersionCtx>,
) -> Result<ObjectId> {
    if changes.is_empty() {
        return Ok(*root);
    }
    let list: Vec<(Vec<&str>, Option<FileMeta>)> =
        changes.iter().map(|(p, m)| (p.split('/').filter(|s| !s.is_empty()).collect(), *m)).collect();
    let refs: Vec<(&[&str], Option<FileMeta>)> = list.iter().map(|(p, m)| (p.as_slice(), *m)).collect();
    let mut versions = versions;
    apply_rec(store, w, root, "", &refs, &mut versions)
}

fn apply_rec(
    store: &ObjectStore,
    w: &mut WriteSession<'_>,
    id: &ObjectId,
    prefix: &str,
    changes: &[(&[&str], Option<FileMeta>)],
    versions: &mut Option<&mut VersionCtx>,
) -> Result<ObjectId> {
    let tree = read_tree(store, id)?;
    let mut map: BTreeMap<String, TreeEntry> = tree.entries.into_iter().map(|e| (e.name.clone(), e)).collect();
    // group by first component
    type Group<'a> = (Option<Option<FileMeta>>, Vec<(&'a [&'a str], Option<FileMeta>)>);
    let mut groups: BTreeMap<&str, Group<'_>> = BTreeMap::new();
    for (path, m) in changes {
        if path.is_empty() {
            continue;
        }
        let g = groups.entry(path[0]).or_default();
        if path.len() == 1 {
            g.0 = Some(*m);
        } else {
            g.1.push((&path[1..], *m));
        }
    }
    for (name, (direct, nested)) in groups {
        if let Some(m) = direct {
            match m {
                Some(f) => {
                    // `name` becomes a file: whatever was below it (an old
                    // directory being replaced) is gone with it, so nested
                    // deletions are implied. Nested additions would need
                    // `name` to be a file and a directory at once.
                    if let Some((rest, _)) = nested.iter().find(|(_, m)| m.is_some()) {
                        return Err(VcsError::InvalidPath(format!(
                            "`{name}` is both a file and a directory (contains `{name}/{}`)",
                            rest.join("/")
                        )));
                    }
                    let version = match versions.as_deref_mut() {
                        Some(v) => v.version_for(store, w, &join(prefix, name), &f, map.get(name))?,
                        None => f.version,
                    };
                    map.insert(
                        name.to_string(),
                        TreeEntry { name: name.to_string(), kind: f.kind, hash: f.hash, exec: f.exec, version },
                    );
                    continue;
                }
                None => {
                    map.remove(name);
                }
            }
        }
        if !nested.is_empty() {
            let sub = dir_of(map.get(name));
            let new_sub = apply_rec(store, w, &sub, &join(prefix, name), &nested, versions)?;
            if new_sub.is_null() {
                map.remove(name);
            } else {
                map.insert(
                    name.to_string(),
                    TreeEntry { name: name.to_string(), kind: EntryKind::Dir, hash: new_sub, exec: false, version: None },
                );
            }
        }
    }
    write_tree(w, &Tree { entries: map.into_values().collect() })
}

/// Changed paths between two trees, skipping identical subtrees. Sorted by
/// path. Only changes a working copy would show count (contents, kind, mode):
/// a path whose version alone differs is not listed.
pub(crate) fn diff_trees(store: &ObjectStore, a: &ObjectId, b: &ObjectId) -> Result<Vec<TreeChange>> {
    diff_trees_within(store, a, b, usize::MAX)
}

/// The same for a list that people look at: beyond `limit` changes it is
/// [`VcsError::TooLarge`].
pub(crate) fn diff_trees_within(store: &ObjectStore, a: &ObjectId, b: &ObjectId, limit: usize) -> Result<Vec<TreeChange>> {
    let mut out = Vec::new();
    diff_rec(&mut Trees::new(store), "", a, b, limit, &mut out)?;
    out.sort_by(|x, y| x.0.cmp(&y.0));
    Ok(out)
}

fn diff_rec(trees: &mut Trees<'_>, prefix: &str, a: &ObjectId, b: &ObjectId, limit: usize, out: &mut Vec<TreeChange>) -> Result<()> {
    if a == b {
        return Ok(());
    }
    let ta = trees.read(a)?;
    let tb = trees.read(b)?;
    let mut names: Vec<&str> = ta.entries.iter().chain(tb.entries.iter()).map(|e| e.name.as_str()).collect();
    names.sort_unstable();
    names.dedup();
    for name in names {
        let ea = ta.get(name);
        let eb = tb.get(name);
        if ea == eb {
            continue;
        }
        let path = join(prefix, name);
        let (da, db) = (dir_of(ea), dir_of(eb));
        if da != db {
            diff_rec(trees, &path, &da, &db, limit, out)?;
        }
        let fa = ea.and_then(file_of);
        let fb = eb.and_then(file_of);
        let same = match (&fa, &fb) {
            (Some(a), Some(b)) => a.same_content(b),
            (None, None) => true,
            _ => false,
        };
        if !same {
            if out.len() >= limit {
                return Err(VcsError::TooLarge(format!("more than {limit} changed files")));
            }
            trees.spend(path.len() as u64)?;
            out.push((path, fa, fb));
        }
    }
    Ok(())
}
