//! Persisted edge sidecars (M5, plan §4): a commit-graph analogue for the
//! object store.
//!
//! For every sealed segment the sweep writes `objects/edges/<segment>.edges`:
//! the children (full [`ObjectId`]s, never cycle-local `ObjIdx`es) of every
//! tree and changeset record in the segment, in CSR form. A later mark looks
//! the children of an object in such a segment up in the sidecar instead of
//! reading, decompressing and decoding the record, so each cycle decodes only
//! segments that have no (valid) sidecar yet: the young ones.
//!
//! Why `objects/edges/` and not `objects/<segment>.edges`: the store indexes
//! every regular file in `objects/` whose name starts with `seg-`, so a
//! sibling file would be scanned as a segment (by this and by older builds).
//!
//! Format v2 (little endian; v2 = v1 plus file-version rows and edges, `MLCEDG01` files are rebuilt):
//!
//! ```text
//! magic "MLCEDG02" | rows u32 | edges u32 | covered u64 | name_len u16 | name
//! offs     rows × u64       payload offset of each parent record, strictly ascending
//! ids      rows × [u8; 32]  each parent's id
//! starts   (rows + 1) × u32 CSR: the children of row r are starts[r]..starts[r + 1]
//! children edges × [u8; 32]
//! kinds    edges × u8       the kind the parent expects (ObjectKind as u8)
//! blake3   [u8; 32]         of everything before it
//! ```
//!
//! Soundness: a mark that trusts a sidecar row it should not would leave a
//! child unmarked, and the sweep would delete a live object. So:
//!
//! * a row is **content-addressed**: it is used only for the object whose id
//!   it names (looked up by payload offset, then the id is compared), and an
//!   object's children are a pure function of its id. A stale, renamed or
//!   mismatched sidecar can therefore never attach the wrong children;
//! * rows are derived only from records whose content re-hashed to their id;
//! * the whole file is checksummed (bitrot) and structurally validated before
//!   use; anything wrong and the sidecar is ignored: the mark decodes the
//!   segment instead (slower, never wrong). A record with no row is decoded
//!   too.
//!
//! The trade-off, as with git's commit-graph: a mark that uses a sidecar does
//! not read the record, so it no longer notices a segment whose bytes rotted
//! after the sidecar was written. `fsck` never uses sidecars.
//!
//! Lifecycle: built (from the snapshot, in parallel) at the start of a sweep
//! for every sealed segment without one; written for every repack output
//! from the sources' rows; removed when its segment is retired; orphans and
//! stale tmp files are removed by the next sweep. Sidecars are a cache: they
//! are never fsynced (a torn one fails validation) and a dry run never
//! writes one.

use super::mark::{decode_changeset_children, decode_tree_children, decode_version_children};
use super::snapshot::{ObjIdx, Snapshot};
use crate::error::{Result, VcsError};
use crate::id::{ObjectId, ObjectKind};
use crate::store::{ObjectStore, decode_payload};
use memmap2::Mmap;
use rayon::prelude::*;
use std::collections::HashSet;
use std::fs::File;
use std::path::{Path, PathBuf};

const MAGIC: &[u8; 8] = b"MLCEDG02";
/// Format v1 (before file versions): its rows may come from a build that
/// did not know the version edges of a tree, so it is never trusted: it fails
/// validation like a damaged file and the next sweep rebuilds it.
const MAGIC_V1: &[u8; 8] = b"MLCEDG01";
/// Sidecar directory inside `objects/`.
pub(crate) const EDGES_DIR: &str = "edges";
const SUFFIX: &str = ".edges";
const FIXED: usize = 8 + 4 + 4 + 8 + 2;
const SUM: usize = 32;
/// Files at least this big are checksummed with rayon.
const PAR_HASH_MIN: usize = 1 << 20;

pub(crate) fn dir(objects: &Path) -> PathBuf {
    objects.join(EDGES_DIR)
}

pub(crate) fn path(objects: &Path, segment: &str) -> PathBuf {
    dir(objects).join(format!("{segment}{SUFFIX}"))
}

/// Children of a decoded object body, with the kind each is expected to
/// have. The one definition of the object graph's edges: mark, fsck, the
/// sidecars and cruft recovery all use it.
pub(crate) fn decode_children(kind: ObjectKind, body: &[u8]) -> std::result::Result<Vec<(ObjectId, ObjectKind)>, String> {
    Ok(match kind {
        ObjectKind::Blob => vec![],
        ObjectKind::Tree => decode_tree_children(body)?,
        ObjectKind::FileVersion => decode_version_children(body)?,
        ObjectKind::Changeset => {
            let (parents, tree) = decode_changeset_children(body)?;
            let mut v: Vec<(ObjectId, ObjectKind)> =
                parents.into_iter().map(|p| (ObjectId::from(p), ObjectKind::Changeset)).collect();
            v.push((tree, ObjectKind::Tree));
            v
        }
    })
}

// ───────────────────────────── reading ─────────────────────────────

/// A validated sidecar (memory-mapped).
pub(crate) struct EdgeFile {
    map: Mmap,
    rows: usize,
    edges: usize,
    offs_at: usize,
    ids_at: usize,
    starts_at: usize,
    children_at: usize,
    kinds_at: usize,
}

#[inline]
fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
}

#[inline]
fn u64_at(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().unwrap())
}

impl EdgeFile {
    /// Map and validate `path` as the sidecar of `segment` (whose file is
    /// `segment_len` bytes long). `None` (with a debug log) if absent or
    /// invalid in any way.
    pub(crate) fn load(path: &Path, segment: &str, segment_len: u64) -> Option<EdgeFile> {
        let f = match File::open(path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
            Err(e) => {
                tracing::warn!("gc: cannot open {}: {e}", path.display());
                return None;
            }
        };
        // SAFETY: sidecars are written once (tmp + rename) and never modified.
        let map = unsafe { Mmap::map(&f) }.ok()?;
        if map.len() >= 8 && &map[..8] == MAGIC_V1 {
            tracing::debug!("gc: edge sidecar {} predates file versions; rebuilt", path.display());
            return None;
        }
        match Self::validate(map, segment, segment_len) {
            Ok(e) => Some(e),
            Err(why) => {
                tracing::warn!("gc: ignoring edge sidecar {}: {why}", path.display());
                None
            }
        }
    }

    fn validate(map: Mmap, segment: &str, segment_len: u64) -> std::result::Result<EdgeFile, String> {
        let b: &[u8] = &map;
        if b.len() < FIXED + SUM || &b[..8] != MAGIC {
            return Err("bad magic or too short".into());
        }
        let rows = u32_at(b, 8) as usize;
        let edges = u32_at(b, 12) as usize;
        let covered = u64_at(b, 16);
        let nlen = u16::from_le_bytes(b[24..26].try_into().unwrap()) as usize;
        let offs_at = FIXED + nlen;
        let ids_at = offs_at + rows * 8;
        let starts_at = ids_at + rows * 32;
        let children_at = starts_at + (rows + 1) * 4;
        let kinds_at = children_at + edges * 32;
        let end = kinds_at + edges;
        if end + SUM != b.len() {
            return Err(format!("size {} does not match its header ({})", b.len(), end + SUM));
        }
        if &b[FIXED..offs_at] != segment.as_bytes() {
            return Err(format!("written for segment {:?}", String::from_utf8_lossy(&b[FIXED..offs_at])));
        }
        if covered > segment_len {
            return Err(format!("covers {covered} bytes, the segment has {segment_len}"));
        }
        let sum = if b.len() >= PAR_HASH_MIN {
            blake3::Hasher::new().update_rayon(&b[..end]).finalize()
        } else {
            blake3::hash(&b[..end])
        };
        if sum.as_bytes() != &b[end..] {
            return Err("checksum mismatch".into());
        }
        let mut prev = None;
        for r in 0..rows {
            let off = u64_at(b, offs_at + r * 8);
            if prev.is_some_and(|p| p >= off) || off >= covered {
                return Err("offsets not ascending or beyond the covered length".into());
            }
            prev = Some(off);
        }
        let mut last = 0;
        for r in 0..=rows {
            let s = u32_at(b, starts_at + r * 4) as usize;
            if s < last || (r == 0 && s != 0) {
                return Err("row starts not monotonic".into());
            }
            last = s;
        }
        if last != edges {
            return Err("row starts do not end at the edge count".into());
        }
        if b[kinds_at..end].iter().any(|&k| ObjectKind::from_u8(k).is_none()) {
            return Err("bad child kind".into());
        }
        Ok(EdgeFile { map, rows, edges, offs_at, ids_at, starts_at, children_at, kinds_at })
    }

    pub(crate) fn rows(&self) -> usize {
        self.rows
    }

    pub(crate) fn edges(&self) -> usize {
        self.edges
    }

    fn off(&self, r: usize) -> u64 {
        u64_at(&self.map, self.offs_at + r * 8)
    }

    fn id(&self, r: usize) -> &[u8] {
        &self.map[self.ids_at + r * 32..self.ids_at + r * 32 + 32]
    }

    /// The row of the object `id` stored at payload offset `off`, if any.
    #[inline]
    pub(crate) fn row(&self, off: u64, id: &ObjectId) -> Option<usize> {
        let (mut lo, mut hi) = (0usize, self.rows);
        while lo < hi {
            let mid = (lo + hi) / 2;
            match self.off(mid).cmp(&off) {
                std::cmp::Ordering::Less => lo = mid + 1,
                std::cmp::Ordering::Greater => hi = mid,
                // Content addressing: the row applies only to the object it names.
                std::cmp::Ordering::Equal => return (self.id(mid) == id.0).then_some(mid),
            }
        }
        None
    }

    /// The children of row `r` with the kind the parent expects.
    #[inline]
    pub(crate) fn children(&self, r: usize) -> impl Iterator<Item = (ObjectId, ObjectKind)> + '_ {
        let b: &[u8] = &self.map;
        let (s, e) = (u32_at(b, self.starts_at + r * 4) as usize, u32_at(b, self.starts_at + r * 4 + 4) as usize);
        (s..e).map(move |k| {
            let at = self.children_at + k * 32;
            let id = ObjectId(b[at..at + 32].try_into().unwrap());
            // Validated on load.
            (id, ObjectKind::from_u8(b[self.kinds_at + k]).unwrap_or(ObjectKind::Blob))
        })
    }
}

/// The sidecars of one cycle, by segment slot.
#[derive(Default)]
pub(crate) struct EdgeIndex {
    by_slot: Vec<Option<EdgeFile>>,
}

impl EdgeIndex {
    /// Load (and validate) the sidecar of every live segment that has one.
    pub(crate) fn load(store: &ObjectStore) -> EdgeIndex {
        let segs = store.live_segments();
        let width = segs.iter().map(|(s, _)| *s as usize + 1).max().unwrap_or(0);
        if !dir(store.dir()).is_dir() {
            return EdgeIndex { by_slot: (0..width).map(|_| None).collect() };
        }
        let loaded: Vec<(u32, Option<EdgeFile>)> = segs
            .par_iter()
            .map(|(slot, name)| {
                let len = std::fs::metadata(store.dir().join(name)).map(|m| m.len()).unwrap_or(0);
                (*slot, EdgeFile::load(&path(store.dir(), name), name, len))
            })
            .collect();
        let mut by_slot: Vec<Option<EdgeFile>> = (0..width).map(|_| None).collect();
        for (slot, e) in loaded {
            by_slot[slot as usize] = e;
        }
        EdgeIndex { by_slot }
    }

    #[inline]
    pub(crate) fn get(&self, slot: u32) -> Option<&EdgeFile> {
        self.by_slot.get(slot as usize)?.as_ref()
    }

    fn set(&mut self, slot: u32, e: EdgeFile) {
        if self.by_slot.len() <= slot as usize {
            self.by_slot.resize_with(slot as usize + 1, || None);
        }
        self.by_slot[slot as usize] = Some(e);
    }

    /// Segments with a sidecar, and their rows + edges (diagnostics).
    pub(crate) fn stats(&self) -> (usize, usize, usize) {
        self.by_slot.iter().flatten().fold((0, 0, 0), |(n, r, e), f| (n + 1, r + f.rows(), e + f.edges()))
    }

    /// The children of snapshot object `i` from its segment's sidecar.
    #[inline]
    pub(crate) fn lookup(&self, snap: &Snapshot, i: ObjIdx) -> Option<(&EdgeFile, usize)> {
        let loc = &snap.loc[i as usize];
        let f = self.get(loc.seg)?;
        Some((f, f.row(loc.off, snap.id(i))?))
    }
}

// ───────────────────────────── writing ─────────────────────────────

/// Accumulates the rows of one sidecar (in ascending offset order).
#[derive(Default)]
pub(crate) struct EdgeBuilder {
    offs: Vec<u64>,
    ids: Vec<ObjectId>,
    starts: Vec<u32>,
    children: Vec<ObjectId>,
    kinds: Vec<u8>,
    /// Too many edges for the u32 CSR (never expected): do not write.
    overflow: bool,
}

impl EdgeBuilder {
    /// Add the row of the parent `id` at payload offset `off` (ascending).
    pub(crate) fn push(&mut self, off: u64, id: ObjectId, children: impl IntoIterator<Item = (ObjectId, ObjectKind)>) {
        debug_assert!(self.offs.last().is_none_or(|&l| l < off));
        if self.starts.is_empty() {
            self.starts.push(0);
        }
        self.offs.push(off);
        self.ids.push(id);
        for (c, k) in children {
            self.children.push(c);
            self.kinds.push(k as u8);
        }
        match u32::try_from(self.children.len()) {
            Ok(n) => self.starts.push(n),
            Err(_) => {
                self.overflow = true;
                self.starts.push(u32::MAX);
            }
        }
    }

    fn encode(&self, segment: &str, covered: u64) -> Vec<u8> {
        let rows = self.offs.len();
        let mut out = Vec::with_capacity(FIXED + segment.len() + rows * 44 + 4 + self.children.len() * 33 + SUM);
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&(rows as u32).to_le_bytes());
        out.extend_from_slice(&(self.children.len() as u32).to_le_bytes());
        out.extend_from_slice(&covered.to_le_bytes());
        out.extend_from_slice(&(segment.len() as u16).to_le_bytes());
        out.extend_from_slice(segment.as_bytes());
        for o in &self.offs {
            out.extend_from_slice(&o.to_le_bytes());
        }
        for id in &self.ids {
            out.extend_from_slice(&id.0);
        }
        if self.starts.is_empty() {
            out.extend_from_slice(&0u32.to_le_bytes());
        }
        for s in &self.starts {
            out.extend_from_slice(&s.to_le_bytes());
        }
        for c in &self.children {
            out.extend_from_slice(&c.0);
        }
        out.extend_from_slice(&self.kinds);
        let sum = if out.len() >= PAR_HASH_MIN {
            blake3::Hasher::new().update_rayon(&out).finalize()
        } else {
            blake3::hash(&out)
        };
        out.extend_from_slice(sum.as_bytes());
        out
    }

    /// Write the sidecar of `segment` (`covered` = the segment's length the
    /// rows describe), atomically. Not fsynced: it is a cache, and a torn file
    /// fails validation.
    pub(crate) fn write(&self, objects: &Path, segment: &str, covered: u64) -> Result<PathBuf> {
        if self.overflow || segment.len() > u16::MAX as usize || self.offs.len() > u32::MAX as usize {
            return Err(VcsError::Other(format!("gc: edge sidecar of {segment} too large")));
        }
        let p = path(objects, segment);
        crate::fsutil::atomic_write(&p, &self.encode(segment, covered))?;
        Ok(p)
    }
}

/// Decode the children of a record from its stored payload, verifying that
/// the content matches `id`. `None` if anything is off (no row is written;
/// a later mark decodes the record itself and reports what it finds).
pub(crate) fn children_from_record(id: &ObjectId, flags: u8, payload: &[u8]) -> Option<Vec<(ObjectId, ObjectKind)>> {
    let kind = ObjectKind::from_u8(flags >> 4)?;
    let body = decode_payload(id, flags, payload).ok()?;
    if ObjectId::compute(kind, &body) != *id {
        tracing::warn!("gc: {id} does not match its hash; no edge row written");
        return None;
    }
    decode_children(kind, &body).ok()
}

/// Build (and load) the sidecar of every segment in `slots` that is sealed
/// and closed and has none, from the snapshot's index entries (only indexed
/// records: a record no index entry points at is never looked up). Decoding
/// runs in parallel over all records. Returns the number of sidecars written.
pub(crate) fn build_missing(store: &ObjectStore, snap: &Snapshot, index: &mut EdgeIndex, slots: &[u32]) -> usize {
    let want: Vec<u32> = slots.iter().copied().filter(|&s| index.get(s).is_none()).collect();
    if want.is_empty() {
        return 0;
    }
    let width = want.iter().map(|&s| s as usize + 1).max().unwrap_or(0);
    let mut pos = vec![usize::MAX; width];
    for (k, &s) in want.iter().enumerate() {
        pos[s as usize] = k;
    }
    // Tree and changeset records per wanted slot.
    let mut per: Vec<Vec<ObjIdx>> = vec![Vec::new(); want.len()];
    for (i, l) in snap.loc.iter().enumerate() {
        if let Some(&k) = pos.get(l.seg as usize)
            && k != usize::MAX
            && matches!(l.kind(), Some(ObjectKind::Tree | ObjectKind::Changeset | ObjectKind::FileVersion))
        {
            per[k].push(i as ObjIdx);
        }
    }
    let built: Vec<(u32, Option<EdgeFile>)> = want
        .par_iter()
        .zip(per.par_iter_mut())
        .map(|(&slot, recs)| (slot, build_one(store, snap, slot, recs)))
        .collect();
    let mut n = 0;
    for (slot, e) in built {
        if let Some(e) = e {
            index.set(slot, e);
            n += 1;
        }
    }
    n
}

fn build_one(store: &ObjectStore, snap: &Snapshot, slot: u32, recs: &mut [ObjIdx]) -> Option<EdgeFile> {
    let seg_path = store.closed_segment_path(slot)?;
    let name = seg_path.file_name()?.to_string_lossy().into_owned();
    let len = std::fs::metadata(&seg_path).ok()?.len();
    let map = match store.map_segment(slot, len) {
        Ok(Some(m)) => m,
        _ => return None,
    };
    recs.sort_unstable_by_key(|&i| snap.loc[i as usize].off);
    let rows: Vec<Option<Vec<(ObjectId, ObjectKind)>>> = recs
        .par_iter()
        .map(|&i| {
            let l = &snap.loc[i as usize];
            let end = l.off as usize + l.len as usize;
            if end > map.len() {
                return None;
            }
            children_from_record(snap.id(i), l.flags, &map[l.off as usize..end])
        })
        .collect();
    let mut b = EdgeBuilder::default();
    for (&i, row) in recs.iter().zip(rows) {
        if let Some(children) = row {
            b.push(snap.loc[i as usize].off, *snap.id(i), children);
        }
    }
    let path = match b.write(store.dir(), &name, len) {
        Ok(p) => p,
        Err(e) => {
            tracing::warn!("gc: cannot write the edge sidecar of {name}: {e}");
            return None;
        }
    };
    EdgeFile::load(&path, &name, len)
}

/// Remove the sidecar of a retired segment (a miss is fine).
pub(crate) fn remove(objects: &Path, segment: &str) {
    let p = path(objects, segment);
    match std::fs::remove_file(&p) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => tracing::warn!("gc: cannot remove {}: {e}", p.display()),
    }
}

/// Remove sidecars whose segment is not live any more (a crash between
/// retiring a segment and removing its sidecar) and interrupted writes.
/// Caller holds the single-flight lock (no sidecar is being written).
pub(crate) fn remove_orphans(store: &ObjectStore) -> usize {
    let d = dir(store.dir());
    let Ok(rd) = std::fs::read_dir(&d) else { return 0 };
    let live: HashSet<String> = store.live_segments().into_iter().map(|(_, n)| n).collect();
    let mut n = 0;
    for e in rd.filter_map(|e| e.ok()) {
        let name = e.file_name().to_string_lossy().into_owned();
        let orphan = match name.strip_suffix(SUFFIX) {
            Some(seg) if !name.starts_with('.') => !live.contains(seg),
            _ => name.starts_with('.') && name.contains(".tmp-"),
        };
        if orphan {
            match std::fs::remove_file(e.path()) {
                Ok(()) => n += 1,
                Err(err) => tracing::warn!("gc: cannot remove {}: {err}", e.path().display()),
            }
        }
    }
    n
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::object::{Changeset, EntryKind, Tree, TreeEntry};
    use mlc_protocol::ChangesetId;

    fn tree(s: &ObjectStore, entries: &[(&str, EntryKind, ObjectId)]) -> ObjectId {
        let entries = entries
            .iter()
            .map(|(n, k, h)| TreeEntry { name: n.to_string(), kind: *k, hash: *h, exec: false, version: None })
            .collect();
        s.put(ObjectKind::Tree, &Tree { entries }.encode()).unwrap()
    }

    fn cs(s: &ObjectStore, parents: &[ObjectId], tree: ObjectId) -> ObjectId {
        let c = Changeset {
            parents: parents.iter().map(|p| ChangesetId::from(*p)).collect(),
            tree,
            author: "human".into(),
            branch: "main".into(),
            message: "m".into(),
            time_ms: 1,
            generation: 1,
            files_changed: 0,
            conflicts: vec![],
        };
        s.put(ObjectKind::Changeset, &c.encode()).unwrap()
    }

    type Rows = Vec<(ObjectId, Vec<(ObjectId, ObjectKind)>)>;

    /// A store with a tree, a changeset and blobs in one sealed segment.
    fn fixture(d: &Path) -> (ObjectStore, Rows) {
        let s = ObjectStore::open(d).unwrap();
        let a = s.put(ObjectKind::Blob, b"a").unwrap();
        let big = s.put(ObjectKind::Blob, &vec![7u8; 5000]).unwrap();
        let sub = tree(&s, &[("a", EntryKind::File, a)]);
        let t = tree(&s, &[("big", EntryKind::Symlink, big), ("sub", EntryKind::Dir, sub)]);
        let c0 = cs(&s, &[], t);
        let c1 = cs(&s, &[c0], sub);
        s.seal_generation().unwrap();
        let rows = vec![
            (sub, vec![(a, ObjectKind::Blob)]),
            (t, vec![(big, ObjectKind::Blob), (sub, ObjectKind::Tree)]),
            (c0, vec![(t, ObjectKind::Tree)]),
            (c1, vec![(c0, ObjectKind::Changeset), (sub, ObjectKind::Tree)]),
        ];
        (s, rows)
    }

    fn only_slot(s: &ObjectStore) -> (u32, String) {
        let segs = s.live_segments();
        assert_eq!(segs.len(), 1);
        segs[0].clone()
    }

    #[test]
    fn build_load_and_lookup_round_trip() {
        let d = tempfile::tempdir().unwrap();
        let (s, rows) = fixture(d.path());
        let (slot, name) = only_slot(&s);
        let snap = Snapshot::build(&s);
        let mut idx = EdgeIndex::load(&s);
        assert!(idx.get(slot).is_none());
        assert_eq!(build_missing(&s, &snap, &mut idx, &[slot]), 1);
        assert_eq!(build_missing(&s, &snap, &mut idx, &[slot]), 0, "already there");
        assert_eq!(idx.stats(), (1, 4, 6));
        for (id, want) in &rows {
            let i = snap.lookup(id).unwrap();
            let (f, r) = idx.lookup(&snap, i).unwrap();
            assert_eq!(&f.children(r).collect::<Vec<_>>(), want);
        }
        // Blobs have no row.
        let blob = ObjectId::compute(ObjectKind::Blob, b"a");
        assert!(idx.lookup(&snap, snap.lookup(&blob).unwrap()).is_none());
        // A fresh load finds the same, and the row only applies to its own id.
        let idx = EdgeIndex::load(&s);
        let f = idx.get(slot).unwrap();
        let (id, _) = &rows[0];
        let off = snap.loc[snap.lookup(id).unwrap() as usize].off;
        assert!(f.row(off, id).is_some());
        assert!(f.row(off, &rows[1].0).is_none(), "content addressed: a different id never matches");
        assert!(f.row(off + 1, id).is_none());
        // Retired with the segment.
        remove(s.dir(), &name);
        assert!(EdgeIndex::load(&s).get(slot).is_none());
    }

    #[test]
    fn any_damage_makes_the_sidecar_invalid() {
        let d = tempfile::tempdir().unwrap();
        let (s, _) = fixture(d.path());
        let (slot, name) = only_slot(&s);
        let snap = Snapshot::build(&s);
        build_missing(&s, &snap, &mut EdgeIndex::default(), &[slot]);
        let p = path(s.dir(), &name);
        let good = std::fs::read(&p).unwrap();
        let seg_len = std::fs::metadata(s.dir().join(&name)).unwrap().len();
        assert!(EdgeFile::load(&p, &name, seg_len).is_some());
        assert!(EdgeFile::load(&p, "seg-other-0000", seg_len).is_none(), "another segment's sidecar");
        assert!(EdgeFile::load(&p, &name, seg_len - 1).is_none(), "covers more than the segment");
        for at in [0, 9, 30, good.len() / 2, good.len() - 40, good.len() - 1] {
            let mut bad = good.clone();
            bad[at] ^= 0x10;
            std::fs::write(&p, &bad).unwrap();
            assert!(EdgeFile::load(&p, &name, seg_len).is_none(), "flip at {at}");
        }
        std::fs::write(&p, &good[..good.len() - 1]).unwrap();
        assert!(EdgeFile::load(&p, &name, seg_len).is_none(), "torn");
        std::fs::write(&p, b"").unwrap();
        assert!(EdgeFile::load(&p, &name, seg_len).is_none(), "empty");
        // An invalid sidecar is rebuilt by the next build.
        let mut idx = EdgeIndex::load(&s);
        assert!(idx.get(slot).is_none());
        assert_eq!(build_missing(&s, &snap, &mut idx, &[slot]), 1);
        assert_eq!(std::fs::read(&p).unwrap(), good, "deterministic");
    }

    #[test]
    fn empty_and_orphaned_sidecars() {
        let d = tempfile::tempdir().unwrap();
        let s = ObjectStore::open(d.path()).unwrap();
        s.put(ObjectKind::Blob, b"only blobs").unwrap();
        s.seal_generation().unwrap();
        let (slot, name) = only_slot(&s);
        let snap = Snapshot::build(&s);
        let mut idx = EdgeIndex::default();
        assert_eq!(build_missing(&s, &snap, &mut idx, &[slot]), 1, "an empty sidecar still says 'nothing to decode'");
        assert_eq!(idx.stats(), (1, 0, 0));
        std::fs::write(path(s.dir(), "seg-gone-0000"), b"x").unwrap();
        std::fs::write(dir(s.dir()).join(".x.edges.tmp-1-2"), b"x").unwrap();
        assert_eq!(remove_orphans(&s), 2);
        assert!(path(s.dir(), &name).exists());
        // `open` never treats the sidecar directory as a segment.
        drop(idx);
        drop(snap);
        drop(s);
        let s = ObjectStore::open(d.path()).unwrap();
        assert_eq!(s.len(), 1);
        assert_eq!(s.stats().segments, 1);
    }
}
