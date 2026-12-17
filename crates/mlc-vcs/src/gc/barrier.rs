//! The GC write barrier (plan §2.3): `gc_gate` plus the barrier log (R4).
//!
//! [`GcHooks`] is owned by the [`crate::ObjectStore`] and shared with
//! [`crate::refs::Refs`]. Ids land in the log when
//!
//! * a cycle is **active** (between activation and finalize): every
//!   `put` / `WriteSession::put` (new record *and* dedup hit), every head
//!   published by `Refs::create` / `Refs::cas`, every new pin;
//! * at **any** time, a dedup hit (or [`crate::ObjectStore::touch`]) on an
//!   object that is *old*, i.e. below the latest recorded watermark, which is
//!   what the next cycle may condemn. Without this, a writer that dedups
//!   against an old orphan just before a cycle starts and publishes after
//!   its finalize would publish a dangling reference. Young objects need no
//!   entry: they cannot be condemned before the cycle after next, the same
//!   grace that new records get from the generational rule (§2.4). Outside a
//!   cycle a dedup hit on young data costs two relaxed loads; a hit on old
//!   data costs one gate read plus one sharded push. (Everything that existed
//!   when the store was opened is old: no writer of this process can hold an
//!   unpublished id from before it started.)
//!
//! The finalize step holds the gate **exclusively** while it reads the log and
//! installs the **condemned filter** (the ids the cycle collects), so a dedup
//! hit either logs its id before the log is read, or runs after the
//! installation, finds its id condemned and misses (the writer then stores a
//! fresh copy). The condemned ids leave the index *after* the gate is
//! released (`gc::mark_cycle`), so the exclusive hold is O(1) in their number
//! (plan §0 constraint 4: at most `GATE_BUDGET`); the filter is cleared once
//! they are gone. Entries pushed after a read simply stay for the next cycle
//! (over-retention, never loss).

use crate::id::{IdBuildHasher, ObjectId};
use parking_lot::{Mutex, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::time::Instant;

const SHARDS: usize = 64;
/// `gc_gate` is striped: a writer takes one stripe (picked per thread), the
/// finalize takes all of them, so writers never share a lock cacheline.
const GATE_STRIPES: usize = 16;

#[repr(align(128))]
#[derive(Default)]
struct Shard(Mutex<LogShard>);

#[repr(align(128))]
#[derive(Default)]
struct Stripe(RwLock<()>);

/// Distinct ids in arrival order: the log is bounded by the number of
/// distinct ids, and `ids` is append-only between drains (cursors stay valid).
#[derive(Default)]
struct LogShard {
    ids: Vec<ObjectId>,
    seen: HashSet<ObjectId, IdBuildHasher>,
    /// Pushes since open, duplicates included (diagnostics).
    pushed: u64,
    /// Bumped when the shard is drained: a cursor from another epoch must
    /// re-read the shard from the start.
    epoch: u64,
}

/// Where a reader of the log stopped, per shard.
#[derive(Clone, Debug, Default)]
pub(crate) struct LogCursor {
    pos: Vec<(u64, usize)>,
}

pub(crate) struct GcHooks {
    active: AtomicBool,
    /// Store slots `< old_slots` may hold old records (conservative: a
    /// segment that was still open at the last watermark counts entirely).
    old_slots: AtomicU32,
    gate: [Stripe; GATE_STRIPES],
    log: [Shard; SHARDS],
    /// A condemned filter is installed (fast check before `condemned`).
    filtering: AtomicBool,
    /// Ids a sweep's finalize condemned that may still be in the index.
    /// Installed under the exclusive gate, cleared once they left the index.
    condemned: RwLock<Option<Arc<CondemnedSet>>>,
    /// Longest exclusive hold of the gate so far, in microseconds (diagnostics).
    max_hold_us: AtomicU64,
}

/// The ids a finalize condemned.
pub(crate) type CondemnedSet = HashSet<ObjectId, IdBuildHasher>;

/// The exclusive side of `gc_gate`: every stripe, taken in order. Records how
/// long it was held when dropped.
pub(crate) struct GateExclusive<'a> {
    stripes: Vec<RwLockWriteGuard<'a, ()>>,
    hooks: &'a GcHooks,
    since: Instant,
}

impl GateExclusive<'_> {
    /// How long the gate has been held.
    pub(crate) fn held(&self) -> std::time::Duration {
        self.since.elapsed()
    }
}

impl Drop for GateExclusive<'_> {
    fn drop(&mut self) {
        self.stripes.clear(); // release first, then account
        let us = self.since.elapsed().as_micros().min(u64::MAX as u128) as u64;
        self.hooks.max_hold_us.fetch_max(us, Ordering::Relaxed);
    }
}

fn my_stripe() -> usize {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    thread_local! {
        static STRIPE: usize = NEXT.fetch_add(1, Ordering::Relaxed) % GATE_STRIPES;
    }
    STRIPE.with(|s| *s)
}

impl GcHooks {
    pub(crate) fn new(old_slots: u32) -> Self {
        GcHooks {
            active: AtomicBool::new(false),
            old_slots: AtomicU32::new(old_slots),
            gate: Default::default(),
            log: std::array::from_fn(|_| Shard::default()),
            filtering: AtomicBool::new(false),
            condemned: RwLock::new(None),
            max_hold_us: AtomicU64::new(0),
        }
    }

    /// Hot-path test for a dedup hit on an object in `slot`: does it need a
    /// log entry? (No for young data outside a cycle: the common case.)
    #[inline]
    pub(crate) fn hit_needs_log(&self, slot: u32) -> bool {
        self.active.load(Ordering::Relaxed) || slot < self.old_slots.load(Ordering::Relaxed)
    }

    #[inline]
    pub(crate) fn is_active(&self) -> bool {
        self.active.load(Ordering::Relaxed)
    }

    /// Shared side of `gc_gate` (writers; a few microseconds at most).
    /// Never nest it: a waiting finalize would deadlock a recursive read.
    pub(crate) fn gate_shared(&self) -> RwLockReadGuard<'_, ()> {
        self.gate[my_stripe()].0.read()
    }

    /// Exclusive side of `gc_gate`, waiting as long as it takes (tests; the
    /// GC finalize uses [`GcHooks::try_gate_exclusive_until`]).
    #[cfg(test)]
    pub(crate) fn gate_exclusive(&self) -> GateExclusive<'_> {
        let stripes = self.gate.iter().map(|s| s.0.write()).collect();
        GateExclusive { stripes, hooks: self, since: Instant::now() }
    }

    /// Exclusive side of `gc_gate`, or `None` if every stripe could not be
    /// taken by `deadline` (stripes taken so far are released). Writers queue
    /// behind a pending exclusive request, so they never wait past `deadline`
    /// for the acquisition itself.
    pub(crate) fn try_gate_exclusive_until(&self, deadline: Instant) -> Option<GateExclusive<'_>> {
        let since = Instant::now();
        let mut stripes = Vec::with_capacity(GATE_STRIPES);
        for s in &self.gate {
            stripes.push(s.0.try_write_until(deadline)?);
        }
        Some(GateExclusive { stripes, hooks: self, since })
    }

    /// Longest exclusive hold of the gate since open.
    pub(crate) fn max_hold(&self) -> std::time::Duration {
        std::time::Duration::from_micros(self.max_hold_us.load(Ordering::Relaxed))
    }

    /// Install the condemned filter (caller holds the gate exclusively): from
    /// now on a dedup hit or `touch` on one of `ids` misses. O(1). Drop the
    /// guard once the ids left the index: that removes the filter (also on
    /// unwind, so a panic cannot leave every hit on those ids missing).
    pub(crate) fn install_condemned(&self, _gate: &GateExclusive<'_>, ids: Arc<CondemnedSet>) -> FilterGuard<'_> {
        let previous = self.condemned.write().replace(ids);
        debug_assert!(previous.is_none(), "one filter at a time (single flight)");
        self.filtering.store(true, Ordering::SeqCst);
        FilterGuard(self)
    }

    /// Is `id` in the condemned filter? Callers hold the gate shared and ask
    /// this **before** looking at the index (the filter is cleared only after
    /// its ids left the index, so a cleared filter means the index is exact).
    #[inline]
    pub(crate) fn is_condemned(&self, id: &ObjectId) -> bool {
        self.filtering.load(Ordering::SeqCst) && self.condemned.read().as_ref().is_some_and(|c| c.contains(id))
    }

    /// Append `id` (caller holds the gate, shared or exclusive).
    pub(crate) fn push(&self, id: ObjectId) {
        let mut s = self.log[shard_of(&id)].0.lock();
        s.pushed += 1;
        if s.seen.insert(id) {
            s.ids.push(id);
        }
    }

    /// Log a root published while a cycle may be running (new head, new pin).
    pub(crate) fn log_root(&self, id: ObjectId) {
        if self.is_active() && !id.is_null() {
            let _g = self.gate_shared();
            self.push(id);
        }
    }

    /// Log a freshly written record during a cycle (its children get traced).
    #[inline]
    pub(crate) fn log_new(&self, id: ObjectId) {
        if self.is_active() {
            let _g = self.gate_shared();
            self.push(id);
        }
    }

    /// Start a cycle: from now on every write and published head is logged.
    pub(crate) fn activate(&self) -> ActiveGuard<'_> {
        self.active.store(true, Ordering::SeqCst);
        ActiveGuard(self)
    }

    /// After a watermark is recorded: dedup hits on slots below `n` are logged.
    pub(crate) fn set_old_slots(&self, n: u32) {
        self.old_slots.fetch_max(n, Ordering::SeqCst);
    }

    /// Entries appended since `cur` (everything, for a default cursor or a
    /// shard that was drained meanwhile). Does not remove anything.
    pub(crate) fn read_since(&self, cur: &mut LogCursor) -> Vec<ObjectId> {
        cur.pos.resize(SHARDS, (0, 0));
        let mut out = Vec::new();
        for (i, sh) in self.log.iter().enumerate() {
            let s = sh.0.lock();
            let (epoch, pos) = cur.pos[i];
            let from = if epoch == s.epoch && pos <= s.ids.len() { pos } else { 0 };
            out.extend_from_slice(&s.ids[from..]);
            cur.pos[i] = (s.epoch, s.ids.len());
        }
        out
    }

    /// Empty the log (the finalize, under the exclusive gate): O(shards),
    /// whatever the log holds; each shard's buffers are moved out, not
    /// copied. Concatenate and free the result **after** releasing the gate
    /// ([`TakenLog::into_ids`]).
    pub(crate) fn take(&self, _gate: &GateExclusive<'_>) -> TakenLog {
        let mut shards = Vec::with_capacity(SHARDS);
        for sh in &self.log {
            let mut s = sh.0.lock();
            let ids = std::mem::take(&mut s.ids);
            let seen = std::mem::take(&mut s.seen);
            s.epoch += 1;
            shards.push((ids, seen));
        }
        TakenLog(shards)
    }

    /// Remove and return every entry ([`GcHooks::take`] + [`TakenLog::into_ids`]).
    #[cfg(test)]
    pub(crate) fn drain(&self) -> Vec<ObjectId> {
        let gate = self.gate_exclusive();
        let taken = self.take(&gate);
        drop(gate);
        taken.into_ids()
    }

    /// Entries currently held (diagnostics).
    pub(crate) fn len(&self) -> usize {
        self.log.iter().map(|s| s.0.lock().ids.len()).sum()
    }

    /// Total pushes since open (diagnostics).
    pub(crate) fn logged_total(&self) -> u64 {
        self.log.iter().map(|s| s.0.lock().pushed).sum()
    }
}

/// The barrier log as [`GcHooks::take`] moved it out, per shard.
pub(crate) struct TakenLog(Vec<(Vec<ObjectId>, HashSet<ObjectId, IdBuildHasher>)>);

impl TakenLog {
    /// Every id (distinct), freeing the per-shard sets. O(entries): call it
    /// outside the gate.
    pub(crate) fn into_ids(self) -> Vec<ObjectId> {
        let mut out = Vec::with_capacity(self.0.iter().map(|s| s.0.len()).sum());
        for (ids, seen) in self.0 {
            out.extend_from_slice(&ids);
            drop(seen);
        }
        out
    }
}

/// The installed condemned filter; removed when dropped.
#[must_use = "the filter is removed when the guard is dropped"]
pub(crate) struct FilterGuard<'a>(&'a GcHooks);

impl Drop for FilterGuard<'_> {
    fn drop(&mut self) {
        self.0.filtering.store(false, Ordering::SeqCst);
        *self.0.condemned.write() = None;
    }
}

fn shard_of(id: &ObjectId) -> usize {
    id.0[0] as usize % SHARDS // ids are uniformly distributed (BLAKE3)
}

/// Deactivates the barrier when dropped.
pub(crate) struct ActiveGuard<'a>(&'a GcHooks);

impl Drop for ActiveGuard<'_> {
    fn drop(&mut self) {
        self.0.active.store(false, Ordering::SeqCst);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(i: u32) -> ObjectId {
        let mut b = [0u8; 32];
        b[..4].copy_from_slice(&i.to_le_bytes());
        ObjectId(b)
    }

    #[test]
    fn logging_rules() {
        let h = GcHooks::new(3);
        assert!(h.hit_needs_log(0) && h.hit_needs_log(2), "old slots are logged outside a cycle");
        assert!(!h.hit_needs_log(3), "young slots are not");
        h.log_new(id(1));
        h.log_root(id(2));
        assert_eq!(h.len(), 0, "inactive: new records and heads are not logged");
        {
            let _a = h.activate();
            assert!(h.hit_needs_log(99));
            h.log_new(id(1));
            h.log_root(id(2));
            h.log_root(ObjectId::NULL);
        }
        assert!(!h.is_active());
        assert_eq!(h.len(), 2);
        h.set_old_slots(10);
        h.set_old_slots(5);
        assert!(h.hit_needs_log(9), "old_slots never shrinks");
    }

    #[test]
    fn the_condemned_filter_is_removed_even_on_unwind() {
        let h = GcHooks::new(0);
        let ids: Arc<CondemnedSet> = Arc::new([id(1)].into_iter().collect());
        let gate = h.gate_exclusive();
        let guard = h.install_condemned(&gate, ids.clone());
        drop(gate);
        assert!(h.is_condemned(&id(1)) && !h.is_condemned(&id(2)));
        drop(guard);
        assert!(!h.is_condemned(&id(1)));
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let gate = h.gate_exclusive();
            let _guard = h.install_condemned(&gate, ids.clone());
            drop(gate);
            assert!(h.is_condemned(&id(1)));
            panic!("finalize failed half way");
        }));
        assert!(r.is_err());
        assert!(!h.is_condemned(&id(1)), "a panic left the filter on");
        assert!(h.condemned.read().is_none());
    }

    #[test]
    fn cursor_reads_only_new_entries_and_the_log_is_deduplicated() {
        let h = GcHooks::new(0);
        let mut cur = LogCursor::default();
        for i in 0..100 {
            h.push(id(i));
        }
        assert_eq!(h.read_since(&mut cur).len(), 100);
        assert!(h.read_since(&mut cur).is_empty());
        h.push(id(5000));
        assert_eq!(h.read_since(&mut cur), vec![id(5000)]);
        for _ in 0..10_000 {
            h.push(id(16));
        }
        assert!(h.read_since(&mut cur).is_empty(), "duplicates are not stored");
        assert_eq!((h.len(), h.logged_total()), (101, 10_101));
        let all = h.drain();
        assert_eq!(all.len(), 101);
        assert_eq!(h.len(), 0);
        h.push(id(16));
        assert_eq!(h.len(), 1, "a drained id is logged again");
        h.drain();
        assert!(h.read_since(&mut cur).is_empty());
        h.push(id(7));
        assert_eq!(h.read_since(&mut cur), vec![id(7)], "drain bumps the epoch");
    }
}
