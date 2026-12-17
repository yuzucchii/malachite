//! Incremental mark (M5): seed a cycle's mark with the previous cycle's
//! **durable-root closure**, so only what changed since then is traced.
//!
//! # Definitions
//!
//! * Durable roots `R_k` of cycle `k`: R1 heads, R2 op log, R3 workspace
//!   state, R3b pending merges, R6 extra roots. Pins (R5), the barrier log (R4) and kept objects
//!   (R7) are transient; every cycle marks them on top of the durable phase.
//! * `D_k`: the snapshot-`k` objects marked by the durable phase of cycle
//!   `k`'s mark (before pins, kept objects and the barrier log), captured
//!   right after it.
//!
//! # Claim 1 — safety (no reachable object is condemned), unconditional
//!
//! If cycle `k+1` sets the mark bits of exactly `D_k` before it traces, its
//! final mark still contains everything reachable from its roots, provided
//!
//! * (a) `D_k` is **closed in snapshot `k`**: every child of a member is a
//!   member. A finished mark is closed unless a reached object was unreadable
//!   or referenced an id outside the snapshot (missing, or written after it:
//!   such a child may be in the next snapshot without being a member).
//!   [`super::mark::Marker::closed_in_snapshot`] checks both; otherwise `D_k`
//!   is not kept and the next cycle marks from scratch.
//! * (b) every member is **in snapshot `k+1`**: members were marked, so cycle
//!   `k` did not condemn them, and only a finalize removes index entries.
//!   Checked anyway: [`PrevMark::seed`] counts its matches and gives up unless
//!   all members are found (an entry moved by anything unexpected, e.g. two
//!   writers storing the same new object concurrently, means no seed).
//! * (c) members are **identified by location**: (segment name, payload
//!   offset) plus a 24-bit id tag. Segments are append-only and segment names
//!   are never reused, so a location names one record forever. A sweep that
//!   relocates members records their new locations (a failed relocation of a
//!   member drops `D_k`).
//!
//! Objects are immutable, so the children of a member in cycle `k+1` are its
//! children in cycle `k`: by (a) and (b) all of them are seeded too. Take any
//! path `root → … → o`. If no node on it is seeded, tracing reaches `o`
//! (tracing only stops at marked nodes). Otherwise let `s` be the first seeded
//! node; `o` is in the closure of `s`, which is entirely seeded. Either way `o`
//! is marked. ∎ Seeding can therefore only ever add marks; the worst a wrong
//! precondition (Claim 2) can do is retain garbage.
//!
//! # Claim 2 — exactness (no extra retention)
//!
//! If also `D_k ⊆ closure(R_{k+1})`, the seeded mark sets exactly the bits a
//! full mark would: `D_k ∪ closure(R_{k+1}) = closure(R_{k+1})`. Since
//! `D_k ⊆ closure(R_k)`, it suffices that every root that went away
//! (`R_k \ R_{k+1}`) is reachable from `R_{k+1}`. Trivial if the roots only
//! grew; otherwise every removed root must be a changeset found by walking
//! changeset → parent links from `R_{k+1}` (op-log entries that age out
//! usually name ancestors of today's heads). If one is not (an aged-out
//! deleted branch, a restored trash blob, a dropped extra root), the cycle
//! marks from scratch, which is exactly when there is history to collect.
//! A full mark is also forced every [`MAX_STREAK`] cycles (defence in depth:
//! a mistake here could only cause retention) and by `aggressive`. Tests
//! cross-check every seeded mark against a full one.
//!
//! The new `D_{k+1}` (seeded ∪ traced from `R_{k+1}`) passes the same (a)
//! check, so the argument carries from cycle to cycle.
//!
//! # Cost
//!
//! A seeded cycle does one parallel probe (binary search in its segment's
//! list) per snapshot object, then traces only objects that are new since the
//! last cycle, instead of following every edge of the live graph. Memory: 8
//! bytes per member plus the root set, held in memory between cycles
//! (`GcState::prev`). Not persisted: a process's first cycle marks from
//! scratch.

use super::mark::{MarkBits, Root};
use super::snapshot::{BitSet, ObjIdx, Snapshot};
use crate::id::{IdBuildHasher, ObjectId};
use rayon::prelude::*;
use std::collections::{HashMap, HashSet};

/// Seeded cycles in a row before a full mark is forced.
pub(crate) const MAX_STREAK: u32 = 8;
const TAG_BITS: u32 = 24;
const TAG_MASK: u64 = (1 << TAG_BITS) - 1;
/// Offsets must fit beside the tag (1 TiB; segments are at most a few GiB).
const MAX_OFF: u64 = 1 << (64 - TAG_BITS);

pub(crate) type RootSet = HashSet<ObjectId, IdBuildHasher>;

pub(crate) fn root_set(roots: &[Root]) -> RootSet {
    roots.iter().map(|r| r.id).collect()
}

#[inline]
fn tag(id: &ObjectId) -> u64 {
    u64::from(id.0[8]) << 16 | u64::from(id.0[9]) << 8 | u64::from(id.0[10])
}

/// `D_k` and `R_k` of the last successful cycle.
pub(crate) struct PrevMark {
    roots: RootSet,
    /// Segment name → sorted `offset << 24 | tag` of its members.
    segs: HashMap<String, Vec<u64>>,
    total: u64,
    /// Seeded cycles in a row that led to this mark.
    pub(crate) streak: u32,
}

impl PrevMark {
    /// Capture `durable` (members of snapshot `snap`). `loc_of(i)` is the
    /// member's current location (a sweep may have moved it), `None` to give
    /// up; `names` maps live slots to segment names. `None` if any member's
    /// location cannot be recorded.
    pub(crate) fn capture(
        roots: RootSet,
        snap: &Snapshot,
        durable: &BitSet,
        names: &[(u32, String)],
        streak: u32,
        loc_of: impl Fn(ObjIdx) -> Option<(u32, u64)>,
    ) -> Option<PrevMark> {
        let width = names.iter().map(|(s, _)| *s as usize + 1).max().unwrap_or(0);
        let mut by_slot: Vec<Vec<u64>> = vec![Vec::new(); width];
        let mut total = 0u64;
        for i in durable.ones() {
            let i = i as ObjIdx;
            let (slot, off) = loc_of(i)?;
            if off >= MAX_OFF {
                return None;
            }
            by_slot.get_mut(slot as usize)?.push(off << TAG_BITS | tag(snap.id(i)));
            total += 1;
        }
        by_slot.par_iter_mut().for_each(|v| v.sort_unstable());
        let mut segs = HashMap::new();
        let mut covered = 0u64;
        for (slot, name) in names {
            let v = std::mem::take(&mut by_slot[*slot as usize]);
            if !v.is_empty() {
                covered += v.len() as u64;
                segs.insert(name.clone(), v);
            }
        }
        // A member in a slot that is not live any more: give up.
        (covered == total).then_some(PrevMark { roots, segs, total, streak })
    }

    /// Roots of `R_k` that are not in `now`.
    pub(crate) fn removed_roots(&self, now: &RootSet) -> RootSet {
        self.roots.difference(now).copied().collect()
    }

    pub(crate) fn len(&self) -> u64 {
        self.total
    }

    /// Mark bits for snapshot `snap` holding exactly the members, or `None`
    /// if not every member is found where it was recorded (Claim 1 (b)).
    pub(crate) fn seed(&self, snap: &Snapshot, names: &[(u32, String)]) -> Option<MarkBits> {
        let slot_of: HashMap<&str, u32> = names.iter().map(|(s, n)| (n.as_str(), *s)).collect();
        let width = names.iter().map(|(s, _)| *s as usize + 1).max().unwrap_or(0);
        let mut by_slot: Vec<Option<&[u64]>> = vec![None; width];
        for (name, v) in &self.segs {
            let &slot = slot_of.get(name.as_str())?; // segment gone: members moved
            by_slot[slot as usize] = Some(v);
        }
        // One 64-bit word per task item, no shared atomics: 1M entries
        // bumping one counter from every core costs more than the searches.
        let n = snap.len();
        let words: Vec<(u64, u64, bool)> = (0..n.div_ceil(64))
            .into_par_iter()
            .with_min_len(64)
            .map(|w| {
                let (mut word, mut found, mut bad) = (0u64, 0u64, false);
                for i in w * 64..(w * 64 + 64).min(n) {
                    let loc = &snap.loc[i];
                    let Some(Some(list)) = by_slot.get(loc.seg as usize) else { continue };
                    if let Ok(k) = list.binary_search_by(|p| (p >> TAG_BITS).cmp(&loc.off)) {
                        if list[k] & TAG_MASK == tag(snap.id(i as ObjIdx)) {
                            word |= 1 << (i % 64);
                            found += 1;
                        } else {
                            bad = true;
                        }
                    }
                }
                (word, found, bad)
            })
            .collect();
        let found: u64 = words.iter().map(|w| w.1).sum();
        if words.iter().any(|w| w.2) || found != self.total {
            return None;
        }
        Some(MarkBits::from_words(words.into_iter().map(|w| w.0).collect()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::id::ObjectKind;
    use crate::store::ObjectStore;

    #[test]
    fn capture_and_seed_round_trip_and_refuse_mismatches() {
        let d = tempfile::tempdir().unwrap();
        let s = ObjectStore::open(d.path()).unwrap();
        let ids: Vec<ObjectId> = (0..300).map(|i| s.put(ObjectKind::Blob, format!("b{i}").as_bytes()).unwrap()).collect();
        let snap = Snapshot::build(&s);
        let names = s.live_segments();
        let mut durable = BitSet::new(snap.len());
        for id in ids.iter().step_by(3) {
            durable.set(snap.lookup(id).unwrap() as usize);
        }
        let loc = |i: ObjIdx| Some((snap.loc[i as usize].seg, snap.loc[i as usize].off));
        let prev = PrevMark::capture(RootSet::default(), &snap, &durable, &names, 0, loc).unwrap();
        assert_eq!(prev.len(), 100);
        let bits = prev.seed(&snap, &names).unwrap();
        assert_eq!(bits.to_bitset(snap.len()).ones().collect::<Vec<_>>(), durable.ones().collect::<Vec<_>>());
        // A newer snapshot (more objects, shifted indices) still seeds exactly the members.
        let extra: Vec<ObjectId> = (0..50).map(|i| s.put(ObjectKind::Blob, format!("x{i}").as_bytes()).unwrap()).collect();
        let snap2 = Snapshot::build(&s);
        let bits = prev.seed(&snap2, &s.live_segments()).unwrap();
        assert_eq!(bits.count(), 100);
        for id in ids.iter().step_by(3) {
            assert!(bits.get(snap2.lookup(id).unwrap()));
        }
        assert!(!bits.get(snap2.lookup(&extra[0]).unwrap()));
        // A member that left the index: no seed at all (Claim 1 (b)).
        s.forget_for_test(&ids[3]);
        assert!(prev.seed(&Snapshot::build(&s), &s.live_segments()).is_none());
        // A location in a slot that is not live: nothing captured.
        assert!(PrevMark::capture(RootSet::default(), &snap, &durable, &[], 0, loc).is_none());
        // A wrong tag at a recorded location: no seed.
        let mut forged = PrevMark::capture(RootSet::default(), &snap, &durable, &names, 0, loc).unwrap();
        for v in forged.segs.values_mut() {
            v[0] ^= 1;
        }
        assert!(forged.seed(&snap, &names).is_none());
    }
}
