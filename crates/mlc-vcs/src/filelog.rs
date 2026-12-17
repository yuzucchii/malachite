//! Per-file history (`docs/VCS_FINGERPRINT_PLAN.md` §2, milestone F0): the
//! Mercurial filelog analogue.
//!
//! * **Writing.** Every write path (commit, import, merge, workspace commit)
//!   builds its tree through a [`VersionCtx`], which gives each file it writes
//!   a [`FileVersion`]: unchanged contents keep their version; changed
//!   contents get a new version whose parent is the one it replaces; a new
//!   path whose contents equal a file deleted by the same change is that
//!   file, moved (exact-fingerprint rename carry), and an explicit move names
//!   its source. Merges use [`VersionCtx::merge_version`] (Mercurial's
//!   `_filecommit` rules).
//! * **Migration.** A tree entry written before versions existed has none; it
//!   reads as the parentless [`FileVersion::root`] of its contents. That
//!   record is stored the first time a new version derives from it, so the
//!   first commit touching a file starts its history, and two branches that
//!   both change a pre-version file still share an ancestor.
//! * **Reading.** [`Repo::file_common_ancestors`] / [`Repo::file_ancestor`]
//!   find the per-file common ancestor(s) along version parents, not along
//!   changesets, so criss-cross project histories resolve per file.
//!   [`Repo::file_version_change`] maps a version back to the changeset that
//!   introduced it (by [`crate::object::change_key`]).
//!
//! GC: a tree references the versions of its files, and a version references
//! its fingerprint and its parents (all strong edges: mark, fsck, the edge
//! sidecars and cruft recovery follow them, see `gc::edges::decode_children`).

use crate::error::{Result, VcsError};
use crate::fsutil;
use crate::id::{ObjectId, ObjectKind};
use crate::object::{EntryKind, FileVersion, TreeEntry};
use crate::repo::Repo;
use crate::store::{ObjectStore, WriteSession};
use crate::tree_ops::{self, FileMeta};
use mlc_protocol::ChangesetId;
use std::collections::{BinaryHeap, HashMap, HashSet, VecDeque};

// ───────────────────────────── writing ─────────────────────────────

/// Assigns file versions while one change's tree is written.
pub(crate) struct VersionCtx {
    /// [`crate::object::change_key`] of the changeset being written.
    change: ObjectId,
    /// Explicit moves: destination path → the source file (in the base).
    explicit: HashMap<String, FileMeta>,
    /// Files deleted by this change, by fingerprint, in path order: a new
    /// path with the same contents is the first unclaimed one, moved.
    deleted: HashMap<ObjectId, VecDeque<FileMeta>>,
    /// Generations of versions seen so far.
    gens: HashMap<ObjectId, u64>,
    /// Path → version of every file written (in write order).
    pub(crate) assigned: Vec<(String, Option<ObjectId>)>,
    /// New version records written (dedup hits included).
    pub(crate) written: usize,
}

impl VersionCtx {
    /// `deleted`: the base files this change removes (rename detection);
    /// `explicit`: destination → source of the moves the caller recorded.
    /// A source named by an explicit move is not offered to detection.
    pub(crate) fn new(
        change: ObjectId,
        deleted: impl IntoIterator<Item = FileMeta>,
        explicit: HashMap<String, FileMeta>,
    ) -> VersionCtx {
        let mut claimed: Vec<FileMeta> = explicit.values().copied().collect();
        let mut by_fp: HashMap<ObjectId, VecDeque<FileMeta>> = HashMap::new();
        for m in deleted {
            if let Some(k) = claimed.iter().position(|c| c.hash == m.hash && c.version == m.version) {
                claimed.swap_remove(k);
                continue;
            }
            by_fp.entry(m.hash).or_default().push_back(m);
        }
        VersionCtx { change, explicit, deleted: by_fp, gens: HashMap::new(), assigned: Vec::new(), written: 0 }
    }

    /// The version `new` gets at `path`, replacing `old` (the entry there in
    /// the base tree, if any). Writes the new version record if one is needed.
    pub(crate) fn version_for(
        &mut self,
        store: &ObjectStore,
        w: &mut WriteSession<'_>,
        path: &str,
        new: &FileMeta,
        old: Option<&TreeEntry>,
    ) -> Result<Option<ObjectId>> {
        let v = self.decide(store, w, path, new, old)?;
        self.assigned.push((path.to_string(), v));
        Ok(v)
    }

    fn decide(
        &mut self,
        store: &ObjectStore,
        w: &mut WriteSession<'_>,
        path: &str,
        new: &FileMeta,
        old: Option<&TreeEntry>,
    ) -> Result<Option<ObjectId>> {
        if new.version.is_some() {
            return Ok(new.version);
        }
        if let Some(src) = self.explicit.get(path).copied() {
            return self.write(store, w, new.hash, &[src]).map(Some);
        }
        let old = old.filter(|e| e.kind != EntryKind::Dir).map(FileMeta::of_entry);
        match old {
            // Same contents (a mode change, or rewritten unchanged): same version.
            Some(o) if o.hash == new.hash => Ok(o.version),
            Some(o) => self.write(store, w, new.hash, &[o]).map(Some),
            None => {
                let moved = self.deleted.get_mut(&new.hash).and_then(|q| q.pop_front());
                match moved {
                    Some(src) => self.write(store, w, new.hash, &[src]).map(Some),
                    None => self.write(store, w, new.hash, &[]).map(Some),
                }
            }
        }
    }

    /// The version a merge result with contents `fingerprint` gets from the
    /// two sides' files (Mercurial's `_filecommit`): when one side's version
    /// descends from the other's, it is the only parent, and its version is
    /// reused if the contents are its own; otherwise a new version with both
    /// parents (ours first).
    pub(crate) fn merge_version(
        &mut self,
        store: &ObjectStore,
        w: &mut WriteSession<'_>,
        path: &str,
        ours: &FileMeta,
        theirs: &FileMeta,
        fingerprint: ObjectId,
    ) -> Result<Option<ObjectId>> {
        let (vo, vt) = (version_ref(ours), version_ref(theirs));
        let parents: Vec<FileMeta> = if vo == vt || is_ancestor_in(store, &vt, &vo)? {
            vec![*ours]
        } else if is_ancestor_in(store, &vo, &vt)? {
            vec![*theirs]
        } else {
            vec![*ours, *theirs]
        };
        let v = match parents.as_slice() {
            [p] if p.hash == fingerprint => p.version,
            ps => Some(self.write(store, w, fingerprint, ps)?),
        };
        self.assigned.push((path.to_string(), v));
        Ok(v)
    }

    /// Store a version of `fingerprint` derived from `parents`.
    fn write(
        &mut self,
        store: &ObjectStore,
        w: &mut WriteSession<'_>,
        fingerprint: ObjectId,
        parents: &[FileMeta],
    ) -> Result<ObjectId> {
        let mut ids: Vec<ObjectId> = Vec::with_capacity(parents.len());
        let mut generation = 0;
        for p in parents {
            let id = self.parent_ref(w, p)?;
            if !ids.contains(&id) {
                generation = generation.max(self.generation(store, &id)?);
                ids.push(id);
            }
        }
        let v = FileVersion { fingerprint, parents: ids, change: self.change, generation: generation + 1 };
        let id = w.put(ObjectKind::FileVersion, &v.encode())?;
        self.gens.insert(id, v.generation);
        self.written += 1;
        Ok(id)
    }

    /// The stored version of `m` as a parent: its version, or (pre-version
    /// entry) its root version, stored now so the edge never dangles.
    fn parent_ref(&mut self, w: &mut WriteSession<'_>, m: &FileMeta) -> Result<ObjectId> {
        if let Some(v) = m.version {
            return Ok(v);
        }
        let root = FileVersion::root(m.hash);
        let id = w.put(ObjectKind::FileVersion, &root.encode())?;
        self.gens.insert(id, root.generation);
        Ok(id)
    }

    fn generation(&mut self, store: &ObjectStore, id: &ObjectId) -> Result<u64> {
        if let Some(g) = self.gens.get(id) {
            return Ok(*g);
        }
        let g = read_version(store, id)?.generation;
        self.gens.insert(*id, g);
        Ok(g)
    }
}

/// The version id a file entry stands for (pre-version entries: their root).
pub(crate) fn version_ref(m: &FileMeta) -> ObjectId {
    m.version.unwrap_or_else(|| FileVersion::root(m.hash).id())
}

pub(crate) fn read_version(store: &ObjectStore, id: &ObjectId) -> Result<FileVersion> {
    FileVersion::decode(&store.get_kind(id, ObjectKind::FileVersion)?)
}

/// `(generation, parents)` of a version for the ancestry walks. A version
/// that is not stored is the root of a pre-version entry nothing derived from
/// yet (parents are always stored before their children): a parentless
/// generation-1 version.
pub(crate) fn node(store: &ObjectStore, id: &ObjectId) -> Result<(u64, Vec<ObjectId>)> {
    match read_version(store, id) {
        Ok(v) => Ok((v.generation, v.parents)),
        Err(VcsError::NotFound(_)) if !store.contains(id) => Ok((1, vec![])),
        Err(e) => Err(e),
    }
}

// ───────────────────────────── ancestry ─────────────────────────────

/// `(generation, parents)` of a version (see [`node`]).
pub(crate) type LoadNode<'a> = dyn FnMut(&ObjectId) -> Result<(u64, Vec<ObjectId>)> + 'a;

/// The heads of the common ancestors of `a` and `b` (a version counts as its
/// own ancestor): every version that is an ancestor of both and not an
/// ancestor of another such version. Sorted best first: highest generation,
/// then smallest id. Empty when the histories are unrelated.
///
/// Walks parents in decreasing generation (a parent's generation is always
/// below its child's, so a version's flags are final when it is popped),
/// painting A and B; a version with both is a head and poisons (STALE) its
/// ancestors. Stops when only poisoned versions are left to visit.
pub(crate) fn common_ancestor_heads(
    load: &mut LoadNode<'_>,
    a: ObjectId,
    b: ObjectId,
) -> Result<Vec<ObjectId>> {
    if a == b {
        return Ok(vec![a]);
    }
    const A: u8 = 1;
    const B: u8 = 2;
    const STALE: u8 = 4;
    let mut flags: HashMap<ObjectId, u8> = HashMap::new();
    let mut gens: HashMap<ObjectId, u64> = HashMap::new();
    let mut parents_of: HashMap<ObjectId, Vec<ObjectId>> = HashMap::new();
    let mut heap: BinaryHeap<(u64, std::cmp::Reverse<ObjectId>)> = BinaryHeap::new();
    let mut queued: HashSet<ObjectId> = HashSet::new();
    let mut pending = 0usize; // queued versions that are not STALE
    let mut heads = Vec::new();
    for (id, f) in [(a, A), (b, B)] {
        let (g, ps) = load(&id)?;
        gens.insert(id, g);
        parents_of.insert(id, ps);
        flags.insert(id, f);
        heap.push((g, std::cmp::Reverse(id)));
        queued.insert(id);
        pending += 1;
    }
    while pending > 0 {
        let Some((_, std::cmp::Reverse(id))) = heap.pop() else { break };
        queued.remove(&id);
        let mut f = flags[&id];
        if f & STALE == 0 {
            pending -= 1;
            if f & (A | B) == A | B {
                heads.push(id);
                f |= STALE;
            }
        }
        let ps = parents_of.remove(&id).unwrap_or_default();
        for p in ps {
            let old = flags.get(&p).copied();
            let new = old.unwrap_or(0) | f;
            if old == Some(new) {
                continue;
            }
            flags.insert(p, new);
            if old.is_none() {
                let (g, pps) = load(&p)?;
                gens.insert(p, g);
                parents_of.insert(p, pps);
                heap.push((g, std::cmp::Reverse(p)));
                queued.insert(p);
                if new & STALE == 0 {
                    pending += 1;
                }
            } else if queued.contains(&p) && old.unwrap_or(0) & STALE == 0 && new & STALE != 0 {
                pending -= 1;
            }
        }
    }
    heads.sort_by(|x, y| gens[y].cmp(&gens[x]).then(x.cmp(y)));
    Ok(heads)
}

/// Is `a` an ancestor of (or equal to) `b` along version parents?
pub(crate) fn is_ancestor_with(
    load: &mut LoadNode<'_>,
    a: ObjectId,
    b: ObjectId,
) -> Result<bool> {
    if a == b {
        return Ok(true);
    }
    let (ga, _) = load(&a)?;
    let mut stack = vec![b];
    let mut seen = HashSet::from([b]);
    while let Some(id) = stack.pop() {
        let (g, ps) = load(&id)?;
        if g <= ga {
            continue; // `a` would have to be a proper descendant: impossible
        }
        for p in ps {
            if p == a {
                return Ok(true);
            }
            if seen.insert(p) {
                stack.push(p);
            }
        }
    }
    Ok(false)
}

pub(crate) fn is_ancestor_in(store: &ObjectStore, a: &ObjectId, b: &ObjectId) -> Result<bool> {
    is_ancestor_with(&mut |id: &ObjectId| node(store, id), *a, *b)
}

// ───────────────────────────── Repo API ─────────────────────────────

impl Repo {
    /// Read a stored file version.
    pub fn file_version(&self, id: &ObjectId) -> Result<FileVersion> {
        read_version(&self.inner.store, id)
    }

    /// The version of the file at `path` in changeset `cs` (`None` if there is
    /// no file there). A file last written before versions existed reports its
    /// root version ([`FileVersion::root`]), which may not be stored yet.
    pub fn file_version_at(&self, cs: &ChangesetId, path: &str) -> Result<Option<ObjectId>> {
        let path = fsutil::normalize_rel_path(path)?;
        let tree = self.tree_of(cs)?;
        Ok(tree_ops::lookup(&self.inner.store, &tree, &path)?.and_then(|e| e.file_version()))
    }

    /// The heads of the common ancestors of two versions of a file (per-file
    /// history, like Mercurial's filelog `commonancestorsheads`), best first
    /// (highest generation, then smallest id). Several in a criss-cross
    /// history; none if the two histories are unrelated (e.g. a file deleted
    /// and added again starts a new history).
    pub fn file_common_ancestors(&self, a: &ObjectId, b: &ObjectId) -> Result<Vec<ObjectId>> {
        let store = &self.inner.store;
        common_ancestor_heads(&mut |id: &ObjectId| node(store, id), *a, *b)
    }

    /// The per-file common ancestor of two versions (the first of
    /// [`Repo::file_common_ancestors`]; deterministic and symmetric).
    pub fn file_ancestor(&self, a: &ObjectId, b: &ObjectId) -> Result<Option<ObjectId>> {
        Ok(self.file_common_ancestors(a, b)?.into_iter().next())
    }

    /// Is version `a` an ancestor of (or equal to) version `b`?
    pub fn file_is_ancestor(&self, a: &ObjectId, b: &ObjectId) -> Result<bool> {
        is_ancestor_in(&self.inner.store, a, b)
    }

    /// The changeset that introduced version `v`, searched in the history of
    /// `from` (newest first). `None` for a root version of a pre-version file
    /// or if no changeset in that history introduced it.
    pub fn file_version_change(&self, from: &ChangesetId, v: &ObjectId) -> Result<Option<ChangesetId>> {
        let change = match read_version(&self.inner.store, v) {
            Ok(fv) => fv.change,
            Err(VcsError::NotFound(_)) if !self.inner.store.contains(v) => return Ok(None),
            Err(e) => return Err(e),
        };
        if change.is_null() {
            return Ok(None);
        }
        // Walk the history newest first (generation order, like `log_from`).
        let mut heap = BinaryHeap::new();
        let mut seen = HashSet::new();
        if *from != ChangesetId::NULL {
            let cs = self.load_changeset(from)?;
            heap.push((cs.generation, *from));
            seen.insert(*from);
        }
        while let Some((_, id)) = heap.pop() {
            let cs = self.load_changeset(&id)?;
            if cs.change_key() == change {
                return Ok(Some(id));
            }
            for p in &cs.parents {
                if seen.insert(*p) {
                    heap.push((self.load_changeset(p)?.generation, *p));
                }
            }
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A synthetic version DAG: id byte → parents.
    struct Dag(HashMap<ObjectId, (u64, Vec<ObjectId>)>);

    fn id(n: u8) -> ObjectId {
        ObjectId([n; 32])
    }

    impl Dag {
        fn new(edges: &[(u8, &[u8])]) -> Dag {
            let mut m: HashMap<ObjectId, (u64, Vec<ObjectId>)> = HashMap::new();
            for (n, ps) in edges {
                let g = ps.iter().map(|p| m[&id(*p)].0).max().unwrap_or(0) + 1;
                m.insert(id(*n), (g, ps.iter().map(|p| id(*p)).collect()));
            }
            Dag(m)
        }

        fn heads(&self, a: u8, b: u8) -> Vec<u8> {
            let mut load = |x: &ObjectId| Ok(self.0[x].clone());
            common_ancestor_heads(&mut load, id(a), id(b)).unwrap().into_iter().map(|x| x.0[0]).collect()
        }

        fn anc(&self, a: u8, b: u8) -> bool {
            let mut load = |x: &ObjectId| Ok(self.0[x].clone());
            is_ancestor_with(&mut load, id(a), id(b)).unwrap()
        }
    }

    #[test]
    fn linear_and_forked() {
        // 1 - 2 - 3 - 4
        //      \
        //       5 - 6
        let d = Dag::new(&[(1, &[]), (2, &[1]), (3, &[2]), (4, &[3]), (5, &[2]), (6, &[5])]);
        assert_eq!(d.heads(4, 6), vec![2]);
        assert_eq!(d.heads(6, 4), vec![2]);
        assert_eq!(d.heads(4, 2), vec![2], "an ancestor is its own common ancestor");
        assert_eq!(d.heads(3, 3), vec![3]);
        assert!(d.anc(1, 6) && d.anc(2, 4) && d.anc(4, 4));
        assert!(!d.anc(4, 2) && !d.anc(3, 6) && !d.anc(5, 4));
    }

    #[test]
    fn criss_cross_has_two_heads() {
        //   1
        //  / \
        // 2   3
        // |\ /|
        // | X |
        // |/ \|
        // 4   5      4 = merge(2, 3), 5 = merge(3, 2)
        // |   |
        // 6   7
        let d = Dag::new(&[(1, &[]), (2, &[1]), (3, &[1]), (4, &[2, 3]), (5, &[3, 2]), (6, &[4]), (7, &[5])]);
        assert_eq!(d.heads(6, 7), vec![2, 3], "both, best (smallest id at equal generation) first");
        assert_eq!(d.heads(7, 6), vec![2, 3], "symmetric");
        assert!(!d.anc(4, 7) && !d.anc(5, 6) && d.anc(1, 7));
    }

    #[test]
    fn poisoned_ancestors_are_not_heads() {
        // 1 - 2 - 3 ; a = 4 (from 3 and 1), b = 5 (from 3): head is 3 only, not 1.
        let d = Dag::new(&[(1, &[]), (2, &[1]), (3, &[2]), (4, &[3, 1]), (5, &[3])]);
        assert_eq!(d.heads(4, 5), vec![3]);
        // Unequal depths: 10 is reached from b only after a long chain.
        let d = Dag::new(&[(10, &[]), (11, &[10]), (12, &[11]), (13, &[12]), (14, &[13]), (20, &[10]), (21, &[20, 13])]);
        assert_eq!(d.heads(14, 21), vec![13]);
    }

    fn put_version(store: &ObjectStore, fp: ObjectId, parents: &[ObjectId], change: u8) -> ObjectId {
        let g = parents.iter().map(|p| read_version(store, p).unwrap().generation).max().unwrap_or(0) + 1;
        let v = FileVersion { fingerprint: fp, parents: parents.to_vec(), change: id(change), generation: g };
        store.put(ObjectKind::FileVersion, &v.encode()).unwrap()
    }

    fn meta(store: &ObjectStore, v: ObjectId) -> FileMeta {
        let fp = read_version(store, &v).unwrap().fingerprint;
        FileMeta { kind: EntryKind::File, hash: fp, exec: false, version: Some(v) }
    }

    /// Mercurial's `_filecommit` rules for a file both sides of a merge touched.
    #[test]
    fn merge_version_prefers_a_descendant_and_records_both_parents_otherwise() {
        let d = tempfile::tempdir().unwrap();
        let s = ObjectStore::open(d.path()).unwrap();
        let blob = |b: &str| s.put(ObjectKind::Blob, b.as_bytes()).unwrap();
        let (f1, f2, f3, f4) = (blob("1"), blob("2"), blob("3"), blob("4"));
        let v1 = put_version(&s, f1, &[], 1);
        let v2 = put_version(&s, f2, &[v1], 2); // descends from v1
        let v3 = put_version(&s, f3, &[v1], 3); // a sibling of v2
        let mut w = s.writer();
        let mut cx = VersionCtx::new(id(9), [], HashMap::new());
        // Ours is an ancestor of theirs and the result is theirs: reuse theirs.
        assert_eq!(cx.merge_version(&s, &mut w, "f", &meta(&s, v1), &meta(&s, v2), f2).unwrap(), Some(v2));
        assert_eq!(cx.merge_version(&s, &mut w, "f", &meta(&s, v2), &meta(&s, v1), f2).unwrap(), Some(v2));
        assert_eq!(cx.written, 0);
        // ... but different contents: a new version with the descendant as only parent.
        let n = cx.merge_version(&s, &mut w, "f", &meta(&s, v1), &meta(&s, v2), f4).unwrap().unwrap();
        let nv = read_version(&s, &n).unwrap();
        assert_eq!((nv.parents.as_slice(), nv.generation, nv.change), (&[v2][..], 3, id(9)));
        // Unrelated sides (siblings): both parents, ours first, even with equal contents.
        let m = cx.merge_version(&s, &mut w, "f", &meta(&s, v3), &meta(&s, v2), f3).unwrap().unwrap();
        let mv = read_version(&s, &m).unwrap();
        assert_eq!((mv.parents.as_slice(), mv.fingerprint, mv.generation), (&[v3, v2][..], f3, 3));
        // Pre-version sides: their root versions are stored as parents.
        let legacy = |fp| FileMeta { kind: EntryKind::File, hash: fp, exec: false, version: None };
        let r = cx.merge_version(&s, &mut w, "g", &legacy(f1), &legacy(f2), f4).unwrap().unwrap();
        let roots = [FileVersion::root(f1).id(), FileVersion::root(f2).id()];
        assert_eq!(read_version(&s, &r).unwrap().parents, roots);
        drop(w);
        assert!(roots.iter().all(|r| s.contains(r)));
        // The same contents on both pre-version sides: one root, nothing new.
        let mut w = s.writer();
        assert_eq!(cx.merge_version(&s, &mut w, "h", &legacy(f1), &legacy(f1), f1).unwrap(), None);
        let paths: Vec<&str> = cx.assigned.iter().map(|(p, _)| p.as_str()).collect();
        assert_eq!(paths, ["f", "f", "f", "f", "g", "h"]);
    }

    #[test]
    fn unrelated_histories_have_none() {
        let d = Dag::new(&[(1, &[]), (2, &[1]), (3, &[]), (4, &[3])]);
        assert!(d.heads(2, 4).is_empty());
        assert!(!d.anc(1, 4));
    }
}
