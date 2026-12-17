//! A flat, GC-local snapshot of the live object index (plan §2.1).
//!
//! Structure of arrays: `ObjIdx = u32` is a position in `ids`, which is sorted
//! so `ObjectId -> ObjIdx` is a fanout-table-narrowed binary search. The live
//! `DashMap` index is untouched; objects written after the snapshot simply are
//! not in it (and therefore can never be condemned by this cycle).
//!
//! Generations (plan §2.4): `young` marks objects at or beyond the watermark
//! this cycle compares against, `unsealed` those in a segment a writer may
//! still append to. Condemned = sealed ∧ ¬young ∧ ¬marked.

use crate::id::{ObjectId, ObjectKind};
use crate::store::{GenView, Loc, ObjectStore};
use rayon::prelude::*;

/// Position of an object in a [`Snapshot`].
pub(crate) type ObjIdx = u32;

/// Number of fanout buckets (keyed by the first two id bytes).
const FANOUT: usize = 1 << 16;

/// A plain (non-atomic) bitset.
#[derive(Clone, Debug, Default)]
pub(crate) struct BitSet(Vec<u64>);

impl BitSet {
    pub(crate) fn new(n: usize) -> Self {
        BitSet(vec![0; n.div_ceil(64)])
    }

    pub(crate) fn get(&self, i: usize) -> bool {
        self.0.get(i / 64).is_some_and(|w| w & (1 << (i % 64)) != 0)
    }

    pub(crate) fn set(&mut self, i: usize) {
        self.0[i / 64] |= 1 << (i % 64);
    }

    pub(crate) fn count(&self) -> u64 {
        self.0.iter().map(|w| w.count_ones() as u64).sum()
    }

    pub(crate) fn set_word(&mut self, w: usize, bits: u64) {
        self.0[w] = bits;
    }

    /// The set positions, ascending.
    pub(crate) fn ones(&self) -> impl Iterator<Item = usize> + '_ {
        self.0.iter().enumerate().flat_map(|(w, &bits)| {
            let mut b = bits;
            std::iter::from_fn(move || {
                (b != 0).then(|| {
                    let t = b.trailing_zeros() as usize;
                    b &= b - 1;
                    w * 64 + t
                })
            })
        })
    }
}

pub(crate) struct Snapshot {
    /// Sorted ascending.
    pub(crate) ids: Vec<ObjectId>,
    /// `loc[i]` is where `ids[i]` lives (segment slot, offset, len, flags).
    pub(crate) loc: Vec<Loc>,
    /// Objects at or beyond the previous cycle's watermark: kept without being
    /// traced (R7).
    pub(crate) young: BitSet,
    /// Objects in segments that are not sealed (a writer may append): kept.
    pub(crate) unsealed: BitSet,
    /// `fanout[b]..fanout[b + 1]` is the index range of ids whose first two
    /// bytes are `b` (big-endian).
    fanout: Vec<u32>,
}

impl Snapshot {
    /// Copy the store's live index into a sorted SoA snapshot, classified by
    /// what a cycle starting now would use ([`ObjectStore::gen_preview`]).
    #[cfg(test)]
    pub(crate) fn build(store: &ObjectStore) -> Snapshot {
        Self::build_with(store, &store.gen_preview())
    }

    /// Like `build`, classified by `view` (taken **before** the index copy, so
    /// every record newer than the view is young or unsealed).
    pub(crate) fn build_with(store: &ObjectStore, view: &GenView) -> Snapshot {
        let mut entries = store.index_entries();
        entries.par_sort_unstable_by(|a, b| a.0.cmp(&b.0));
        assert!(entries.len() < u32::MAX as usize, "object count exceeds ObjIdx range");
        let (ids, loc): (Vec<ObjectId>, Vec<Loc>) = entries.into_iter().unzip();
        Self::from_parts(ids, loc, view)
    }

    fn from_parts(ids: Vec<ObjectId>, loc: Vec<Loc>, view: &GenView) -> Snapshot {
        debug_assert!(ids.windows(2).all(|w| w[0] < w[1]));
        let mut fanout = vec![0u32; FANOUT + 1];
        for id in &ids {
            fanout[bucket(id) + 1] += 1;
        }
        for b in 0..FANOUT {
            fanout[b + 1] += fanout[b];
        }
        let mut young = BitSet::new(ids.len());
        let mut unsealed = BitSet::new(ids.len());
        for (i, l) in loc.iter().enumerate() {
            if !view.is_old(l) {
                young.set(i);
            }
            if !view.is_sealed(l.seg) {
                unsealed.set(i);
            }
        }
        Snapshot { ids, loc, young, unsealed, fanout }
    }

    pub(crate) fn len(&self) -> usize {
        self.ids.len()
    }

    pub(crate) fn lookup(&self, id: &ObjectId) -> Option<ObjIdx> {
        let b = bucket(id);
        let (lo, hi) = (self.fanout[b] as usize, self.fanout[b + 1] as usize);
        self.ids[lo..hi].binary_search(id).ok().map(|i| (lo + i) as ObjIdx)
    }

    pub(crate) fn id(&self, i: ObjIdx) -> &ObjectId {
        &self.ids[i as usize]
    }

    pub(crate) fn kind(&self, i: ObjIdx) -> Option<ObjectKind> {
        self.loc[i as usize].kind()
    }

    /// Sealed and below the watermark: condemned unless marked.
    pub(crate) fn condemnable(&self, i: ObjIdx) -> bool {
        !self.young.get(i as usize) && !self.unsealed.get(i as usize)
    }

    pub(crate) fn record_bytes(&self, i: ObjIdx) -> u64 {
        self.loc[i as usize].record_bytes()
    }

    #[cfg(test)]
    pub(crate) fn segments(&self) -> u32 {
        let mut seen = BitSet::new(self.loc.iter().map(|l| l.seg as usize + 1).max().unwrap_or(0));
        let mut n = 0;
        for l in &self.loc {
            if !seen.get(l.seg as usize) {
                seen.set(l.seg as usize);
                n += 1;
            }
        }
        n
    }
}

fn bucket(id: &ObjectId) -> usize {
    ((id.0[0] as usize) << 8) | id.0[1] as usize
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lookup_finds_every_id_and_rejects_others() {
        let d = tempfile::tempdir().unwrap();
        let s = ObjectStore::open(d.path()).unwrap();
        let mut ids: Vec<ObjectId> =
            (0..5000).map(|i| s.put(ObjectKind::Blob, format!("blob {i}").as_bytes()).unwrap()).collect();
        let snap = Snapshot::build(&s);
        assert_eq!(snap.len(), 5000);
        ids.sort();
        assert_eq!(snap.ids, ids);
        for (i, id) in ids.iter().enumerate() {
            assert_eq!(snap.lookup(id), Some(i as ObjIdx));
            assert_eq!(snap.kind(i as ObjIdx), Some(ObjectKind::Blob));
        }
        assert_eq!(snap.lookup(&ObjectId::compute(ObjectKind::Blob, b"absent")), None);
        assert_eq!(snap.lookup(&ObjectId([0xff; 32])), None);
        assert_eq!(snap.lookup(&ObjectId::NULL), None);
        assert_eq!(snap.segments(), 1);
        assert_eq!(snap.young.count(), 5000, "written after open, no watermark yet");
        assert_eq!(snap.unsealed.count(), 0, "the pooled writer's segment would be rotated");
        {
            let _w = s.writer().put(ObjectKind::Blob, b"x");
        }
        drop(snap);
        drop(s);
        let s = ObjectStore::open(d.path()).unwrap();
        let snap = Snapshot::build(&s);
        assert_eq!(snap.young.count(), 0, "everything present at open is old");
        assert!((0..snap.len() as ObjIdx).all(|i| snap.condemnable(i)));
    }

    #[test]
    fn empty_snapshot() {
        let d = tempfile::tempdir().unwrap();
        let s = ObjectStore::open(d.path()).unwrap();
        let snap = Snapshot::build(&s);
        assert_eq!(snap.len(), 0);
        assert_eq!(snap.lookup(&ObjectId([7; 32])), None);
        assert_eq!(snap.segments(), 0);
    }

    #[test]
    fn bitset() {
        let mut b = BitSet::new(130);
        assert!(!b.get(129));
        b.set(129);
        b.set(0);
        assert!(b.get(129) && b.get(0) && !b.get(64));
        assert!(!b.get(10_000));
        assert_eq!(b.count(), 2);
    }
}
