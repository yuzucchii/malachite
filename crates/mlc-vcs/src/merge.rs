//! Tree-level 3-way merge. Identical subtrees are short-circuited by hash, so
//! the cost is proportional to the directories that changed on both sides.
//! Files changed on both sides are merged with `diffy`; conflicts produce
//! conflict markers plus an entry in the conflict list and are never fatal.
//!
//! File versions (F0): a file taken from one side keeps that side's version;
//! a file both sides changed gets its version from
//! [`VersionCtx::merge_version`] (the descendant if one side's version
//! descends from the other's, else a new version with both as parents).

use crate::error::Result;
use crate::filelog::VersionCtx;
use crate::id::{ObjectId, ObjectKind};
use crate::object::{EntryKind, Tree, TreeEntry};
use crate::store::{ObjectStore, WriteSession};
use crate::tree_ops::{FileMeta, read_tree, write_tree};

pub(crate) struct MergeResult {
    pub tree: ObjectId,
    pub conflicts: Vec<String>,
}

pub(crate) fn merge_trees(
    store: &ObjectStore,
    w: &mut WriteSession<'_>,
    base: &ObjectId,
    ours: &ObjectId,
    theirs: &ObjectId,
    versions: &mut VersionCtx,
) -> Result<MergeResult> {
    let mut conflicts = Vec::new();
    let mut cx = Cx { store, versions, conflicts: &mut conflicts };
    let tree = merge_rec(&mut cx, w, "", *base, *ours, *theirs)?;
    conflicts.sort();
    conflicts.dedup();
    Ok(MergeResult { tree, conflicts })
}

fn join(prefix: &str, name: &str) -> String {
    if prefix.is_empty() { name.to_string() } else { format!("{prefix}/{name}") }
}

fn dir_of(e: Option<&TreeEntry>) -> ObjectId {
    match e {
        Some(e) if e.kind == EntryKind::Dir => e.hash,
        _ => ObjectId::NULL,
    }
}

fn file_of(e: Option<&TreeEntry>) -> Option<FileMeta> {
    e.filter(|e| e.kind != EntryKind::Dir).map(FileMeta::of_entry)
}

fn file_entry(name: &str, f: FileMeta) -> TreeEntry {
    TreeEntry { name: name.to_string(), kind: f.kind, hash: f.hash, exec: f.exec, version: f.version }
}

fn dir_entry(name: &str, hash: ObjectId) -> TreeEntry {
    TreeEntry { name: name.to_string(), kind: EntryKind::Dir, hash, exec: false, version: None }
}

struct Cx<'a> {
    store: &'a ObjectStore,
    versions: &'a mut VersionCtx,
    conflicts: &'a mut Vec<String>,
}

fn merge_rec(
    cx: &mut Cx<'_>,
    w: &mut WriteSession<'_>,
    prefix: &str,
    base: ObjectId,
    ours: ObjectId,
    theirs: ObjectId,
) -> Result<ObjectId> {
    let store = cx.store;
    if ours == theirs || base == theirs {
        return Ok(ours);
    }
    if base == ours {
        return Ok(theirs);
    }
    let tb = read_tree(store, &base)?;
    let to = read_tree(store, &ours)?;
    let tt = read_tree(store, &theirs)?;
    let mut names: Vec<&str> =
        tb.entries.iter().chain(to.entries.iter()).chain(tt.entries.iter()).map(|e| e.name.as_str()).collect();
    names.sort_unstable();
    names.dedup();
    let mut out: Vec<TreeEntry> = Vec::with_capacity(names.len());
    for name in names {
        let (b, o, t) = (tb.get(name), to.get(name), tt.get(name));
        let pick = if o == t || b == t {
            o.cloned()
        } else if b == o {
            t.cloned()
        } else {
            let path = join(prefix, name);
            let od = dir_of(o);
            let td = dir_of(t);
            let dir = if !od.is_null() || !td.is_null() {
                merge_rec(cx, w, &path, dir_of(b), od, td)?
            } else {
                ObjectId::NULL
            };
            let file = merge_files(cx, w, &path, file_of(b), file_of(o), file_of(t))?;
            match (dir.is_null(), file) {
                (true, None) => None,
                (false, None) => Some(dir_entry(name, dir)),
                (true, Some(f)) => Some(file_entry(name, f)),
                (false, Some(f)) => {
                    // file/directory clash: keep whatever "ours" had.
                    cx.conflicts.push(path);
                    if o.is_some_and(|o| o.kind == EntryKind::Dir) || o.is_none() && !od.is_null() {
                        Some(dir_entry(name, dir))
                    } else {
                        Some(file_entry(name, f))
                    }
                }
            }
        };
        if let Some(e) = pick {
            out.push(e);
        }
    }
    write_tree(w, &Tree { entries: out })
}

fn merge_files(
    cx: &mut Cx<'_>,
    w: &mut WriteSession<'_>,
    path: &str,
    b: Option<FileMeta>,
    o: Option<FileMeta>,
    t: Option<FileMeta>,
) -> Result<Option<FileMeta>> {
    // `==` includes the version: "unchanged on that side" means the very
    // same entry, history included.
    if o == t || b == t {
        return Ok(o);
    }
    if b == o {
        return Ok(t);
    }
    let store = cx.store;
    let conflicts = &mut *cx.conflicts;
    match (o, t) {
        (Some(o), Some(t)) => {
            let exec = if b.map(|b| b.exec) == Some(o.exec) { t.exec } else { o.exec };
            if o.hash == t.hash {
                let version = cx.versions.merge_version(store, w, path, &o, &t, o.hash)?;
                return Ok(Some(FileMeta { exec, version, ..o }));
            }
            if o.kind != EntryKind::File || t.kind != EntryKind::File {
                conflicts.push(path.to_string());
                return Ok(Some(o));
            }
            let base_bytes = match b {
                Some(b) if b.kind == EntryKind::File => store.get_kind(&b.hash, ObjectKind::Blob)?,
                _ => Vec::new(),
            };
            let ob = store.get_kind(&o.hash, ObjectKind::Blob)?;
            let tb = store.get_kind(&t.hash, ObjectKind::Blob)?;
            let (Ok(bs), Ok(os), Ok(ts)) =
                (std::str::from_utf8(&base_bytes), std::str::from_utf8(&ob), std::str::from_utf8(&tb))
            else {
                conflicts.push(path.to_string());
                return Ok(Some(o));
            };
            if os.contains('\0') || ts.contains('\0') {
                conflicts.push(path.to_string());
                return Ok(Some(o));
            }
            let merged = match diffy::merge(bs, os, ts) {
                Ok(s) => s,
                Err(s) => {
                    conflicts.push(path.to_string());
                    s
                }
            };
            let hash = w.put(ObjectKind::Blob, merged.as_bytes())?;
            let version = cx.versions.merge_version(store, w, path, &o, &t, hash)?;
            Ok(Some(FileMeta { kind: EntryKind::File, hash, exec, version }))
        }
        (Some(x), None) | (None, Some(x)) => {
            // modified on one side, deleted on the other: keep the modification.
            conflicts.push(path.to_string());
            Ok(Some(x))
        }
        (None, None) => Ok(None),
    }
}
