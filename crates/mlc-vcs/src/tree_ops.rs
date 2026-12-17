//! Tree algorithms with structural sharing: build, flatten, patch, diff.

use crate::error::{Result, VcsError};
use crate::id::{ObjectId, ObjectKind};
use crate::object::{EntryKind, Tree, TreeEntry};
use crate::store::{ObjectStore, WriteSession};
use std::collections::BTreeMap;

/// A file (or symlink) in a flattened tree.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FileMeta {
    /// `File` or `Symlink`.
    pub kind: EntryKind,
    pub hash: ObjectId,
    pub exec: bool,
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

/// Store a tree; the empty tree is represented by [`ObjectId::NULL`] and not stored.
pub(crate) fn write_tree(w: &mut WriteSession<'_>, t: &Tree) -> Result<ObjectId> {
    if t.entries.is_empty() {
        return Ok(ObjectId::NULL);
    }
    w.put(ObjectKind::Tree, &t.encode())
}

fn file_of(e: &TreeEntry) -> Option<FileMeta> {
    (e.kind != EntryKind::Dir).then_some(FileMeta { kind: e.kind, hash: e.hash, exec: e.exec })
}

fn dir_of(e: Option<&TreeEntry>) -> ObjectId {
    match e {
        Some(e) if e.kind == EntryKind::Dir => e.hash,
        _ => ObjectId::NULL,
    }
}

pub(crate) fn flatten(store: &ObjectStore, root: &ObjectId) -> Result<FlatTree> {
    let mut out = FlatTree::new();
    flatten_rec(store, root, "", &mut out)?;
    Ok(out)
}

fn flatten_rec(store: &ObjectStore, id: &ObjectId, prefix: &str, out: &mut FlatTree) -> Result<()> {
    for e in read_tree(store, id)?.entries {
        let path = join(prefix, &e.name);
        match e.kind {
            EntryKind::Dir => flatten_rec(store, &e.hash, &path, out)?,
            _ => {
                out.insert(path, FileMeta { kind: e.kind, hash: e.hash, exec: e.exec });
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
    let mut cur = *root;
    let parts: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    for (i, part) in parts.iter().enumerate() {
        let t = read_tree(store, &cur)?;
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

/// Apply `path → Some(file) | None (delete)` changes to `root`, rewriting only
/// the directories on changed paths.
pub(crate) fn apply_changes(
    store: &ObjectStore,
    w: &mut WriteSession<'_>,
    root: &ObjectId,
    changes: &BTreeMap<String, Option<FileMeta>>,
) -> Result<ObjectId> {
    if changes.is_empty() {
        return Ok(*root);
    }
    let list: Vec<(Vec<&str>, Option<FileMeta>)> =
        changes.iter().map(|(p, m)| (p.split('/').filter(|s| !s.is_empty()).collect(), *m)).collect();
    let refs: Vec<(&[&str], Option<FileMeta>)> = list.iter().map(|(p, m)| (p.as_slice(), *m)).collect();
    apply_rec(store, w, root, &refs)
}

fn apply_rec(
    store: &ObjectStore,
    w: &mut WriteSession<'_>,
    id: &ObjectId,
    changes: &[(&[&str], Option<FileMeta>)],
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
                    map.insert(name.to_string(), TreeEntry { name: name.to_string(), kind: f.kind, hash: f.hash, exec: f.exec });
                    continue;
                }
                None => {
                    map.remove(name);
                }
            }
        }
        if !nested.is_empty() {
            let sub = dir_of(map.get(name));
            let new_sub = apply_rec(store, w, &sub, &nested)?;
            if new_sub.is_null() {
                map.remove(name);
            } else {
                map.insert(name.to_string(), TreeEntry { name: name.to_string(), kind: EntryKind::Dir, hash: new_sub, exec: false });
            }
        }
    }
    write_tree(w, &Tree { entries: map.into_values().collect() })
}

/// Build a tree from a flat listing.
pub(crate) fn build_from_flat(store: &ObjectStore, w: &mut WriteSession<'_>, flat: &FlatTree) -> Result<ObjectId> {
    let changes: BTreeMap<String, Option<FileMeta>> = flat.iter().map(|(k, v)| (k.clone(), Some(*v))).collect();
    apply_changes(store, w, &ObjectId::NULL, &changes)
}

/// Changed paths between two trees, skipping identical subtrees. Sorted by path.
pub(crate) fn diff_trees(store: &ObjectStore, a: &ObjectId, b: &ObjectId) -> Result<Vec<TreeChange>> {
    let mut out = Vec::new();
    diff_rec(store, "", a, b, &mut out)?;
    out.sort_by(|x, y| x.0.cmp(&y.0));
    Ok(out)
}

fn diff_rec(store: &ObjectStore, prefix: &str, a: &ObjectId, b: &ObjectId, out: &mut Vec<TreeChange>) -> Result<()> {
    if a == b {
        return Ok(());
    }
    let ta = read_tree(store, a)?;
    let tb = read_tree(store, b)?;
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
            diff_rec(store, &path, &da, &db, out)?;
        }
        let fa = ea.and_then(file_of);
        let fb = eb.and_then(file_of);
        if fa != fb {
            out.push((path, fa, fb));
        }
    }
    Ok(())
}
