//! Garbage collection for the object store (`docs/VCS_GC_PLAN.md`).
//!
//! A cycle ([`Repo::gc`]) is a concurrent generational mark–sweep–repack:
//!
//! 1. compact the op log (retention, M2), record a generation watermark
//!    (rotating pooled writers) and activate the write barrier;
//! 2. snapshot the index, collect roots, mark concurrently with writers, then
//!    **finalize** under the exclusive `gc_gate`: mark the barrier log and the
//!    pins to a fixpoint, remove the condemned ids from the index and the
//!    changeset cache, drain the log;
//! 3. repack the chosen sealed segments, relocate, checkpoint, retire the old
//!    segments into `objects/cruft/`, expire old cruft, release stale
//!    checkout caches (`sweep`).
//!
//! * `snapshot`: flat SoA copy of the live index (sorted ids, locations,
//!   young / unsealed bitsets from the store's generation view).
//! * `mark`: level-synchronous rayon frontier over trees and changesets
//!   with an atomic mark bitset; blobs are leaves. Resumable, so the
//!   finalize step can mark the barrier log on top.
//! * `edges` (M5): persisted per-segment edge sidecars, so a mark decodes
//!   only segments that have none yet (built by sweeps).
//! * `incremental` (M5): seeds a mark with the previous cycle's durable-root
//!   closure (soundness argument in the module docs).
//! * `roots`: R1 heads, R2 op log, R3 workspace state, R5 pins, R6 hook.
//! * `barrier`: `gc_gate` and the barrier log (R4).
//! * `sweep`: segment selection, repack, retire, cruft expiry and recovery,
//!   checkout-cache release.
//! * `fsck`: mark + read and re-hash every reachable object.

pub(crate) mod barrier;
mod edges;
mod fsck;
mod incremental;
mod mark;
mod roots;
mod snapshot;
mod sweep;

use crate::error::{Result, VcsError};
use crate::id::{ObjectId, ObjectKind};
use crate::repo::Repo;
use crate::store::GenView;
use barrier::LogCursor;
use edges::EdgeIndex;
use incremental::PrevMark;
use mark::{Marker, Root};
use parking_lot::Mutex;
use snapshot::{BitSet, ObjIdx};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

pub use mlc_protocol::{FsckReport, GcReport};

/// Extra GC roots supplied by the embedder (R6), e.g. chat-referenced
/// changesets. The daemon does not use it (plan §5 Q2).
pub type ExtraRoots = Arc<dyn Fn() -> Vec<ObjectId> + Send + Sync>;

/// Default [`GcOptions::cruft_ttl`]: 24 hours (plan §5 Q3).
pub const DEFAULT_CRUFT_TTL: Duration = Duration::from_secs(24 * 60 * 60);

/// Options of one [`Repo::gc`] cycle.
#[derive(Clone)]
pub struct GcOptions {
    /// Only report what would be collected (default **true**: nothing is
    /// deleted unless asked; see [`GcOptions::sweep`]).
    pub dry_run: bool,
    /// Repack every sealed segment, ignoring the live-ratio threshold.
    pub aggressive: bool,
    /// Op-log retention used when the cycle compacts the op log; `None` =
    /// [`crate::RepoOptions::oplog_retention`]. A dry run never compacts.
    pub oplog_retention: Option<Duration>,
    /// Retired segments in `objects/cruft/` older than this are deleted
    /// (default 24 h). Until then [`Repo::gc_recover`] can bring objects back.
    pub cruft_ttl: Duration,
    /// Optional external roots (R6).
    pub extra_roots: Option<ExtraRoots>,
    /// The clock for op-log retention, cruft expiry and checkout-cache aging
    /// (`None` = now). Tests and tools use it to age data deterministically.
    pub now: Option<SystemTime>,
    /// Runs between the concurrent mark and the finalize step (race tests).
    #[cfg(test)]
    pub(crate) before_finalize: Option<Arc<dyn Fn() + Send + Sync>>,
    /// Fault injection: called after each sweep step; `true` aborts the
    /// cycle right there (the on-disk state is what a crash would leave).
    #[cfg(test)]
    pub(crate) fault: Option<Arc<dyn Fn(Step) -> bool + Send + Sync>>,
    /// Neither use nor build edge sidecars (benchmarks, oracles).
    #[cfg(test)]
    pub(crate) no_edges: bool,
    /// Never seed the mark with the previous cycle's (oracles).
    #[cfg(test)]
    pub(crate) full_mark: bool,
    /// Skip the check of every seeded mark against a full one (benchmarks).
    #[cfg(test)]
    pub(crate) no_oracle: bool,
}

impl Default for GcOptions {
    fn default() -> Self {
        GcOptions {
            dry_run: true,
            aggressive: false,
            oplog_retention: None,
            cruft_ttl: DEFAULT_CRUFT_TTL,
            extra_roots: None,
            now: None,
            #[cfg(test)]
            before_finalize: None,
            #[cfg(test)]
            fault: None,
            #[cfg(test)]
            no_edges: false,
            #[cfg(test)]
            full_mark: false,
            #[cfg(test)]
            no_oracle: false,
        }
    }
}

impl GcOptions {
    /// A dry run (the default).
    pub fn dry_run() -> Self {
        Self::default()
    }

    /// A real cycle: condemned objects leave the index and repacked segments
    /// move to `objects/cruft/`.
    pub fn sweep() -> Self {
        GcOptions { dry_run: false, ..Self::default() }
    }

    fn now(&self) -> SystemTime {
        self.now.unwrap_or_else(SystemTime::now)
    }

    fn use_edges(&self) -> bool {
        #[cfg(test)]
        return !self.no_edges;
        #[cfg(not(test))]
        true
    }

    fn may_seed(&self) -> bool {
        #[cfg(test)]
        if self.full_mark {
            return false;
        }
        !self.aggressive
    }
}

impl std::fmt::Debug for GcOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GcOptions")
            .field("dry_run", &self.dry_run)
            .field("aggressive", &self.aggressive)
            .field("oplog_retention", &self.oplog_retention)
            .field("cruft_ttl", &self.cruft_ttl)
            .field("extra_roots", &self.extra_roots.as_ref().map(|_| "<fn>"))
            .field("now", &self.now)
            .finish()
    }
}

/// Points of a sweep after which a test fault may abort it (plan §2.5).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Step {
    /// Condemned ids left the index (step 2).
    Finalized,
    /// Repack outputs written, fsynced, renamed and registered (step 4).
    Repacked,
    /// Index entries point at the copies (step 5).
    Relocated,
    /// Index checkpoint without the source segments (step 6).
    Checkpointed,
    /// The first source segment moved into `cruft/` (inside step 7).
    RetiredOne,
    /// Every source segment retired (step 7).
    Retired,
    /// Old cruft deleted (step 8).
    Expired,
}

/// Abort here if a test fault asks to.
#[inline]
fn fault(opts: &GcOptions, step: Step) -> Result<()> {
    #[cfg(test)]
    if let Some(f) = &opts.fault
        && f(step)
    {
        return Err(VcsError::Other(format!("gc: injected fault after {step:?}")));
    }
    let _ = (opts, step);
    Ok(())
}

// ───────────────────────────── per-repo GC state ─────────────────────────────

/// GC state shared by every handle of one open repository (`repo::Inner::gc`).
/// `gc_gate` and the barrier log live in the object store
/// ([`barrier::GcHooks`]) because `put` needs them.
#[derive(Default)]
pub(crate) struct GcState {
    /// Single flight: one gc / fsck / recover at a time per repository.
    flight: Mutex<()>,
    /// Pinned ids (R5) → pin count.
    pins: Mutex<HashMap<ObjectId, usize>>,
    /// The durable-root closure of the last successful cycle (incremental
    /// mark, M5). Taken by every cycle; put back only by one that succeeds.
    prev: Mutex<Option<PrevMark>>,
    /// The barrier log drained by the last sweep's finalize, marked again by
    /// the next cycle. A write that dedup-hit an old object while a cycle was
    /// marking may still be in flight after that cycle's finalize: the entry
    /// must protect one more cycle (after that, `WriteTicket` takes over).
    carry: Mutex<Vec<ObjectId>>,
    /// How each mark started, and its decode / sidecar counts (tests).
    #[cfg(test)]
    pub(crate) marks: Mutex<Vec<(MarkMode, u64, u64)>>,
}

impl GcState {
    fn pinned(&self) -> Vec<ObjectId> {
        self.pins.lock().keys().copied().collect()
    }
}

/// Keeps an object (and everything it reaches) alive while held (R5).
/// Pins are reference counted: the id stays pinned until every guard for it is
/// dropped.
#[must_use = "the pin is released when the guard is dropped"]
pub struct PinGuard {
    state: Arc<GcState>,
    id: ObjectId,
}

impl PinGuard {
    pub fn id(&self) -> ObjectId {
        self.id
    }
}

impl std::fmt::Debug for PinGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("PinGuard").field(&self.id).finish()
    }
}

impl Drop for PinGuard {
    fn drop(&mut self) {
        let mut pins = self.state.pins.lock();
        if let Some(n) = pins.get_mut(&self.id) {
            *n -= 1;
            if *n == 0 {
                pins.remove(&self.id);
            }
        }
    }
}

// ───────────────────────────── one cycle's mark ─────────────────────────────

/// Snapshot + mark (+ finalize) of one cycle.
pub(crate) struct CycleMark {
    pub(crate) snap: snapshot::Snapshot,
    pub(crate) out: mark::MarkOutcome,
    /// Condemned snapshot objects (sorted). In a sweep: removed from the index.
    pub(crate) condemned: Vec<ObjIdx>,
    /// Same as a bitset over the snapshot.
    pub(crate) condemned_bits: BitSet,
    /// Snapshot + root collection + mark + finalize.
    pub(crate) mark_ms: u64,
    /// The edge sidecars the mark used (a sweep writes its repack outputs'
    /// sidecars from them).
    pub(crate) edges: EdgeIndex,
    /// The durable-root closure (`D_k`, see `incremental`), if it may seed
    /// the next cycle, with the durable roots and the seeded-cycle streak.
    durable: Option<(BitSet, incremental::RootSet, u32)>,
    /// How the mark started (diagnostics, tests).
    pub(crate) mode: MarkMode,
}

/// How a cycle's mark started.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MarkMode {
    /// Seeded with the previous cycle's durable-root closure.
    Incremental,
    /// From scratch, and why.
    Full(&'static str),
}

impl CycleMark {
    pub(crate) fn condemned_bytes(&self) -> u64 {
        self.condemned.iter().map(|&i| self.snap.record_bytes(i)).sum()
    }

    /// Keep this cycle's durable-root closure for the next one (incremental
    /// mark), if it may seed one. `loc_of(i)`: where member `i` lives now
    /// (`None`: give up). Call only once the cycle has succeeded.
    pub(crate) fn save_prev(&self, repo: &Repo, loc_of: impl Fn(ObjIdx) -> Option<(u32, u64)>) {
        let Some((bits, roots, streak)) = &self.durable else { return };
        let names = repo.store().live_segments();
        let prev = PrevMark::capture(roots.clone(), &self.snap, bits, &names, *streak, loc_of);
        if prev.is_none() {
            tracing::debug!("gc: this cycle's mark cannot seed the next one");
        }
        *repo.inner.gc.prev.lock() = prev;
    }

    /// [`CycleMark::save_prev`] when nothing moved (dry runs).
    fn save_prev_in_place(&self, repo: &Repo) {
        self.save_prev(repo, |i| self.snap.loc.get(i as usize).map(|l| (l.seg, l.off)));
    }
}

fn as_roots(ids: impl IntoIterator<Item = ObjectId>) -> Vec<Root> {
    ids.into_iter().map(|id| Root { id, kind: None }).collect()
}

/// Plan §2.5 steps 1–2. `view` is the generation the cycle compares against
/// (a sweep's `seal_generation`, a dry run's `gen_preview`).
///
/// 1. Activate the barrier, snapshot the index, collect roots (snapshot
///    first: see `roots`), mark concurrently with writers; kept objects
///    (young, unsealed) are traced too.
/// 2. Mark the barrier log (R4) without the gate, then **finalize** under the
///    exclusive `gc_gate`: mark what was logged meanwhile plus the pins to a
///    fixpoint and compute `condemned = sealed ∧ ¬young ∧ ¬marked`. A sweep
///    then removes the condemned ids from the index and the changeset cache
///    and drains the log before releasing the gate: a later dedup hit misses
///    and writes a fresh copy. A dry run only reads the log (its entries must
///    still protect the next real cycle).
///
/// Fails, keeping everything, if a reachable object cannot be read.
fn mark_cycle(repo: &Repo, opts: &GcOptions, view: &GenView, sweep: bool) -> Result<CycleMark> {
    let t = Instant::now();
    let store = repo.store();
    // Whatever happens below, a failed cycle leaves no previous mark behind.
    let prev = repo.inner.gc.prev.lock().take();
    let hooks = store.gc_hooks().clone();
    let active = hooks.activate();
    let snap = snapshot::Snapshot::build_with(store, view);
    let edges = load_edges(store, &snap, view, opts, sweep);
    // Durable roots only (R1–R3, R6): their closure may seed the next cycle.
    // Pins are transient and marked right after.
    let roots = roots::collect(repo, Vec::new(), opts.extra_roots.as_deref())?;
    let durable_roots = incremental::root_set(&roots.roots);
    let mut m = Marker::new(store, &snap, false, Some(&edges));
    let (mode, streak) = seed(&mut m, &snap, prev, &durable_roots, opts, store);
    m.run(&roots.roots);
    #[cfg(test)]
    if mode == MarkMode::Incremental && !opts.no_oracle {
        oracle_full_mark(store, &snap, &edges, &roots.roots, m.bits());
    }
    let durable = m.closed_in_snapshot().then(|| (m.bits().to_bitset(snap.len()), durable_roots, streak));
    m.run(&as_roots(repo.inner.gc.pinned()));
    m.run_kept();
    let mut cur = LogCursor::default();
    let logged = hooks.read_since(&mut cur);
    m.run(&as_roots(logged.iter().copied()));
    // Not touched elsewhere: only a cycle (single flight) replaces it.
    let carried = repo.inner.gc.carry.lock().clone();
    m.run(&as_roots(carried.iter().copied()));
    #[cfg(test)]
    if let Some(f) = &opts.before_finalize {
        f();
    }
    let (out, condemned, late) = {
        let _gate = hooks.gate_exclusive();
        let mut late = hooks.read_since(&mut cur);
        late.extend(repo.inner.gc.pinned());
        m.run(&as_roots(late.iter().copied()));
        let out = m.finish();
        if let Some((id, why)) = out.problems.first() {
            // We cannot know what an unreadable object references: keep everything.
            return Err(VcsError::Corrupt(format!(
                "gc aborted: {} reachable object(s) could not be traced (first: {id}: {why}); run fsck",
                out.problems.len()
            )));
        }
        // A multi-step write that started two or more generations ago may
        // hold unpublished objects that are old by now (stored before the
        // previous watermark) or whose barrier entries were drained by an
        // earlier finalize. Nobody knows which: condemn nothing this cycle
        // (and keep the log). New tickets started under the gate cannot be
        // that old, and tickets ending meanwhile only make this conservative.
        let cycle = if sweep { view.generation } else { view.generation + 1 };
        let writer = store.oldest_write_ticket().filter(|&g| g + 2 <= cycle);
        if let Some(g) = writer {
            tracing::warn!(
                "gc cycle {cycle}: a write started in generation {g} is still in flight; condemning nothing this cycle"
            );
        }
        let mut condemned: Vec<ObjIdx> = if writer.is_some() {
            Vec::new()
        } else {
            (0..snap.len() as ObjIdx).filter(|&i| !out.bits.get(i) && snap.condemnable(i)).collect()
        };
        if sweep && writer.is_none() {
            // An entry that moved since the snapshot (never expected) stays.
            condemned.retain(|&i| store.remove_condemned(snap.id(i), &snap.loc[i as usize]));
            let changesets = condemned
                .iter()
                .filter(|&&i| snap.kind(i) == Some(ObjectKind::Changeset))
                .map(|&i| *snap.id(i));
            repo.purge_cached_changesets(changesets);
            // Everything logged so far was marked above; later entries belong
            // to the next cycle. The drained ones are marked once more by the
            // next cycle (`GcState::carry`), then dropped.
            *repo.inner.gc.carry.lock() = hooks.drain();
        }
        (out, condemned, late.len())
    };
    drop(active);
    let mut condemned_bits = BitSet::new(snap.len());
    for &i in &condemned {
        condemned_bits.set(i as usize);
    }
    let mark_ms = t.elapsed().as_millis() as u64;
    let (sidecars, _, _) = edges.stats();
    #[cfg(test)]
    repo.inner.gc.marks.lock().push((mode, out.decoded, out.via_edges));
    tracing::debug!(
        "gc mark ({mode:?}): generation {}, {} roots ({:?}), barrier log {} + {late} late ({} held, {} logged since open), \
         {} objects ({} young, {} unsealed), {} marked, {} condemned, {} new, {} missing, {} levels, \
         {} decoded, {} via {sidecars} sidecars, {mark_ms} ms",
        view.generation,
        roots.roots.len(),
        roots.stats,
        logged.len(),
        hooks.len(),
        hooks.logged_total(),
        snap.len(),
        snap.young.count(),
        snap.unsealed.count(),
        out.marked,
        condemned.len(),
        out.new_objects,
        out.missing.len(),
        out.levels,
        out.decoded,
        out.via_edges,
    );
    Ok(CycleMark { snap, out, condemned, condemned_bits, mark_ms, edges, durable, mode })
}

/// The edge sidecars for this cycle's mark. A sweep first removes orphaned
/// sidecars and builds the missing ones of every sealed segment (decoding
/// them once, in parallel); a dry run only uses what exists.
fn load_edges(store: &crate::store::ObjectStore, snap: &snapshot::Snapshot, view: &GenView, opts: &GcOptions, sweep: bool) -> EdgeIndex {
    if !opts.use_edges() {
        return EdgeIndex::default();
    }
    if sweep {
        edges::remove_orphans(store);
    }
    let mut index = EdgeIndex::load(store);
    if sweep {
        let sealed: Vec<u32> =
            store.live_segments().into_iter().map(|(s, _)| s).filter(|&s| view.is_sealed(s)).collect();
        let t = Instant::now();
        let n = edges::build_missing(store, snap, &mut index, &sealed);
        if n > 0 {
            tracing::debug!("gc: built {n} edge sidecar(s) in {:?}", t.elapsed());
        }
    }
    index
}

/// Seed `m` with the previous cycle's durable-root closure when that is
/// exact (see `incremental`), else leave it empty (a full mark).
fn seed(
    m: &mut Marker<'_>,
    snap: &snapshot::Snapshot,
    prev: Option<PrevMark>,
    roots: &incremental::RootSet,
    opts: &GcOptions,
    store: &crate::store::ObjectStore,
) -> (MarkMode, u32) {
    let Some(prev) = prev else { return (MarkMode::Full("no previous mark"), 0) };
    if !opts.may_seed() {
        return (MarkMode::Full("asked for"), 0);
    }
    if prev.streak >= incremental::MAX_STREAK {
        return (MarkMode::Full("periodic"), 0);
    }
    let removed = prev.removed_roots(roots);
    if !removed.is_empty() {
        let starts: Vec<ObjectId> = roots.iter().copied().collect();
        if !m.cs_ancestors_cover(&starts, &removed) {
            return (MarkMode::Full("roots went away"), 0);
        }
    }
    match prev.seed(snap, &store.live_segments()) {
        Some(bits) => {
            tracing::debug!(
                "gc: mark seeded with {} objects ({} roots went away, all still reachable)",
                prev.len(),
                removed.len()
            );
            m.seed_with(bits);
            (MarkMode::Incremental, prev.streak + 1)
        }
        None => (MarkMode::Full("previous mark does not match the index"), 0),
    }
}

/// Test oracle: a seeded mark of the durable roots must equal a full one
/// (Claim 2 of `incremental`; Claim 1 alone would only give a superset).
#[cfg(test)]
fn oracle_full_mark(
    store: &crate::store::ObjectStore,
    snap: &snapshot::Snapshot,
    edges: &EdgeIndex,
    roots: &[Root],
    seeded: &mark::MarkBits,
) {
    let mut full = Marker::new(store, snap, false, Some(edges));
    full.run(roots);
    let (a, b) = (seeded.to_bitset(snap.len()), full.bits().to_bitset(snap.len()));
    let extra: Vec<ObjectId> = a.ones().filter(|&i| !b.get(i)).take(5).map(|i| *snap.id(i as ObjIdx)).collect();
    let lost: Vec<ObjectId> = b.ones().filter(|&i| !a.get(i)).take(5).map(|i| *snap.id(i as ObjIdx)).collect();
    assert!(lost.is_empty(), "incremental mark missed reachable objects (unsafe): {lost:?}");
    assert!(extra.is_empty(), "incremental mark retained unreachable objects (inexact): {extra:?}");
}

impl Repo {
    /// Run one garbage-collection cycle. Blocking and single-flight per
    /// repository (a concurrent call waits).
    ///
    /// A **sweep** (`dry_run: false`, [`GcOptions::sweep`]) compacts the op
    /// log, marks, removes unreachable objects (`condemned`: in sealed
    /// segments, below the previous generation watermark and unreachable
    /// from every root including the barrier log) from the index, repacks
    /// the chosen segments, moves them to `objects/cruft/` (recoverable with
    /// [`Repo::gc_recover`] for [`GcOptions::cruft_ttl`]), deletes expired
    /// cruft and releases unused checkout caches. A **dry run** computes the
    /// same report without changing anything (no op-log compaction, the
    /// latest watermark instead of a new one).
    ///
    /// Report: `bytes_freed` = segment bytes of the condemned records;
    /// `segments_in` / `segments_out` = segments retired / written by the
    /// repack (dry run: that would be); `cruft_bytes` = bytes in `cruft/`
    /// after expiry (dry run: now); `checkout_bytes_freed` = checkout caches
    /// released (dry run: that would be); `cycle` = the generation of this
    /// cycle. Fails, keeping everything, if a reachable object cannot be
    /// read.
    pub fn gc(&self, opts: &GcOptions) -> Result<GcReport> {
        let _flight = self.inner.gc.flight.lock();
        let t = Instant::now();
        if !opts.dry_run {
            return sweep::run(self, opts, t);
        }
        let view = self.store().gen_preview();
        let cm = mark_cycle(self, opts, &view, false)?;
        cm.save_prev_in_place(self);
        let plan = sweep::plan_repack(self.store(), &cm.snap, &view, &cm.condemned_bits, opts.aggressive);
        let now = opts.now();
        let checkout_bytes_freed = sweep::release_checkouts(self, view.prev_sealed_ms, now, true);
        Ok(GcReport {
            cycle: view.generation + 1,
            dry_run: true,
            objects: cm.snap.len() as u64,
            marked: cm.out.marked,
            condemned: cm.condemned.len() as u64,
            missing: cm.out.missing.len() as u64,
            segments_in: plan.picks.len() as u32,
            segments_out: plan.shards.len() as u32,
            bytes_freed: cm.condemned_bytes(),
            cruft_bytes: sweep::cruft_bytes(self.store().dir()),
            oplog_compacted: 0,
            checkout_bytes_freed,
            mark_ms: cm.mark_ms,
            total_ms: t.elapsed().as_millis() as u64,
        })
    }

    /// The objects a gc cycle with `opts` would condemn right now (sorted).
    /// Diagnostic companion of a dry run; `opts.dry_run` is ignored and
    /// nothing is changed.
    pub fn gc_candidates(&self, opts: &GcOptions) -> Result<Vec<ObjectId>> {
        let _flight = self.inner.gc.flight.lock();
        let cm = mark_cycle(self, opts, &self.store().gen_preview(), false)?;
        cm.save_prev_in_place(self);
        Ok(cm.condemned.iter().map(|&i| *cm.snap.id(i)).collect())
    }

    /// Bring a collected object back from `objects/cruft/` (or from a
    /// segment that still holds its unindexed record), together with every
    /// object it references that is gone too (a changeset's tree, its parents,
    /// ...). Each record's content is verified against its id and re-appended
    /// through a normal write session, so it is live and indexed again.
    /// Returns the number of objects re-added (0: `id` was still live).
    /// `NotFound` if no copy of `id` is left (cruft expired).
    ///
    /// Recovered objects are young: reference them (branch, reset, pin) before
    /// the next-but-one gc cycle, or they are collected again.
    pub fn gc_recover(&self, id: ObjectId) -> Result<usize> {
        let _flight = self.inner.gc.flight.lock();
        sweep::recover(self, id)
    }

    /// Mark from the roots (heads, op log, workspaces, pins) and read + verify
    /// (BLAKE3 matches the id) every reachable object. Referenced-but-absent
    /// ids go to `missing`; unreadable, mismatching or wrongly-typed objects
    /// (the referrer, for a kind mismatch) go to `corrupt`. Read-only.
    pub fn fsck(&self) -> Result<FsckReport> {
        let _flight = self.inner.gc.flight.lock();
        fsck::run(self, self.inner.gc.pinned())
    }

    /// Pin `id` (and everything it reaches) against collection until the
    /// guard is dropped (R5). For long in-process operations that hold ids no
    /// root covers yet. A pin taken while a cycle runs is also logged in the
    /// barrier, so the cycle keeps it even though it already collected roots.
    pub fn pin(&self, id: ObjectId) -> PinGuard {
        let state = self.inner.gc.clone();
        *state.pins.lock().entry(id).or_insert(0) += 1;
        self.store().gc_hooks().log_root(id);
        PinGuard { state, id }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::id::ObjectKind;
    use crate::object::{Changeset, EntryKind, Tree, TreeEntry};
    use crate::repo::RepoOptions;
    use mlc_protocol::{Author, ChangesetId};
    use std::collections::BTreeSet;
    use std::path::{Path, PathBuf};
    use std::time::Instant;

    fn open(dir: &Path) -> Repo {
        Repo::open_with(dir, RepoOptions { fsync: false, ..Default::default() }).unwrap()
    }

    /// Drop every handle and open again: everything stored becomes old.
    fn reopen(repo: Repo) -> Repo {
        let dir = repo.dir().to_path_buf();
        drop(repo);
        open(&dir)
    }

    fn tree(repo: &Repo, entries: &[(&str, EntryKind, ObjectId)]) -> ObjectId {
        let entries = entries
            .iter()
            .map(|(n, k, h)| TreeEntry { name: n.to_string(), kind: *k, hash: *h, exec: false })
            .collect();
        repo.store().put(ObjectKind::Tree, &Tree { entries }.encode()).unwrap()
    }

    fn cs(repo: &Repo, tree: ObjectId) -> ChangesetId {
        let c = Changeset {
            parents: vec![],
            tree,
            author: "human".into(),
            branch: "x".into(),
            message: "m".into(),
            time_ms: 1,
            generation: 1,
            files_changed: 0,
            conflicts: vec![],
        };
        repo.store().put(ObjectKind::Changeset, &c.encode()).unwrap().into()
    }

    fn candidates(repo: &Repo, opts: &GcOptions) -> BTreeSet<ObjectId> {
        repo.gc_candidates(opts).unwrap().into_iter().collect()
    }

    fn hook(f: impl Fn() + Send + Sync + 'static) -> GcOptions {
        GcOptions { before_finalize: Some(Arc::new(f)), ..Default::default() }
    }

    const ORPHAN: &[u8] = b"orphan blob";

    /// A small history plus an orphan blob and tree, all made old by a reopen.
    fn setup(dir: &Path) -> (Repo, ObjectId, ObjectId) {
        let repo = open(dir);
        repo.create_empty_branch("main", None).unwrap();
        repo.commit_files("main", &[("a.txt".into(), Some(b"a\n".to_vec()))], Author::Human, "c").unwrap();
        let x = repo.store().put(ObjectKind::Blob, ORPHAN).unwrap();
        let t = tree(&repo, &[("x", EntryKind::File, x)]);
        let repo = reopen(repo);
        assert_eq!(candidates(&repo, &GcOptions::default()), BTreeSet::from([x, t]));
        (repo, x, t)
    }

    #[test]
    fn race_a_dedup_hit_during_mark_ends_live() {
        let d = tempfile::tempdir().unwrap();
        let (repo, x, t) = setup(d.path());
        let r = repo.clone();
        let opts = hook(move || {
            assert!(r.store().gc_hooks().is_active());
            assert_eq!(r.store().put(ObjectKind::Blob, ORPHAN).unwrap(), x);
        });
        assert_eq!(candidates(&repo, &opts), BTreeSet::from([t]), "the deduped blob is live");
        // A dry run only reads the log: the entry still protects the next cycle.
        assert_eq!(candidates(&repo, &GcOptions::default()), BTreeSet::from([t]));
    }

    #[test]
    fn a_dedup_hit_on_old_data_before_the_cycle_is_logged() {
        let d = tempfile::tempdir().unwrap();
        let (repo, x, t) = setup(d.path());
        assert!(!repo.store().gc_hooks().is_active());
        assert_eq!(repo.store().put(ObjectKind::Blob, ORPHAN).unwrap(), x);
        assert_eq!(candidates(&repo, &GcOptions::default()), BTreeSet::from([t]));
        assert!(repo.store().touch(&t));
        assert!(candidates(&repo, &GcOptions::default()).is_empty());
    }

    #[test]
    fn a_head_published_during_mark_is_traced() {
        // An unpublished changeset over an old orphan. While young it is kept
        // and traced (so the orphan it references is kept too) ...
        let d = tempfile::tempdir().unwrap();
        let (repo, x, t) = setup(d.path());
        repo.create_branch("late", "main", None).unwrap();
        let t2 = tree(&repo, &[("reused", EntryKind::File, x)]);
        let c2 = cs(&repo, t2);
        assert_eq!(candidates(&repo, &GcOptions::default()), BTreeSet::from([t]), "young: kept and traced");
        // ... once old it is a candidate, until it is published during the
        // mark: the barrier (touch + CAS) logged it and finalize traced it.
        let repo = reopen(repo);
        let c2o = ObjectId::from(c2);
        assert_eq!(candidates(&repo, &GcOptions::default()), BTreeSet::from([x, t, t2, c2o]));
        let r = repo.clone();
        let opts = hook(move || r.reset_branch("late", c2).unwrap());
        assert_eq!(candidates(&repo, &opts), BTreeSet::from([t]), "the CAS logged the head; finalize traced it");
    }

    #[test]
    fn a_record_written_during_mark_is_traced() {
        let d = tempfile::tempdir().unwrap();
        let (repo, x, t) = setup(d.path());
        let r = repo.clone();
        // A new tree reusing an old subtree by id (no put of the subtree).
        let opts = hook(move || {
            tree(&r, &[("sub", EntryKind::Dir, t)]);
        });
        assert!(candidates(&repo, &opts).is_empty(), "x and t reached through the new record");
        let _ = x;
    }

    #[test]
    fn a_pin_taken_during_mark_is_honoured() {
        let d = tempfile::tempdir().unwrap();
        let (repo, _x, t) = setup(d.path());
        let slot: Arc<Mutex<Option<PinGuard>>> = Default::default();
        let (r, s2) = (repo.clone(), slot.clone());
        let opts = hook(move || *s2.lock() = Some(r.pin(t)));
        assert!(candidates(&repo, &opts).is_empty());
        slot.lock().take();
        // The pin is gone, but its barrier entry protects one more (real) cycle.
        assert!(candidates(&repo, &GcOptions::default()).is_empty());
    }

    #[test]
    fn young_objects_need_one_full_generation() {
        let d = tempfile::tempdir().unwrap();
        let (repo, x, t) = setup(d.path());
        let y = repo.store().put(ObjectKind::Blob, b"young orphan").unwrap();
        assert_eq!(candidates(&repo, &GcOptions::default()), BTreeSet::from([x, t]));
        // A real cycle starting after this watermark may condemn y.
        repo.store().seal_generation().unwrap();
        assert_eq!(candidates(&repo, &GcOptions::default()), BTreeSet::from([x, t, y]));
        assert_eq!(repo.gc(&GcOptions::dry_run()).unwrap().cycle, 2);
        // A checked-out session's segment is never sealed.
        let mut w = repo.store().writer();
        let z = w.put(ObjectKind::Blob, b"session orphan").unwrap();
        repo.store().seal_generation().unwrap();
        repo.store().seal_generation().unwrap();
        assert!(!candidates(&repo, &GcOptions::default()).contains(&z));
        drop(w);
        assert!(candidates(&repo, &GcOptions::default()).contains(&z), "closed on return: sealed");
    }

    #[test]
    fn cs_cache_purge_and_touch_refuse_removed_changesets() {
        let d = tempfile::tempdir().unwrap();
        let (repo, _x, t) = setup(d.path());
        let c = cs(&repo, t);
        repo.load_changeset(&c).unwrap();
        repo.store().forget_for_test(&c.into()); // condemned + removed by a finalize
        assert!(repo.load_changeset(&c).is_ok(), "still cached: this is what the purge is for");
        assert_eq!(repo.purge_cached_changesets([ObjectId::from(c), t]), 1);
        assert!(repo.load_changeset(&c).is_err());
        repo.create_branch("b", "main", None).unwrap();
        assert!(matches!(repo.reset_branch("b", c), Err(VcsError::NotFound(_))));
        assert!(repo.resolve(&c.to_hex()).is_err());
        assert!(repo.merge_changeset(&c, "b", Author::Human, "m").is_err());
    }

    /// Every path that publishes an id it did not just write registers it
    /// with the barrier (`touch`) and refuses one the store no longer holds:
    /// `undo` (its target comes from an op-log entry that compaction may drop
    /// between the read and the CAS) and `create_branch` from a branch name
    /// (the source branch may move or go away meanwhile).
    #[test]
    fn undo_and_branching_refuse_collected_targets() {
        let d = tempfile::tempdir().unwrap();
        let repo = open(d.path());
        repo.create_empty_branch("main", None).unwrap();
        let a = commit(&repo, "main", "a.txt", "a");
        repo.create_empty_branch("other", None).unwrap();
        let b = commit(&repo, "other", "b.txt", "b");
        repo.reset_branch("main", b).unwrap(); // main: a -> b (unrelated)
        // `a` is collected (its entry aged out between undo's read and its CAS).
        repo.store().forget_for_test(&a.into());
        repo.purge_cached_changesets([ObjectId::from(a)]);
        let e = repo.undo("main").unwrap_err();
        assert!(e.is_not_found(), "{e}");
        assert_eq!(repo.head("main").unwrap(), b, "no head may point at a collected changeset");
        // A branch whose head is gone cannot be branched from by name either.
        repo.reset_branch("main", ChangesetId::NULL).unwrap();
        let c = commit(&repo, "main", "c.txt", "c");
        repo.store().forget_for_test(&c.into());
        repo.purge_cached_changesets([ObjectId::from(c)]);
        let e = repo.create_branch("copy", "main", None).unwrap_err();
        assert!(e.is_not_found(), "{e}");
        assert!(!repo.has_branch("copy"));
        // Old targets that still exist are logged: a cycle running now keeps them.
        let repo = reopen(repo);
        let before = repo.store().gc_hooks().len();
        repo.create_branch("copy", "other", None).unwrap();
        assert_eq!(repo.store().gc_hooks().len(), before + 1, "the source head was registered");
    }

    // ───────────── M5: edge sidecars and incremental mark ─────────────

    /// How the marks since the last call started: (mode, decoded, via sidecars).
    fn marks(repo: &Repo) -> Vec<(MarkMode, u64, u64)> {
        std::mem::take(&mut *repo.inner.gc.marks.lock())
    }

    fn last_mark(repo: &Repo) -> (MarkMode, u64, u64) {
        *marks(repo).last().expect("a mark ran")
    }

    /// What a mark from scratch that decodes everything condemns.
    fn oracle(repo: &Repo) -> BTreeSet<ObjectId> {
        let c = candidates(repo, &GcOptions { no_edges: true, full_mark: true, ..Default::default() });
        marks(repo);
        c
    }

    fn commit(repo: &Repo, branch: &str, path: &str, content: &str) -> ChangesetId {
        repo.commit_files(branch, &[(path.to_string(), Some(content.as_bytes().to_vec()))], Author::Human, "c").unwrap().id
    }

    fn sidecar_count(repo: &Repo) -> usize {
        std::fs::read_dir(edges::dir(repo.store().dir())).map(|rd| rd.count()).unwrap_or(0)
    }

    /// Full marks (no seed), so the decode counts mean something.
    fn full_dry() -> GcOptions {
        GcOptions { full_mark: true, ..Default::default() }
    }

    fn full_sweep() -> GcOptions {
        GcOptions { full_mark: true, ..GcOptions::sweep() }
    }

    #[test]
    fn sweeps_build_sidecars_and_later_marks_decode_only_new_segments() {
        let d = tempfile::tempdir().unwrap();
        let (repo, x, t) = setup(d.path());
        for i in 0..5 {
            commit(&repo, "main", &format!("d{i}/f.txt"), "x");
        }
        let repo = reopen(repo);
        let want = oracle(&repo);
        assert!(want.contains(&x) && want.contains(&t));
        // A dry run never writes a sidecar.
        repo.gc(&full_dry()).unwrap();
        assert_eq!(sidecar_count(&repo), 0);
        let (_, decoded, via) = last_mark(&repo);
        assert!(decoded > 0 && via == 0);
        // The first sweep builds every sealed segment's sidecar before it marks.
        let r = repo.gc(&full_sweep()).unwrap();
        assert_eq!(r.condemned as usize, want.len());
        let (_, decoded, via) = last_mark(&repo);
        assert_eq!(decoded, 0, "everything came from sidecars");
        assert!(via > 0);
        assert_eq!(sidecar_count(&repo), repo.store().live_segments().len());
        // New commits land in a pooled segment without a sidecar: only it is decoded.
        commit(&repo, "main", "new.txt", "new");
        let want = oracle(&repo);
        assert_eq!(candidates(&repo, &full_dry()), want);
        let (_, decoded, via) = last_mark(&repo);
        assert!(decoded > 0 && decoded <= 4, "the new changeset and its trees: {decoded}");
        assert!(via > 0);
        // Seeded, only the new commit is traced at all.
        repo.gc(&GcOptions::dry_run()).unwrap();
        let (mode, decoded, via) = last_mark(&repo);
        assert_eq!((mode, decoded, via), (MarkMode::Incremental, 0, 0), "oracle mark seeded this one: nothing new");
        // The next sweep seals it and builds its sidecar.
        repo.gc(&full_sweep()).unwrap();
        assert_eq!(last_mark(&repo).1, 0);
        assert_eq!(candidates(&repo, &GcOptions::default()), oracle(&repo));
        assert_eq!(sidecar_count(&repo), repo.store().live_segments().len());
    }

    #[test]
    fn damaged_or_missing_sidecars_fall_back_to_decoding_and_are_rebuilt() {
        let d = tempfile::tempdir().unwrap();
        let (repo, _x, _t) = setup(d.path());
        for i in 0..5 {
            commit(&repo, "main", &format!("d{i}/f.txt"), "x");
        }
        let repo = reopen(repo);
        repo.gc(&GcOptions::sweep()).unwrap();
        commit(&repo, "main", "more.txt", "more");
        repo.gc(&GcOptions::sweep()).unwrap();
        let want = oracle(&repo);
        let damage: [&dyn Fn(&Path); 2] = [
            &|p| {
                let mut b = std::fs::read(p).unwrap();
                let at = b.len() - 50;
                b[at] ^= 0x40;
                std::fs::write(p, &b).unwrap();
            },
            &|p| std::fs::remove_file(p).unwrap(),
        ];
        for (k, hurt) in damage.iter().enumerate() {
            let files: Vec<PathBuf> =
                std::fs::read_dir(edges::dir(repo.store().dir())).unwrap().map(|e| e.unwrap().path()).collect();
            assert!(!files.is_empty());
            for f in &files {
                hurt(f);
            }
            assert_eq!(candidates(&repo, &full_dry()), want, "damage {k}");
            let (_, decoded, via) = last_mark(&repo);
            assert!(decoded > 0 && via == 0, "damage {k}: decoded instead");
            repo.gc(&full_sweep()).unwrap();
            assert_eq!(last_mark(&repo).1, 0, "damage {k}: rebuilt before the mark");
            assert_eq!(sidecar_count(&repo), repo.store().live_segments().len());
            assert_eq!(candidates(&repo, &GcOptions::default()), oracle(&repo));
        }
    }

    #[test]
    fn incremental_mark_follows_the_roots() {
        use MarkMode::*;
        let d = tempfile::tempdir().unwrap();
        let repo = open(d.path());
        repo.create_empty_branch("main", None).unwrap();
        for i in 0..6 {
            commit(&repo, "main", &format!("m{}.txt", i % 3), &format!("main {i}"));
        }
        repo.create_branch("side", "main", None).unwrap();
        for i in 0..3 {
            commit(&repo, "side", "side.txt", &format!("side {i}"));
        }
        let repo = reopen(repo);
        let dry = |repo: &Repo| {
            let c = candidates(repo, &GcOptions::default());
            (last_mark(repo).0, c)
        };
        assert_eq!(dry(&repo).0, Full("no previous mark"));
        // Roots only grew: seeded (every seeded mark is checked against a full
        // one inside `mark_cycle`).
        commit(&repo, "main", "m9.txt", "later");
        let (mode, c) = dry(&repo);
        assert_eq!(mode, Incremental);
        assert_eq!(c, oracle(&repo));
        // Old op-log entries age out, but they name ancestors of today's heads:
        // still exact, still seeded.
        let later = SystemTime::now() + Duration::from_secs(40 * 86_400);
        assert!(repo.compact_oplog_with(later, Duration::ZERO, 1).unwrap() > 0);
        let (mode, c) = dry(&repo);
        assert_eq!(mode, Incremental);
        assert_eq!(c, oracle(&repo));
        // A deleted branch ages out: its head is no longer reachable, so a seed
        // would retain its history. Full mark, and the history is condemned.
        let side_head = repo.head("side").unwrap();
        repo.delete_branch("side").unwrap();
        assert_eq!(dry(&repo).0, Incremental, "still in the op log");
        repo.compact_oplog_with(later, Duration::ZERO, 1).unwrap();
        let (mode, c) = dry(&repo);
        assert_eq!(mode, Full("roots went away"));
        assert!(c.contains(&side_head.into()));
        assert_eq!(c, oracle(&repo));
        // Aggressive marks from scratch; a long seeded streak is broken periodically.
        repo.gc(&GcOptions { aggressive: true, ..Default::default() }).unwrap();
        assert_eq!(last_mark(&repo).0, Full("asked for"));
        for _ in 0..incremental::MAX_STREAK + 1 {
            repo.gc(&GcOptions::default()).unwrap();
        }
        let modes: Vec<MarkMode> = marks(&repo).into_iter().map(|m| m.0).collect();
        assert_eq!(modes.iter().filter(|m| **m == Full("periodic")).count(), 1, "{modes:?}");
        // A failed cycle (an undecodable reachable tree) leaves nothing to seed from.
        assert!(repo.inner.gc.prev.lock().is_some());
        let bad = repo.store().put(ObjectKind::Tree, b"\xc1 not a tree").unwrap();
        repo.create_branch("bad", "main", None).unwrap();
        repo.reset_branch("bad", cs(&repo, bad)).unwrap();
        assert!(matches!(repo.gc(&GcOptions::default()), Err(VcsError::Corrupt(_))));
        assert!(repo.inner.gc.prev.lock().is_none());
    }

    #[test]
    fn a_mark_that_reached_outside_the_snapshot_seeds_nothing() {
        // `main` references a blob that is not stored (a dangling reference).
        // If that mark seeded the next one, the blob, once written, would never
        // be traced (its referrer is seeded) and would be condemned while
        // reachable. Claim 1 (a) of `incremental`.
        let d = tempfile::tempdir().unwrap();
        let repo = open(d.path());
        repo.create_empty_branch("main", None).unwrap();
        let late = ObjectId::compute(ObjectKind::Blob, b"written later");
        let t = tree(&repo, &[("late", EntryKind::File, late)]);
        let c = cs(&repo, t);
        repo.reset_branch("main", c).unwrap();
        let repo = reopen(repo);
        let r = repo.gc(&GcOptions::sweep()).unwrap();
        assert_eq!(r.missing, 1);
        assert!(repo.inner.gc.prev.lock().is_none(), "not closed in the snapshot: nothing kept");
        assert_eq!(repo.store().put(ObjectKind::Blob, b"written later").unwrap(), late);
        for cycle in 0..4 {
            let r = repo.gc(&GcOptions::sweep()).unwrap();
            assert_eq!((r.missing, r.condemned), (0, 0), "cycle {cycle}");
            assert!(repo.store().contains(&late), "cycle {cycle}: reachable blob condemned");
        }
        let modes: Vec<MarkMode> = marks(&repo).into_iter().map(|m| m.0).collect();
        assert_eq!(modes[0], MarkMode::Full("no previous mark"));
        assert_eq!(modes[1], MarkMode::Full("no previous mark"));
        assert!(modes[2..].iter().all(|m| *m == MarkMode::Incremental), "{modes:?}");
        let f = repo.fsck().unwrap();
        assert!(f.missing.is_empty() && f.corrupt.is_empty());
    }

    /// M5 numbers: a dry-run mark of ~1.04M objects (1M files in a 4-level
    /// tree, then 5000 single-file commits) decoding everything, with
    /// sidecars, and seeded.
    /// `cargo test -p mlc-vcs --release --lib bench_mark_1m -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn bench_mark_1m_objects() {
        let d = tempfile::tempdir().unwrap();
        let repo = open(d.path());
        repo.create_empty_branch("main", None).unwrap();
        let t = Instant::now();
        for a in 0..100 {
            let changes: Vec<(String, Option<Vec<u8>>)> = (0..10_000)
                .map(|k| {
                    let (b, c, f) = (k / 1000, (k / 100) % 10, k % 100);
                    (format!("a{a:02}/b{b}/c{c}/f{f:02}.rs"), Some(format!("// {a}/{k}\nfn f() {{}}\n").into_bytes()))
                })
                .collect();
            repo.commit_files("main", &changes, Author::Human, "bulk").unwrap();
        }
        for i in 0..5000u32 {
            let p = format!("a{:02}/b{}/c{}/f{:02}.rs", i % 100, (i / 100) % 10, (i / 7) % 10, (i * 13) % 100);
            commit(&repo, "main", &p, &format!("edit {i}\n"));
        }
        let repo = reopen(repo);
        println!("setup: {} objects in {:?}", repo.store().len(), t.elapsed());
        let base = GcOptions { no_oracle: true, ..Default::default() };
        let run = |label: &str, opts: &GcOptions, n: usize| {
            for _ in 0..n {
                let t = Instant::now();
                let r = repo.gc(opts).unwrap();
                let (mode, decoded, via) = last_mark(&repo);
                println!(
                    "{label}: {:?}, {} objects, {} marked, mark {} ms (total {:?}), {decoded} decoded, {via} via sidecars",
                    mode,
                    r.objects,
                    r.marked,
                    r.mark_ms,
                    t.elapsed()
                );
            }
        };
        let t = Instant::now();
        let snap = snapshot::Snapshot::build(repo.store());
        println!("(snapshot alone: {:?} for {} objects)", t.elapsed(), snap.len());
        drop(snap);
        run("no sidecars, full    ", &GcOptions { no_edges: true, full_mark: true, ..base.clone() }, 3);
        let t = Instant::now();
        let r = repo.gc(&GcOptions { full_mark: true, ..GcOptions::sweep() }).unwrap();
        let (n, rows, edges) = EdgeIndex::load(repo.store()).stats();
        let bytes: u64 = std::fs::read_dir(edges::dir(repo.store().dir())).unwrap().map(|e| e.unwrap().metadata().unwrap().len()).sum();
        println!(
            "first sweep (builds the sidecars): mark {} ms incl. build, total {:?}; {n} sidecars, {rows} rows, {edges} edges, {:.1} MB",
            r.mark_ms,
            t.elapsed(),
            bytes as f64 / 1e6
        );
        run("sidecars, full       ", &GcOptions { full_mark: true, ..base.clone() }, 3);
        for round in 0..3 {
            for i in 0..100 {
                commit(&repo, "main", &format!("a{i:02}/b0/c0/f00.rs"), &format!("round {round} {i}\n"));
            }
            run("+100 commits, seeded ", &base, 1);
        }
        run("unchanged, seeded    ", &base, 2);
        run("no sidecars, full    ", &GcOptions { no_edges: true, full_mark: true, ..base.clone() }, 1);
        run("sidecars, full       ", &GcOptions { full_mark: true, ..base.clone() }, 1);
        let t = Instant::now();
        let r = repo.gc(&GcOptions { no_oracle: true, ..GcOptions::sweep() }).unwrap();
        println!("seeded sweep: {:?}, mark {} ms, total {:?}", last_mark(&repo).0, r.mark_ms, t.elapsed());
    }

    #[test]
    fn a_sweep_keeps_the_seed_valid_across_repacks() {
        // Aggressive sweeps move every live object; the next cycle must find
        // each seeded object at its new place (or mark from scratch).
        let d = tempfile::tempdir().unwrap();
        let (repo, x, t) = setup(d.path());
        let r = repo.gc(&GcOptions { aggressive: true, ..GcOptions::sweep() }).unwrap();
        assert!(r.segments_in > 0 && r.segments_out > 0);
        assert!(!repo.store().contains(&x) && !repo.store().contains(&t));
        commit(&repo, "main", "after.txt", "after");
        repo.gc(&GcOptions::sweep()).unwrap();
        assert_eq!(last_mark(&repo).0, MarkMode::Incremental, "seeded at the relocated places");
        commit(&repo, "main", "after2.txt", "after2");
        let r = repo.gc(&GcOptions::sweep()).unwrap();
        assert_eq!(last_mark(&repo).0, MarkMode::Incremental);
        assert_eq!(r.missing, 0);
        assert_eq!(candidates(&repo, &GcOptions::default()), oracle(&repo));
        let f = repo.fsck().unwrap();
        assert!(f.missing.is_empty() && f.corrupt.is_empty());
    }
}
