//! Parallel mark over the Merkle DAG (plan §2.1, Phase 1).
//!
//! A level-synchronous frontier: every object of the current level is read
//! and decoded in parallel (rayon), its children are test-and-set in
//! [`MarkBits`], and the newly marked ones form the next level. Blobs are
//! leaves and are never read during a GC mark (their kind comes from the record
//! flags); `fsck` reads and re-hashes every reachable object, blobs included.
//!
//! Edges (`super::edges::decode_children`): changeset → parents and tree;
//! tree → subtrees, file fingerprints (blobs) and file versions; file
//! version → fingerprint and parent versions.
//!
//! M5: the children of a tree, changeset or file version in a segment with an edge sidecar
//! ([`super::edges`]) come from the sidecar (no read, no decompression, no
//! decoding); only objects without a sidecar row are decoded. The mark can
//! also be **seeded** with the previous cycle's durable-root closure
//! ([`super::incremental`]); it then only traces what is new.

use super::edges::EdgeIndex;
use super::snapshot::{BitSet, ObjIdx, Snapshot};
use crate::id::{IdBuildHasher, ObjectId, ObjectKind};
use crate::object::{Changeset, EntryKind, FileVersion, Tree};
use crate::store::ObjectStore;
use mlc_protocol::ChangesetId;
use parking_lot::Mutex;
use rayon::prelude::*;
use serde::Deserialize;
use serde::de::IgnoredAny;
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

/// Frontiers smaller than this are processed on the calling thread (deep,
/// narrow histories would otherwise pay a rayon fork/join per level).
const PAR_MIN: usize = 64;

/// One mark bit per snapshot object; `set` is an atomic test-and-set.
pub(crate) struct MarkBits(Box<[AtomicU64]>);

impl MarkBits {
    pub(crate) fn new(n: usize) -> Self {
        MarkBits((0..n.div_ceil(64)).map(|_| AtomicU64::new(0)).collect())
    }

    /// Set bit `i`; true if this call set it (it was clear before).
    #[inline]
    pub(crate) fn set(&self, i: ObjIdx) -> bool {
        let (w, m) = (&self.0[i as usize / 64], 1u64 << (i % 64));
        // Plain load first: most edges in a shared DAG hit already-marked objects.
        w.load(Ordering::Relaxed) & m == 0 && w.fetch_or(m, Ordering::Relaxed) & m == 0
    }

    #[inline]
    pub(crate) fn get(&self, i: ObjIdx) -> bool {
        self.0[i as usize / 64].load(Ordering::Relaxed) & (1u64 << (i % 64)) != 0
    }

    pub(crate) fn count(&self) -> u64 {
        self.0.iter().map(|w| w.load(Ordering::Relaxed).count_ones() as u64).sum()
    }

    /// Bits from whole words (`words[k]` holds bits `64k..64k+63`).
    pub(crate) fn from_words(words: Vec<u64>) -> Self {
        MarkBits(words.into_iter().map(AtomicU64::new).collect())
    }

    /// A plain copy of the current bits.
    pub(crate) fn to_bitset(&self, n: usize) -> BitSet {
        let mut b = BitSet::new(n);
        for (i, w) in self.0.iter().enumerate() {
            b.set_word(i, w.load(Ordering::Relaxed));
        }
        b
    }
}

/// A root: an id plus the kind its referrer expects (`None` = any).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Root {
    pub(crate) id: ObjectId,
    pub(crate) kind: Option<ObjectKind>,
}

/// What a mark found.
pub(crate) struct MarkOutcome {
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) bits: MarkBits,
    /// Distinct snapshot objects reached (= set bits).
    pub(crate) marked: u64,
    /// Distinct reachable objects written after the snapshot (traced through,
    /// never condemnable by this cycle).
    pub(crate) new_objects: u64,
    /// Distinct referenced ids that are in neither the snapshot nor the live
    /// store (sorted).
    pub(crate) missing: Vec<ObjectId>,
    /// Reachable objects that could not be read, decoded or (fsck) verified,
    /// or that reference a child of the wrong kind; sorted by id.
    pub(crate) problems: Vec<(ObjectId, String)>,
    /// fsck only: objects whose content re-hashed to their id.
    pub(crate) verified: u64,
    /// Number of frontier levels processed.
    pub(crate) levels: u32,
    /// Trees and changesets read and decoded.
    pub(crate) decoded: u64,
    /// Trees and changesets whose children came from an edge sidecar.
    pub(crate) via_edges: u64,
}

/// An object reached for the first time, waiting to be read.
#[derive(Clone, Copy)]
enum Node {
    /// In the snapshot (its mark bit is set).
    Old(ObjIdx),
    /// Written after the snapshot: `(id, expected kind, referrer)`.
    New(ObjectId, Option<ObjectKind>, Option<ObjectId>),
}

struct Ctx<'a> {
    store: &'a ObjectStore,
    snap: &'a Snapshot,
    bits: MarkBits,
    verify: bool,
    /// Edge sidecars (never used by fsck, which must read everything).
    edges: Option<&'a EdgeIndex>,
    decoded: AtomicU64,
    via_edges: AtomicU64,
    /// A snapshot object referenced an id outside the snapshot (missing, or
    /// written after it). The mark is then not closed within the snapshot and
    /// must not seed a later one (see `incremental`).
    outside_from_old: AtomicBool,
    /// Visited set for objects outside the snapshot (rare: concurrent writes).
    new_seen: Mutex<HashSet<ObjectId>>,
    missing: Mutex<HashSet<ObjectId>>,
    problems: Mutex<Vec<(ObjectId, String)>>,
    verified: AtomicU64,
}

/// Mark everything reachable from `roots`. With `verify`, every reachable
/// object is read and its BLAKE3 hash checked (fsck); otherwise blobs are not
/// read at all. Never fails: unreadable objects are reported in `problems` and
/// their (unknown) children are simply not traced — callers that delete must
/// treat a non-empty `problems` as "unsure, keep everything".
///
/// Roots may be collected after `snap` was taken: references to objects that
/// were written after the snapshot are looked up in the live store and traced
/// through (so their children in the snapshot get marked), not counted missing.
pub(crate) fn mark(store: &ObjectStore, snap: &Snapshot, roots: &[Root], verify: bool) -> MarkOutcome {
    let mut m = Marker::new(store, snap, verify, None);
    m.run(roots);
    m.finish()
}

/// A mark that can be resumed with more roots (the GC finalize step marks
/// the barrier log to a fixpoint on top of the concurrent mark).
pub(crate) struct Marker<'a> {
    ctx: Ctx<'a>,
    levels: u32,
}

impl<'a> Marker<'a> {
    /// `edges`: sidecars to take children from (ignored with `verify`).
    pub(crate) fn new(store: &'a ObjectStore, snap: &'a Snapshot, verify: bool, edges: Option<&'a EdgeIndex>) -> Self {
        let ctx = Ctx {
            store,
            snap,
            bits: MarkBits::new(snap.len()),
            verify,
            edges: edges.filter(|_| !verify),
            decoded: AtomicU64::new(0),
            via_edges: AtomicU64::new(0),
            outside_from_old: AtomicBool::new(false),
            new_seen: Mutex::new(HashSet::new()),
            missing: Mutex::new(HashSet::new()),
            problems: Mutex::new(Vec::new()),
            verified: AtomicU64::new(0),
        };
        Marker { ctx, levels: 0 }
    }

    /// Mark everything reachable from `roots` (already-marked parts are
    /// skipped, so resuming costs only what is new).
    pub(crate) fn run(&mut self, roots: &[Root]) {
        let ctx = &self.ctx;
        let frontier: Vec<Node> = if roots.len() < PAR_MIN * 16 {
            let mut f = Vec::new();
            for r in roots {
                ctx.edge(None, false, r.id, r.kind, &mut f);
            }
            f
        } else {
            // A large barrier log: the lookups alone are worth spreading.
            roots
                .par_iter()
                .fold(Vec::new, |mut f, r| {
                    ctx.edge(None, false, r.id, r.kind, &mut f);
                    f
                })
                .reduce(Vec::new, concat)
        };
        self.run_frontier(frontier);
    }

    /// Trace every snapshot object this cycle keeps regardless of
    /// reachability (young or in an unsealed segment, R7): whatever a kept
    /// object references is kept too, so no surviving object can point at a
    /// condemned one, even if the root that protected it went away meanwhile.
    pub(crate) fn run_kept(&mut self) {
        let ctx = &self.ctx;
        let frontier: Vec<Node> = (0..ctx.snap.len() as ObjIdx)
            .filter(|&i| !ctx.snap.condemnable(i) && ctx.bits.set(i))
            .map(Node::Old)
            .collect();
        self.run_frontier(frontier);
    }

    fn run_frontier(&mut self, mut frontier: Vec<Node>) {
        let ctx = &self.ctx;
        while !frontier.is_empty() {
            self.levels += 1;
            frontier = if frontier.len() < PAR_MIN {
                let mut next = Vec::new();
                for &n in &frontier {
                    ctx.visit(n, &mut next);
                }
                next
            } else {
                frontier
                    .par_iter()
                    .fold(Vec::new, |mut next, &n| {
                        ctx.visit(n, &mut next);
                        next
                    })
                    .reduce(Vec::new, concat)
            };
        }
    }

    /// Start from `bits` instead of nothing (incremental mark). The seeded
    /// set must be closed under children (see `incremental`): tracing stops
    /// at marked objects. Only before the first `run`.
    pub(crate) fn seed_with(&mut self, bits: MarkBits) {
        debug_assert_eq!(self.levels, 0);
        debug_assert_eq!(self.ctx.bits.count(), 0);
        self.ctx.bits = bits;
    }

    /// The mark bits so far (seeding, durable-closure capture).
    pub(crate) fn bits(&self) -> &MarkBits {
        &self.ctx.bits
    }

    /// Everything marked so far is closed **within the snapshot**: no
    /// reached object was unreadable and none referenced an id outside the
    /// snapshot. Only such a mark may seed a later cycle.
    pub(crate) fn closed_in_snapshot(&self) -> bool {
        !self.ctx.outside_from_old.load(Ordering::Relaxed) && self.ctx.problems.lock().is_empty()
    }

    /// How many reached objects could not be traced so far, and the one with
    /// the smallest id (cheap: the finalize checks it under the gate).
    pub(crate) fn problems(&self) -> (usize, Option<(ObjectId, String)>) {
        let p = self.ctx.problems.lock();
        (p.len(), p.iter().min_by_key(|p| p.0).cloned())
    }

    /// Are all `targets` reachable from `starts` along changeset → parent
    /// links? (The incremental-mark precondition when roots went away; it
    /// decides completeness only, never safety.) Uses sidecars where it can;
    /// an unreadable changeset ends the walk with `false`. Does not touch the
    /// mark bits.
    pub(crate) fn cs_ancestors_cover(&self, starts: &[ObjectId], targets: &HashSet<ObjectId, IdBuildHasher>) -> bool {
        let ctx = &self.ctx;
        if targets.is_empty() {
            return true;
        }
        let seen = MarkBits::new(ctx.snap.len());
        let new_seen: Mutex<HashSet<ObjectId>> = Mutex::new(HashSet::new());
        let found = AtomicUsize::new(0);
        let failed = AtomicBool::new(false);
        let reach = |id: ObjectId, out: &mut Vec<Node>| {
            if id.is_null() {
                return;
            }
            let node = match ctx.snap.lookup(&id) {
                Some(j) if ctx.snap.kind(j) == Some(ObjectKind::Changeset) => seen.set(j).then_some(Node::Old(j)),
                Some(_) => None,
                None => (ctx.store.contains(&id) && new_seen.lock().insert(id))
                    .then_some(Node::New(id, Some(ObjectKind::Changeset), None)),
            };
            if let Some(n) = node {
                if targets.contains(&id) {
                    found.fetch_add(1, Ordering::Relaxed);
                }
                out.push(n);
            }
        };
        let mut frontier = Vec::new();
        for &s in starts {
            reach(s, &mut frontier);
        }
        while !frontier.is_empty() && found.load(Ordering::Relaxed) < targets.len() && !failed.load(Ordering::Relaxed) {
            let step = |mut next: Vec<Node>, n: &Node| {
                match ctx.parents(*n) {
                    Ok(ps) => ps.into_iter().for_each(|p| reach(p, &mut next)),
                    Err(_) => failed.store(true, Ordering::Relaxed),
                }
                next
            };
            frontier = if frontier.len() < PAR_MIN {
                frontier.iter().fold(Vec::new(), step)
            } else {
                frontier.par_iter().fold(Vec::new, step).reduce(Vec::new, concat)
            };
        }
        found.load(Ordering::Relaxed) == targets.len()
    }

    pub(crate) fn finish(self) -> MarkOutcome {
        let ctx = self.ctx;
        let new_objects = ctx.new_seen.into_inner().len() as u64;
        let mut missing: Vec<ObjectId> = ctx.missing.into_inner().into_iter().collect();
        missing.sort_unstable();
        let mut problems = ctx.problems.into_inner();
        problems.sort_by_key(|p| p.0);
        let verified = ctx.verified.into_inner();
        let bits = ctx.bits;
        MarkOutcome {
            marked: bits.count(),
            bits,
            new_objects,
            missing,
            problems,
            verified,
            levels: self.levels,
            decoded: ctx.decoded.into_inner(),
            via_edges: ctx.via_edges.into_inner(),
        }
    }
}

fn concat<T>(mut a: Vec<T>, mut b: Vec<T>) -> Vec<T> {
    if a.len() < b.len() {
        std::mem::swap(&mut a, &mut b);
    }
    a.append(&mut b);
    a
}

impl Ctx<'_> {
    /// Follow the edge `from -> id` (`from_old`: the referrer is a snapshot
    /// object); push the child onto `next` if this call reached it first.
    #[inline]
    fn edge(&self, from: Option<ObjectId>, from_old: bool, id: ObjectId, expect: Option<ObjectKind>, next: &mut Vec<Node>) {
        if id.is_null() {
            return; // the empty tree / no changeset: never stored
        }
        let Some(j) = self.snap.lookup(&id) else {
            if from_old {
                self.outside_from_old.store(true, Ordering::Relaxed);
            }
            if self.store.contains(&id) {
                if self.new_seen.lock().insert(id) {
                    next.push(Node::New(id, expect, from));
                }
            } else {
                self.missing.lock().insert(id);
            }
            return;
        };
        if self.verify
            && let (Some(want), Some(from)) = (expect, from)
            && let Some(got) = self.snap.kind(j)
            && got != want
        {
            self.kind_mismatch(from, id, want, got);
        }
        if self.bits.set(j) {
            next.push(Node::Old(j));
        }
    }

    fn problem(&self, id: ObjectId, why: String) {
        self.problems.lock().push((id, why));
    }

    fn kind_mismatch(&self, from: ObjectId, id: ObjectId, want: ObjectKind, got: ObjectKind) {
        self.problem(from, format!("references {id} as a {want:?}, but it is a {got:?}"));
    }

    /// The changeset parents of a reached node (sidecar or decode); no
    /// parents if it is not a changeset.
    fn parents(&self, n: Node) -> Result<Vec<ObjectId>, String> {
        if let Node::Old(i) = n
            && let Some((f, r)) = self.edges.and_then(|e| e.lookup(self.snap, i))
        {
            return Ok(f.children(r).filter(|c| c.1 == ObjectKind::Changeset).map(|c| c.0).collect());
        }
        let id = match n {
            Node::Old(i) => *self.snap.id(i),
            Node::New(id, ..) => id,
        };
        match self.store.get(&id) {
            Ok((ObjectKind::Changeset, body)) => {
                Ok(decode_changeset_children(&body)?.0.into_iter().map(ObjectId::from).collect())
            }
            Ok(_) => Ok(vec![]),
            Err(e) => Err(e.to_string()),
        }
    }

    /// Read a reached object and push its newly reached children onto `next`.
    fn visit(&self, n: Node, next: &mut Vec<Node>) {
        // M5: children from the segment's edge sidecar, without reading the object.
        if let Node::Old(i) = n
            && let Some(edges) = self.edges
            && matches!(self.snap.kind(i), Some(ObjectKind::Tree | ObjectKind::Changeset | ObjectKind::FileVersion))
            && let Some((f, r)) = edges.lookup(self.snap, i)
        {
            self.via_edges.fetch_add(1, Ordering::Relaxed);
            let me = Some(*self.snap.id(i));
            for (c, k) in f.children(r) {
                self.edge(me, true, c, Some(k), next);
            }
            return;
        }
        let from_old = matches!(n, Node::Old(_));
        let (id, kind) = match n {
            Node::Old(i) => {
                let id = *self.snap.id(i);
                match self.snap.kind(i) {
                    Some(k) => (id, Some(k)),
                    None => return self.problem(id, "record has an invalid kind".into()),
                }
            }
            // A new blob (per its referrer) is a leaf too: skip the read.
            Node::New(_, Some(ObjectKind::Blob), _) if !self.verify => return,
            Node::New(id, _, _) => (id, None),
        };
        if kind == Some(ObjectKind::Blob) && !self.verify {
            return;
        }
        let (kind, body) = match (self.store.get(&id), kind) {
            (Ok((k, body)), None) => (k, body),
            (Ok((k, body)), Some(want)) if k == want => (k, body),
            (Ok((k, _)), Some(want)) => {
                return self.problem(id, format!("kind changed from {want:?} to {k:?} since the snapshot"));
            }
            (Err(e), _) => return self.problem(id, format!("unreadable: {e}")),
        };
        if let Node::New(_, Some(want), Some(from)) = n
            && self.verify
            && want != kind
        {
            self.kind_mismatch(from, id, want, kind);
        }
        if self.verify {
            if ObjectId::compute(kind, &body) != id {
                // Children of corrupt data are not trustworthy.
                return self.problem(id, "content does not match its hash".into());
            }
            self.verified.fetch_add(1, Ordering::Relaxed);
        }
        if kind != ObjectKind::Blob {
            self.decoded.fetch_add(1, Ordering::Relaxed);
        }
        let me = Some(id);
        match super::edges::decode_children(kind, &body) {
            Ok(children) => {
                for (c, k) in children {
                    self.edge(me, from_old, c, Some(k), next);
                }
            }
            Err(e) => return self.problem(id, e),
        }
        if self.verify && kind == ObjectKind::Tree {
            self.check_versions(id, &body);
        }
    }

    /// fsck: every versioned file entry of a tree names a version of the very
    /// contents the entry holds. (A missing version is reported as missing by
    /// the edge itself.)
    fn check_versions(&self, id: ObjectId, body: &[u8]) {
        let Ok(t) = Tree::decode(body) else { return };
        for e in t.entries.iter().filter(|e| e.kind != EntryKind::Dir) {
            let Some(v) = e.version else { continue };
            let Ok(bytes) = self.store.get_kind(&v, ObjectKind::FileVersion) else { continue };
            match FileVersion::decode(&bytes) {
                Ok(fv) if fv.fingerprint == e.hash => {}
                Ok(fv) => self.problem(
                    id,
                    format!("entry {:?} holds {} but its version {v} is of {}", e.name, e.hash, fv.fingerprint),
                ),
                Err(err) => self.problem(v, err.to_string()),
            }
        }
    }
}

// ───────────── lean decoders: child ids only, no name/message allocation ─────────────
//
// Field names and counts mirror `object::{Tree, TreeEntry, Changeset}` exactly
// (rmp encodes structs as arrays); anything they cannot parse falls back to
// the full decoders, so a format change costs speed, never correctness.

#[derive(Deserialize)]
struct LeanTree {
    entries: Vec<LeanEntry>,
}

#[derive(Deserialize)]
struct LeanEntry {
    #[allow(dead_code)]
    name: IgnoredAny,
    kind: EntryKind,
    hash: ObjectId,
    #[allow(dead_code)]
    exec: IgnoredAny,
    #[serde(default)]
    version: Option<ObjectId>,
}

#[derive(Deserialize)]
#[allow(dead_code)]
struct LeanChangeset {
    parents: Vec<ChangesetId>,
    tree: ObjectId,
    author: IgnoredAny,
    branch: IgnoredAny,
    message: IgnoredAny,
    time_ms: IgnoredAny,
    generation: IgnoredAny,
    files_changed: IgnoredAny,
    conflicts: IgnoredAny,
}

/// The children of a tree with the kind each must have: subtrees, and for
/// every file or symlink its fingerprint (blob) and, if it has one, its version.
pub(crate) fn decode_tree_children(body: &[u8]) -> Result<Vec<(ObjectId, ObjectKind)>, String> {
    let entries: Vec<(ObjectId, EntryKind, Option<ObjectId>)> = match rmp_serde::from_slice::<LeanTree>(body) {
        Ok(t) => t.entries.into_iter().map(|e| (e.hash, e.kind, e.version)).collect(),
        Err(_) => Tree::decode(body)
            .map_err(|e| e.to_string())?
            .entries
            .into_iter()
            .map(|e| (e.hash, e.kind, e.version))
            .collect(),
    };
    let mut out = Vec::with_capacity(entries.len());
    for (hash, kind, version) in entries {
        if kind == EntryKind::Dir {
            out.push((hash, ObjectKind::Tree));
        } else {
            out.push((hash, ObjectKind::Blob));
            if let Some(v) = version {
                out.push((v, ObjectKind::FileVersion));
            }
        }
    }
    Ok(out)
}

/// The children of a file version: its fingerprint (blob), then its parents.
pub(crate) fn decode_version_children(body: &[u8]) -> Result<Vec<(ObjectId, ObjectKind)>, String> {
    let v = FileVersion::decode(body).map_err(|e| e.to_string())?;
    Ok(std::iter::once((v.fingerprint, ObjectKind::Blob))
        .chain(v.parents.into_iter().map(|p| (p, ObjectKind::FileVersion)))
        .collect())
}

pub(crate) fn decode_changeset_children(body: &[u8]) -> Result<(Vec<ChangesetId>, ObjectId), String> {
    if let Ok(c) = rmp_serde::from_slice::<LeanChangeset>(body) {
        return Ok((c.parents, c.tree));
    }
    Changeset::decode(body).map(|c| (c.parents, c.tree)).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::object::TreeEntry;

    fn blob(s: &ObjectStore, b: &str) -> ObjectId {
        s.put(ObjectKind::Blob, b.as_bytes()).unwrap()
    }

    fn tree(s: &ObjectStore, entries: &[(&str, EntryKind, ObjectId)]) -> ObjectId {
        let mut entries: Vec<TreeEntry> = entries
            .iter()
            .map(|(n, k, h)| TreeEntry { name: n.to_string(), kind: *k, hash: *h, exec: false, version: None })
            .collect();
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        s.put(ObjectKind::Tree, &Tree { entries }.encode()).unwrap()
    }

    fn cs(s: &ObjectStore, parents: &[ObjectId], tree: ObjectId, msg: &str) -> ObjectId {
        let c = Changeset {
            parents: parents.iter().map(|p| ChangesetId::from(*p)).collect(),
            tree,
            author: "human".into(),
            branch: "main".into(),
            message: msg.into(),
            time_ms: 1,
            generation: 1,
            files_changed: 0,
            conflicts: vec!["c".into()],
        };
        s.put(ObjectKind::Changeset, &c.encode()).unwrap()
    }

    fn root(id: ObjectId) -> Root {
        Root { id, kind: None }
    }

    fn marked(snap: &Snapshot, out: &MarkOutcome, id: &ObjectId) -> bool {
        out.bits.get(snap.lookup(id).unwrap())
    }

    #[test]
    fn mark_bits_test_and_set() {
        let b = MarkBits::new(200);
        assert!(b.set(3));
        assert!(!b.set(3));
        assert!(b.set(199));
        assert!(b.get(3) && b.get(199) && !b.get(4));
        assert_eq!(b.count(), 2);
        // concurrent: exactly one winner per bit
        let b = MarkBits::new(10_000);
        let wins: u64 = (0..8u32)
            .into_par_iter()
            .map(|_| (0..10_000u32).filter(|&i| b.set(i)).count() as u64)
            .sum();
        assert_eq!(wins, 10_000);
        assert_eq!(b.count(), 10_000);
    }

    #[test]
    fn lean_decoders_match_full() {
        let t = Tree {
            entries: vec![
                TreeEntry { name: "a".into(), kind: EntryKind::File, hash: ObjectId([1; 32]), exec: true, version: None },
                TreeEntry { name: "d".into(), kind: EntryKind::Dir, hash: ObjectId([2; 32]), exec: false, version: None },
                TreeEntry {
                    name: "l".into(),
                    kind: EntryKind::Symlink,
                    hash: ObjectId([3; 32]),
                    exec: false,
                    version: Some(ObjectId([7; 32])),
                },
            ],
        };
        let b = t.encode();
        assert!(rmp_serde::from_slice::<LeanTree>(&b).is_ok(), "lean tree decoder out of sync");
        assert_eq!(
            decode_tree_children(&b).unwrap(),
            vec![
                (ObjectId([1; 32]), ObjectKind::Blob),
                (ObjectId([2; 32]), ObjectKind::Tree),
                (ObjectId([3; 32]), ObjectKind::Blob),
                (ObjectId([7; 32]), ObjectKind::FileVersion),
            ]
        );
        let v = FileVersion {
            fingerprint: ObjectId([8; 32]),
            parents: vec![ObjectId([9; 32]), ObjectId([10; 32])],
            change: ObjectId([11; 32]),
            generation: 3,
        };
        assert_eq!(
            decode_version_children(&v.encode()).unwrap(),
            vec![
                (ObjectId([8; 32]), ObjectKind::Blob),
                (ObjectId([9; 32]), ObjectKind::FileVersion),
                (ObjectId([10; 32]), ObjectKind::FileVersion),
            ],
            "the change key is not an edge"
        );
        let c = Changeset {
            parents: vec![ChangesetId([4; 32]), ChangesetId([5; 32])],
            tree: ObjectId([6; 32]),
            author: "agent:x".into(),
            branch: "b".into(),
            message: "m".into(),
            time_ms: 9,
            generation: 3,
            files_changed: 2,
            conflicts: vec!["x".into()],
        };
        let b = c.encode();
        assert!(rmp_serde::from_slice::<LeanChangeset>(&b).is_ok(), "lean changeset decoder out of sync");
        assert_eq!(decode_changeset_children(&b).unwrap(), (c.parents.clone(), c.tree));
        assert!(decode_tree_children(b"\xc1garbage").is_err());
    }

    #[test]
    fn diamond_and_shared_subtrees() {
        let d = tempfile::tempdir().unwrap();
        let s = ObjectStore::open(d.path()).unwrap();
        let shared = blob(&s, "shared");
        let sub = tree(&s, &[("s", EntryKind::File, shared)]);
        let t1 = tree(&s, &[("sub", EntryKind::Dir, sub), ("x", EntryKind::File, blob(&s, "1"))]);
        let t2 = tree(&s, &[("sub", EntryKind::Dir, sub), ("y", EntryKind::File, blob(&s, "2"))]);
        let t3 = tree(&s, &[("other", EntryKind::Dir, sub), ("z", EntryKind::File, blob(&s, "3"))]);
        let base = cs(&s, &[], t1, "base");
        let left = cs(&s, &[base], t2, "left");
        let right = cs(&s, &[base], t3, "right");
        let merge = cs(&s, &[left, right], t1, "merge");
        let orphan_blob = blob(&s, "orphan");
        let orphan_tree = tree(&s, &[("o", EntryKind::File, orphan_blob)]);
        let snap = Snapshot::build(&s);
        let out = mark(&s, &snap, &[root(merge)], false);
        assert!(out.problems.is_empty() && out.missing.is_empty(), "{:?}", out.problems);
        assert_eq!(out.marked as usize, snap.len() - 2);
        for id in [shared, sub, t1, t2, t3, base, left, right, merge] {
            assert!(marked(&snap, &out, &id));
        }
        assert!(!marked(&snap, &out, &orphan_blob));
        assert!(!marked(&snap, &out, &orphan_tree));
        // fsck mode reads (and verifies) blobs too
        let out = mark(&s, &snap, &[root(merge)], true);
        assert_eq!(out.verified, out.marked);
        assert!(out.problems.is_empty());
        // duplicated roots are harmless
        let out2 = mark(&s, &snap, &[root(merge), root(left), root(merge)], false);
        assert_eq!(out2.marked, out.marked);
    }

    #[test]
    fn deep_chain_and_wide_frontier() {
        let d = tempfile::tempdir().unwrap();
        let s = ObjectStore::open(d.path()).unwrap();
        // 300 wide tree (parallel path), 2000-long chain (serial path)
        let files: Vec<(String, ObjectId)> = (0..300).map(|i| (format!("f{i:03}"), blob(&s, &format!("w{i}")))).collect();
        let fe: Vec<(&str, EntryKind, ObjectId)> = files.iter().map(|(n, h)| (n.as_str(), EntryKind::File, *h)).collect();
        let wide = tree(&s, &fe);
        let mut head = cs(&s, &[], wide, "c0");
        for i in 1..2000 {
            let t = tree(&s, &[("n", EntryKind::File, blob(&s, &format!("chain {i}"))), ("w", EntryKind::Dir, wide)]);
            head = cs(&s, &[head], t, &format!("c{i}"));
        }
        let snap = Snapshot::build(&s);
        let out = mark(&s, &snap, &[root(head)], false);
        assert!(out.problems.is_empty() && out.missing.is_empty());
        assert_eq!(out.marked as usize, snap.len());
        assert!(out.levels >= 2000);
    }

    #[test]
    fn missing_children_are_counted_not_fatal() {
        let d = tempfile::tempdir().unwrap();
        let s = ObjectStore::open(d.path()).unwrap();
        let ghost = ObjectId::compute(ObjectKind::Blob, b"never stored");
        let t = tree(&s, &[("g", EntryKind::File, ghost), ("h", EntryKind::File, ghost), ("e", EntryKind::Dir, ObjectId::NULL)]);
        let c = cs(&s, &[ObjectId([9; 32])], t, "dangling parent");
        let snap = Snapshot::build(&s);
        let out = mark(&s, &snap, &[root(c), root(ObjectId([8; 32])), root(ObjectId::NULL)], true);
        assert_eq!(out.marked, 2);
        let mut want = vec![ObjectId([8; 32]), ObjectId([9; 32]), ghost];
        want.sort();
        assert_eq!(out.missing, want);
        assert!(out.problems.is_empty());
    }

    #[test]
    fn objects_written_after_the_snapshot_are_traced_through() {
        let d = tempfile::tempdir().unwrap();
        let s = ObjectStore::open(d.path()).unwrap();
        let old_blob = blob(&s, "old, in the snapshot");
        let orphan = blob(&s, "old orphan");
        let snap = Snapshot::build(&s);
        // A writer finishes after the snapshot: new tree + changeset over an old blob.
        let new_blob = blob(&s, "new");
        let t = tree(&s, &[("o", EntryKind::File, old_blob), ("n", EntryKind::File, new_blob)]);
        let c = cs(&s, &[], t, "late");
        for verify in [false, true] {
            let out = mark(&s, &snap, &[root(c)], verify);
            assert!(out.missing.is_empty() && out.problems.is_empty(), "{:?}", out.problems);
            assert_eq!(out.marked, 1);
            assert!(marked(&snap, &out, &old_blob) && !marked(&snap, &out, &orphan));
            assert_eq!(out.new_objects, 3, "verify={verify}");
        }
    }

    #[test]
    fn kind_mismatch_is_reported_by_fsck() {
        let d = tempfile::tempdir().unwrap();
        let s = ObjectStore::open(d.path()).unwrap();
        let b = blob(&s, "i am a blob");
        let c = cs(&s, &[], b, "tree field points at a blob");
        let snap = Snapshot::build(&s);
        let out = mark(&s, &snap, &[root(c)], false);
        assert!(out.problems.is_empty());
        assert_eq!(out.marked, 2, "gc mark keeps it regardless");
        let out = mark(&s, &snap, &[root(c)], true);
        assert_eq!(out.problems.len(), 1);
        assert_eq!(out.problems[0].0, c);
    }
}
