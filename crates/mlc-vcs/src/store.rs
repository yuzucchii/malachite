//! Content-addressed object store.
//!
//! * Objects are hashed with BLAKE3 over `[kind byte] ++ body` and stored
//!   zstd-compressed (small or incompressible objects are stored raw).
//! * Every writer appends to its **own** segment file
//!   (`objects/seg-<writer>-<n>`), so concurrent writers never contend on a
//!   file. A record is `[hash 32][len u32 LE][flags u8][payload len bytes]`.
//!   Flags: bit 0 = zstd (payload is `[raw len u32 LE][zstd frame]`),
//!   bits 4..8 = object kind.
//! * An in-memory `DashMap<ObjectId, Loc>` index is rebuilt on open by scanning
//!   the segments, starting from the offsets saved in `objects/index.ckpt`.
//! * Reads go through a (lazily refreshed) read-only mmap of each segment.
//!
//! GC groundwork (`docs/VCS_GC_PLAN.md` §2.3–2.5, milestone M1):
//!
//! * `Loc.seg` is a **stable slot**: slots are never reused within a process,
//!   and a retired segment leaves a tombstone (`None`). [`ObjectStore::get`]
//!   re-reads the index once when it meets a tombstone or an unmappable file
//!   (the object may have been relocated meanwhile).
//! * `index.ckpt` v2 (`MLCIDX02`) names live segments only and remaps slots
//!   to checkpoint-local indices; v1 still loads.
//! * Open ignores `.gc-tmp-*` and `cruft/`, and removes stale tmp files.
//! * Write barrier ([`crate::gc::barrier::GcHooks`]): both `put`s log their id
//!   on the new-record path while a cycle is active and on the dedup-hit path
//!   whenever the hit object is old (or a cycle is active).
//! * Generations: [`ObjectStore::seal_generation`] rotates every pooled writer
//!   onto a fresh segment and records the watermark `{segment -> len}` in
//!   `objects/gc.state`. A cycle may condemn only records below the
//!   *previous* watermark, in segments that are sealed (no writer). Everything
//!   present when the store was opened is below an implicit watermark.
//!
//! Power cuts and full disks: [`ObjectStore::sync`] covers what every writer
//! has written, an index checkpoint names only what is on disk, open checks
//! whatever came after it, and a write that fails halfway is taken back.
//! Records as they travel to and from another repository are in `records`.

mod records;

pub(crate) use records::{MAX_CHANGESET, MAX_OBJECT};

use crate::error::{IoCtx, Result, VcsError};
use crate::gc::barrier::GcHooks;
use crate::id::{IdBuildHasher, ObjectId, ObjectKind};
use dashmap::{DashMap, Entry};
use memmap2::Mmap;
use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};

pub(crate) const HEADER: usize = 32 + 4 + 1;
const FLAG_ZSTD: u8 = 1;
const SEGMENT_MAX: u64 = 512 << 20;
const COMPRESS_MIN: usize = 64;
const CKPT_MAGIC_V1: &[u8; 8] = b"MLCIDX01";
const CKPT_MAGIC: &[u8; 8] = b"MLCIDX02";
const CKPT_NAME: &str = "index.ckpt";
const GC_STATE_NAME: &str = "gc.state";
const GC_STATE_VERSION: u32 = 1;
/// Repack output in progress (M3); ignored and removed by open.
pub(crate) const GC_TMP_PREFIX: &str = ".gc-tmp-";
/// Retired segments (M3); never indexed by open.
pub(crate) const CRUFT_DIR: &str = "cruft";

/// Segment writer states (`Segment::state`).
const SEG_CLOSED: u8 = 0;
const SEG_POOLED: u8 = 1;
const SEG_OUT: u8 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Loc {
    /// Stable segment slot.
    pub(crate) seg: u32,
    /// Offset of the payload (after the header).
    pub(crate) off: u64,
    pub(crate) len: u32,
    /// Bit 0 = zstd, bits 4..8 = object kind.
    pub(crate) flags: u8,
}

impl Loc {
    /// Object kind recorded in the flags (no read needed).
    pub(crate) fn kind(&self) -> Option<ObjectKind> {
        ObjectKind::from_u8(self.flags >> 4)
    }

    /// Bytes the record occupies in its segment (header + payload).
    pub(crate) fn record_bytes(&self) -> u64 {
        HEADER as u64 + self.len as u64
    }
}

struct Segment {
    name: String,
    path: PathBuf,
    map: RwLock<Option<Arc<Mmap>>>,
    /// `SEG_CLOSED` (no writer: sealed once a watermark covers it),
    /// `SEG_POOLED` (its writer is idle in the pool) or `SEG_OUT` (its writer
    /// is checked out by a `put` or a [`WriteSession`]).
    state: AtomicU8,
    /// Every record below this offset is in the index (or was superseded):
    /// a checkpoint records it as the scan start, so records whose index
    /// insert races the checkpoint's iteration are rescanned on open instead
    /// of being skipped.
    indexed: AtomicU64,
    /// How far it is written, and how much of that is known to be on disk.
    written: AtomicU64,
    synced: Mutex<u64>,
}

impl Segment {
    fn new(name: String, path: PathBuf, state: u8) -> Arc<Segment> {
        Arc::new(Segment {
            name,
            path,
            map: RwLock::new(None),
            state: AtomicU8::new(state),
            indexed: AtomicU64::new(0),
            written: AtomicU64::new(0),
            synced: Mutex::new(0),
        })
    }

    /// Make everything written so far durable. Whoever comes second waits for the
    /// running fsync, to know that it went well. Nobody who writes waits for one.
    fn sync(&self) -> Result<()> {
        let mut synced = self.synced.lock();
        let written = self.written.load(Ordering::Acquire);
        if *synced < written {
            File::open(&self.path).and_then(|f| crate::fsutil::fsync(&f)).at(&self.path)?;
            *synced = written;
        }
        Ok(())
    }
}

struct Writer {
    seg: u32,
    segment: Arc<Segment>,
    /// `ObjectStore::rotation` when the writer was created; an older writer
    /// is closed instead of being returned to the pool.
    rotation: u64,
    file: File,
    len: u64,
    writer: String,
    n: u32,
    compressor: zstd::bulk::Compressor<'static>,
    buf: Vec<u8>,
}

impl Drop for Writer {
    fn drop(&mut self) {
        self.segment.state.store(SEG_CLOSED, Ordering::Release);
    }
}

/// Statistics about an [`ObjectStore`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StoreStats {
    pub objects: u64,
    pub segments: u64,
    pub bytes_written: u64,
}

/// What one GC cycle may condemn, per segment slot (plan §2.4).
#[derive(Clone, Debug, Default)]
pub(crate) struct GenView {
    /// Watermarks recorded so far (a real cycle counts itself).
    pub(crate) generation: u64,
    /// Payload offsets below this are old. Slots beyond the vector are young.
    old_below: Vec<u64>,
    /// No writer can append to the segment; the only ones a sweep may touch.
    sealed: Vec<bool>,
    /// When the watermark this cycle compares against was recorded (ms since
    /// the epoch; `None`: never, or only the implicit open watermark).
    pub(crate) prev_sealed_ms: Option<u64>,
}

impl GenView {
    /// Below the watermark this cycle compares against.
    pub(crate) fn is_old(&self, loc: &Loc) -> bool {
        self.old_below.get(loc.seg as usize).is_some_and(|&b| loc.off < b)
    }

    pub(crate) fn is_sealed(&self, slot: u32) -> bool {
        self.sealed.get(slot as usize).copied().unwrap_or(false)
    }
}

/// In-memory generation state.
struct GenState {
    /// Watermarks recorded (persisted in `gc.state`).
    generation: u64,
    /// Per slot: payload offsets below this are below the **latest**
    /// watermark (or existed at open: `u64::MAX`). The next cycle condemns
    /// only below these.
    latest: Vec<u64>,
    /// When the latest watermark was recorded.
    sealed_ms: Option<u64>,
}

/// `objects/gc.state`.
#[derive(Serialize, Deserialize, Default)]
struct GcStateFile {
    version: u32,
    generation: u64,
    /// The latest watermark: segment name -> length.
    watermark: BTreeMap<String, u64>,
    /// When it was recorded (ms since the epoch; absent in M1 files).
    #[serde(default)]
    sealed_ms: Option<u64>,
}

/// The object store. `Send + Sync`; share it behind an `Arc` (the [`crate::Repo`] does).
pub struct ObjectStore {
    dir: PathBuf,
    index: DashMap<ObjectId, Loc, IdBuildHasher>,
    /// Stable slots; `None` = retired (tombstone). Never shrinks.
    segments: RwLock<Vec<Option<Arc<Segment>>>>,
    pool: Mutex<Vec<Writer>>,
    session: String,
    next_writer: AtomicU64,
    level: i32,
    bytes_written: AtomicU64,
    new_objects: AtomicU64,
    gc: Arc<GcHooks>,
    generations: Mutex<GenState>,
    /// Bumped by every writer rotation (`seal_generation`).
    rotation: AtomicU64,
    /// Serializes index checkpoints with a GC sweep's relocate → checkpoint →
    /// retire sequence (a checkpoint computed mid-relocation must never be
    /// the last one written before a segment leaves).
    ckpt_lock: Mutex<()>,
    /// Mirror of `GenState::generation` (read by [`ObjectStore::write_ticket`]
    /// without the generation lock, which a seal holds across fsyncs).
    current_gen: AtomicU64,
    /// Multi-step writes in flight: generation at their start -> count.
    tickets: Mutex<BTreeMap<u64, usize>>,
    /// Whoever stores what another repository sent has one of these places
    /// ([`records::MAX_UPLOADS`]), so that one repository cannot hold up all others.
    pub(crate) uploads: Arc<tokio::sync::Semaphore>,
}

/// A multi-step write in flight (store objects, then publish them by a head
/// CAS or a state file), from [`ObjectStore::write_ticket`]. While it is held,
/// no GC cycle condemns what the write stored or dedup-hit since it started:
/// a cycle whose finalize finds a ticket from two or more generations ago
/// condemns nothing (see `gc::mark_cycle`). Released on drop.
pub(crate) struct WriteTicket<'a> {
    store: &'a ObjectStore,
    generation: u64,
}

impl Drop for WriteTicket<'_> {
    fn drop(&mut self) {
        let mut t = self.store.tickets.lock();
        if let Some(n) = t.get_mut(&self.generation) {
            *n -= 1;
            if *n == 0 {
                t.remove(&self.generation);
            }
        }
    }
}

thread_local! {
    static DECOMPRESSOR: RefCell<Option<zstd::bulk::Decompressor<'static>>> = const { RefCell::new(None) };
}

impl ObjectStore {
    /// Open (or create) the store in `dir`, rebuilding the index.
    pub fn open(dir: impl AsRef<Path>) -> Result<Self> {
        Self::open_with_level(dir, 3)
    }

    /// Like [`ObjectStore::open`] with an explicit zstd level.
    pub fn open_with_level(dir: impl AsRef<Path>, level: i32) -> Result<Self> {
        let dir = dir.as_ref().to_path_buf();
        std::fs::create_dir_all(&dir).at(&dir)?;
        let mut names: Vec<String> = Vec::new();
        for e in std::fs::read_dir(&dir).at(&dir)? {
            let Ok(e) = e else { continue };
            let Ok(name) = e.file_name().into_string() else { continue };
            if name.starts_with("seg-") && e.file_type().is_ok_and(|t| t.is_file()) {
                names.push(name);
            } else if is_stale_tmp(&name) {
                // A repack or atomic write that never got renamed into place.
                let p = e.path();
                match std::fs::remove_file(&p) {
                    Ok(()) => tracing::debug!("removed stale {}", p.display()),
                    Err(err) => tracing::warn!("cannot remove stale {}: {err}", p.display()),
                }
            }
            // Everything else (`cruft/`, `gc.state`, `index.ckpt`) is not a segment.
        }
        names.sort();
        let segments: Vec<Option<Arc<Segment>>> =
            names.iter().map(|n| Some(Segment::new(n.clone(), dir.join(n), SEG_CLOSED))).collect();
        let n = segments.len();
        let store = ObjectStore {
            index: DashMap::with_hasher(IdBuildHasher::default()),
            segments: RwLock::new(segments),
            pool: Mutex::new(Vec::new()),
            session: session_id(),
            next_writer: AtomicU64::new(0),
            level,
            bytes_written: AtomicU64::new(0),
            new_objects: AtomicU64::new(0),
            // No writer of this process can hold an unpublished id from before
            // open, so every segment present now is old (implicit watermark).
            gc: Arc::new(GcHooks::new(n as u32)),
            generations: Mutex::new(GenState { generation: 0, latest: vec![u64::MAX; n], sealed_ms: None }),
            rotation: AtomicU64::new(0),
            ckpt_lock: Mutex::new(()),
            current_gen: AtomicU64::new(0),
            tickets: Mutex::new(BTreeMap::new()),
            uploads: Arc::new(tokio::sync::Semaphore::new(records::MAX_UPLOADS)),
            dir,
        };
        store.rebuild_index()?;
        store.load_gc_state();
        Ok(store)
    }

    /// The GC write barrier shared with the refs.
    pub(crate) fn gc_hooks(&self) -> &Arc<GcHooks> {
        &self.gc
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn rebuild_index(&self) -> Result<()> {
        // At open every slot is live.
        let segs: Vec<Arc<Segment>> = self.segments.read().iter().flatten().cloned().collect();
        let mut start = vec![0u64; segs.len()];
        if let Some(ck) = self.load_checkpoint(&segs) {
            for (i, s) in ck.into_iter().enumerate() {
                start[i] = s;
            }
        } else {
            self.index.clear();
        }
        for (i, seg) in segs.iter().enumerate() {
            let len = std::fs::metadata(&seg.path).at(&seg.path)?.len();
            seg.indexed.store(start[i], Ordering::Relaxed);
            if len <= start[i] {
                continue;
            }
            let f = File::open(&seg.path).at(&seg.path)?;
            // SAFETY: segments are append-only and never truncated while open.
            let map = unsafe { Mmap::map(&f) }.at(&seg.path)?;
            // Nothing after the checkpoint is known to have reached the disk. An
            // object damaged in a crash must not count as present: it would never
            // be written again.
            let mut damaged = 0u32;
            let pos = scan_records(&map, start[i] as usize, |id, off, len, flags| {
                let kind = ObjectKind::from_u8(flags >> 4);
                let body = decode_payload(&id, flags, &map[off as usize..off as usize + len as usize]);
                match (kind, body) {
                    (Some(kind), Ok(body)) if ObjectId::compute(kind, &body) == id => {
                        self.index.entry(id).or_insert(Loc { seg: i as u32, off, len, flags });
                    }
                    _ => damaged += 1,
                }
            });
            if damaged > 0 {
                tracing::warn!("{}: {damaged} objects were damaged in a crash and are left out", seg.path.display());
            }
            seg.indexed.store(pos as u64, Ordering::Relaxed);
            seg.written.store(map.len() as u64, Ordering::Release);
        }
        Ok(())
    }

    /// Returns per-segment scanned offsets (indexed like `segs`) after loading entries.
    ///
    /// v1 (`MLCIDX01`) and v2 (`MLCIDX02`) share the layout: the segment table
    /// lists `(name, scanned end)` and entries refer to positions in that
    /// table, which are mapped to slots by name. v1 listed every segment with
    /// its slot as the position; v2 lists live segments only. A table row
    /// naming a segment that no longer exists is skipped if no entry refers
    /// to it (a GC sweep retired it to `cruft/` after relocating everything
    /// out of it); otherwise the checkpoint is rejected: full rescan.
    ///
    /// A segment shorter than its listed end lost an unsynced tail (power
    /// loss after the checkpoint was written). Only that segment is affected:
    /// entries whose record no longer fits in it are dropped (their bytes are
    /// gone either way) and the rest of the checkpoint stands. Rejecting it
    /// would rescan every segment and re-index records a GC finalize removed
    /// (whose children may already be in `cruft/`).
    fn load_checkpoint(&self, segs: &[Arc<Segment>]) -> Option<Vec<u64>> {
        let path = self.dir.join(CKPT_NAME);
        let data = std::fs::read(&path).ok()?;
        let mut r = Reader { d: &data, p: 0 };
        let magic = r.take(8)?;
        if magic != CKPT_MAGIC && magic != CKPT_MAGIC_V1 {
            return None;
        }
        let nseg = r.u32()? as usize;
        let mut map_idx = Vec::with_capacity(nseg); // ckpt seg idx -> current idx
        let mut start = vec![0u64; segs.len()];
        let mut short = vec![u64::MAX; segs.len()]; // current idx -> file length, if torn
        for _ in 0..nseg {
            let nlen = r.u16()? as usize;
            let name = std::str::from_utf8(r.take(nlen)?).ok()?.to_string();
            let scanned = r.u64()?;
            let Some(cur) = segs.iter().position(|s| s.name == name) else {
                map_idx.push(u32::MAX); // gone: fine unless an entry points there
                continue;
            };
            let flen = std::fs::metadata(&segs[cur].path).ok()?.len();
            if flen < scanned {
                tracing::warn!(
                    "{}: {flen} bytes, checkpoint covered {scanned}; records past the end are lost",
                    segs[cur].path.display()
                );
                short[cur] = flen;
            }
            start[cur] = scanned.min(flen);
            map_idx.push(cur as u32);
        }
        let n = r.u64()? as usize;
        self.index.clear();
        for _ in 0..n {
            let mut h = [0u8; 32];
            h.copy_from_slice(r.take(32)?);
            let seg = r.u32()? as usize;
            let off = r.u64()?;
            let len = r.u32()?;
            let flags = r.take(1)?[0];
            let seg = *map_idx.get(seg)?;
            if seg == u32::MAX {
                self.index.clear();
                return None;
            }
            if off.saturating_add(len as u64) > short[seg as usize] {
                continue; // in a lost tail
            }
            self.index.insert(ObjectId(h), Loc { seg, off, len, flags });
        }
        Some(start)
    }

    /// Persist the index so the next open only scans new data.
    /// Format v2: only live segments are listed, and entries refer to their
    /// position in that list (tombstoned slots are skipped, together with any
    /// index entry still pointing at one).
    pub fn checkpoint(&self) -> Result<()> {
        let _g = self.ckpt_lock.lock();
        self.checkpoint_locked()
    }

    /// The checkpoint lock (GC sweep: relocate, checkpoint, retire).
    pub(crate) fn ckpt_lock(&self) -> parking_lot::MutexGuard<'_, ()> {
        self.ckpt_lock.lock()
    }

    /// [`ObjectStore::checkpoint`] with the lock held.
    ///
    /// Each segment's scan start is its `indexed` length taken **before** the
    /// index is iterated, so a record whose insert races the iteration is
    /// either in the entries or above the scan start (rescanned on open). A
    /// closed segment is listed as fully scanned even if no entry points into
    /// it any more (a GC sweep's sources between relocation and retirement):
    /// its dead records are never re-indexed, and once it is gone the loader
    /// skips its row. Whatever lies below a scan start is on disk: open takes
    /// it as it is.
    pub(crate) fn checkpoint_locked(&self) -> Result<()> {
        let slots = self.segments.read().clone();
        // slot -> position in the checkpoint's segment table
        let mut pos = vec![u32::MAX; slots.len()];
        let mut live: Vec<&Arc<Segment>> = Vec::new();
        let mut ends: Vec<u64> = Vec::new();
        for (i, s) in slots.iter().enumerate() {
            if let Some(s) = s {
                pos[i] = live.len() as u32;
                live.push(s);
                ends.push(s.indexed.load(Ordering::Acquire));
            }
        }
        live.iter().try_for_each(|s| s.sync())?;
        let mut entries = Vec::with_capacity(self.index.len() * 49 + 64);
        let mut n = 0u64;
        for e in self.index.iter() {
            let loc = *e.value();
            let Some(&p) = pos.get(loc.seg as usize) else { continue };
            // Written since: the next open finds it behind the scan start.
            if p == u32::MAX || loc.off >= ends[p as usize] {
                continue;
            }
            entries.extend_from_slice(&e.key().0);
            entries.extend_from_slice(&p.to_le_bytes());
            entries.extend_from_slice(&loc.off.to_le_bytes());
            entries.extend_from_slice(&loc.len.to_le_bytes());
            entries.push(loc.flags);
            n += 1;
        }
        let mut out = Vec::with_capacity(entries.len() + 1024);
        out.extend_from_slice(CKPT_MAGIC);
        out.extend_from_slice(&(live.len() as u32).to_le_bytes());
        for (i, s) in live.iter().enumerate() {
            out.extend_from_slice(&(s.name.len() as u16).to_le_bytes());
            out.extend_from_slice(s.name.as_bytes());
            out.extend_from_slice(&ends[i].to_le_bytes());
        }
        out.extend_from_slice(&n.to_le_bytes());
        out.extend_from_slice(&entries);
        // Durable: after a sweep, a lost or torn checkpoint means a full
        // rescan, which re-indexes condemned records whose children may
        // already be in cruft (plan §2.5 M3 note (l)).
        crate::fsutil::atomic_write_durable(&self.dir.join(CKPT_NAME), &out)?;
        self.new_objects.store(0, Ordering::Relaxed);
        Ok(())
    }

    /// Number of objects written since the last checkpoint.
    pub fn objects_since_checkpoint(&self) -> u64 {
        self.new_objects.load(Ordering::Relaxed)
    }

    pub fn contains(&self, id: &ObjectId) -> bool {
        self.index.contains_key(id)
    }

    pub fn len(&self) -> usize {
        self.index.len()
    }

    pub fn is_empty(&self) -> bool {
        self.index.is_empty()
    }

    pub fn stats(&self) -> StoreStats {
        StoreStats {
            objects: self.index.len() as u64,
            segments: self.segments.read().iter().flatten().count() as u64,
            bytes_written: self.bytes_written.load(Ordering::Relaxed),
        }
    }

    /// Store an object using a pooled writer. Returns its id (dedup'd).
    pub fn put(&self, kind: ObjectKind, body: &[u8]) -> Result<ObjectId> {
        let id = ObjectId::compute(kind, body);
        if self.dedup_hit(&id) {
            return Ok(id);
        }
        let mut w = self.take_writer()?;
        let r = self.write_record(&mut w, id, kind, body);
        self.give_back(w);
        r.map(|_| id)
    }

    /// Is `id` already stored? If so, the hit is registered with the GC
    /// barrier when needed (plan §2.3: the dedup hit is what Git gets wrong).
    /// `false` also when a GC finalize removed the object between the lookup
    /// and the barrier: the caller then writes a fresh copy.
    #[inline]
    fn dedup_hit(&self, id: &ObjectId) -> bool {
        // Copy the slot out first: no index guard may be held below.
        let slot = self.index.get(id).map(|l| l.seg);
        match slot {
            None => false,
            Some(slot) => !self.gc.hit_needs_log(slot) || self.log_hit(id),
        }
    }

    #[cold]
    #[inline(never)]
    fn log_hit(&self, id: &ObjectId) -> bool {
        let _gate = self.gc.gate_shared();
        // The condemned filter first: its ids leave the index only after the
        // gate is released (see `gc::barrier`).
        if self.gc.is_condemned(id) || !self.index.contains_key(id) {
            return false;
        }
        self.gc.push(*id);
        true
    }

    /// Like [`ObjectStore::contains`], for an id the caller is about to
    /// reference (a parent, a branch target): a stored id is registered with
    /// the GC barrier exactly like a dedup hit, so a collection that is
    /// running (or starts before the caller publishes) keeps it.
    pub fn touch(&self, id: &ObjectId) -> bool {
        self.dedup_hit(id)
    }

    /// Open an exclusive write session (its own segment writer) — use this for
    /// a batch of writes followed by [`WriteSession::sync`].
    pub fn writer(&self) -> WriteSession<'_> {
        WriteSession { store: self, w: None }
    }

    /// Make every object in the store durable, whoever wrote it: a branch that
    /// moves may rely on what somebody else has stored and not synced yet.
    pub fn sync(&self) -> Result<()> {
        let segs = self.segments.read().clone();
        segs.iter().flatten().try_for_each(|s| s.sync())
    }

    fn take_writer(&self) -> Result<Writer> {
        {
            let mut pool = self.pool.lock();
            if let Some(w) = pool.pop() {
                w.segment.state.store(SEG_OUT, Ordering::Release);
                return Ok(w);
            }
        }
        let n = self.next_writer.fetch_add(1, Ordering::Relaxed);
        let writer = format!("{}{:04x}", self.session, n);
        let compressor = zstd::bulk::Compressor::new(self.level).map_err(VcsError::IoPlain)?;
        self.new_segment(writer, 0, compressor)
    }

    /// Return a writer to the pool, or close it if a rotation happened while
    /// it was checked out (its segment then gets sealed by the next cycle).
    fn give_back(&self, w: Writer) {
        let mut pool = self.pool.lock();
        if w.rotation == self.rotation.load(Ordering::Relaxed) {
            w.segment.state.store(SEG_POOLED, Ordering::Release);
            pool.push(w);
            return;
        }
        drop(pool);
        self.close_writer(w);
    }

    /// Close a writer for good, synced: the sweep reads closed segments. If that
    /// fails, the next [`ObjectStore::sync`] tries again.
    fn close_writer(&self, w: Writer) {
        if let Err(e) = w.segment.sync() {
            tracing::warn!("fsync of {} failed: {e}", w.segment.name);
        }
        drop(w); // -> SEG_CLOSED
    }

    fn new_segment(&self, writer: String, n: u32, compressor: zstd::bulk::Compressor<'static>) -> Result<Writer> {
        let name = format!("seg-{writer}-{n:04}");
        let path = self.dir.join(&name);
        let file = OpenOptions::new().create_new(true).append(true).open(&path).at(&path)?;
        let segment = Segment::new(name, path, SEG_OUT);
        let seg = {
            let mut segs = self.segments.write();
            segs.push(Some(segment.clone()));
            (segs.len() - 1) as u32
        };
        Ok(Writer {
            seg,
            segment,
            rotation: self.rotation.load(Ordering::Relaxed),
            file,
            len: 0,
            writer,
            n,
            compressor,
            buf: Vec::new(),
        })
    }

    fn write_record(&self, w: &mut Writer, id: ObjectId, kind: ObjectKind, body: &[u8]) -> Result<()> {
        let mut flags = (kind as u8) << 4;
        w.buf.clear();
        w.buf.extend_from_slice(&id.0);
        w.buf.extend_from_slice(&[0u8; 5]); // len + flags placeholder
        let mut stored_raw = true;
        if body.len() >= COMPRESS_MIN {
            let c = w.compressor.compress(body).map_err(VcsError::IoPlain)?;
            if c.len() + 4 < body.len() {
                w.buf.extend_from_slice(&(body.len() as u32).to_le_bytes());
                w.buf.extend_from_slice(&c);
                flags |= FLAG_ZSTD;
                stored_raw = false;
            }
        }
        if stored_raw {
            w.buf.extend_from_slice(body);
        }
        let plen = (w.buf.len() - HEADER) as u32;
        w.buf[32..36].copy_from_slice(&plen.to_le_bytes());
        w.buf[36] = flags;
        let rec = std::mem::take(&mut w.buf);
        let r = self.append(w, id, &rec);
        w.buf = rec;
        r
    }

    /// Append the finished record `rec` of object `id` and index it.
    fn append(&self, w: &mut Writer, id: ObjectId, rec: &[u8]) -> Result<()> {
        if w.len > 0 && w.len + rec.len() as u64 > SEGMENT_MAX {
            w.segment.sync()?;
            let comp = std::mem::replace(&mut w.compressor, zstd::bulk::Compressor::new(self.level)?);
            *w = self.new_segment(w.writer.clone(), w.n + 1, comp)?; // the full segment's writer is dropped: SEG_CLOSED
        }
        if let Err(e) = w.file.write_all(rec) {
            // Disk full: take half a record back, or every later one is misplaced.
            let _ = w.file.set_len(w.len);
            return Err(e).at(&w.segment.path);
        }
        let loc = Loc { seg: w.seg, off: w.len + HEADER as u64, len: (rec.len() - HEADER) as u32, flags: rec[36] };
        w.len += rec.len() as u64;
        // Before anybody can find the object: whoever relies on it syncs it, too.
        w.segment.written.store(w.len, Ordering::Release);
        self.bytes_written.fetch_add(rec.len() as u64, Ordering::Relaxed);
        self.new_objects.fetch_add(1, Ordering::Relaxed);
        // If two wrote it at the same time the first copy counts: a checkpoint that
        // is being saved may know only that one. But one that a GC finalize is
        // about to take out of the index makes way.
        let replace = self.gc.is_condemned(&id);
        match self.index.entry(id) {
            Entry::Occupied(mut e) if replace => {
                e.insert(loc);
            }
            Entry::Occupied(_) => {}
            Entry::Vacant(e) => {
                e.insert(loc);
            }
        }
        // Only this writer stores here; a checkpoint reads it (scan start).
        w.segment.indexed.store(w.len, Ordering::Release);
        // During a cycle a new record is a barrier root too, so whatever it
        // references (e.g. a reused subtree) is traced at finalize.
        self.gc.log_new(id);
        Ok(())
    }

    /// Read an object; returns its kind and body.
    pub fn get(&self, id: &ObjectId) -> Result<(ObjectKind, Vec<u8>)> {
        let loc = self.loc(id)?;
        let first = match self.read_at(id, &loc) {
            Ok(Some(r)) => return Ok(r),
            Ok(None) => None, // tombstoned slot or file moved away
            Err(e) => Some(e),
        };
        // The record may have been relocated (GC repack) between the index
        // lookup and the read: re-read the index once (plan §2.5).
        let again = self.loc(id)?;
        if again == loc {
            return Err(first.unwrap_or_else(|| VcsError::NotFound(format!("object {id}"))));
        }
        self.read_at(id, &again)?.ok_or_else(|| VcsError::NotFound(format!("object {id}")))
    }

    fn loc(&self, id: &ObjectId) -> Result<Loc> {
        self.index.get(id).map(|l| *l).ok_or_else(|| VcsError::NotFound(format!("object {id}")))
    }

    /// Read the record at `loc`. `Ok(None)`: its segment is retired
    /// (tombstone) or its file is gone.
    fn read_at(&self, id: &ObjectId, loc: &Loc) -> Result<Option<(ObjectKind, Vec<u8>)>> {
        let seg = match self.segments.read().get(loc.seg as usize) {
            Some(Some(s)) => s.clone(),
            Some(None) => return Ok(None),
            None => return Err(VcsError::Corrupt(format!("segment {} missing", loc.seg))),
        };
        let end = loc.off + loc.len as u64;
        let Some(map) = Self::mapping(&seg, end)? else { return Ok(None) };
        if (map.len() as u64) < end {
            return Err(VcsError::Corrupt(format!("object {id} beyond end of {}", seg.name)));
        }
        let kind = ObjectKind::from_u8(loc.flags >> 4)
            .ok_or_else(|| VcsError::Corrupt(format!("object {id} has bad kind")))?;
        let body = decode_payload(id, loc.flags, &map[loc.off as usize..end as usize])?;
        Ok(Some((kind, body)))
    }

    /// The segment's mapping, covering at least `end` bytes if the file is
    /// that long (refreshed lazily). `Ok(None)`: the file is gone.
    fn mapping(seg: &Segment, end: u64) -> Result<Option<Arc<Mmap>>> {
        {
            let g = seg.map.read();
            if let Some(m) = g.as_ref().filter(|m| m.len() as u64 >= end) {
                return Ok(Some(m.clone()));
            }
        }
        let mut g = seg.map.write();
        if let Some(m) = g.as_ref().filter(|m| m.len() as u64 >= end) {
            return Ok(Some(m.clone()));
        }
        let f = match File::open(&seg.path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(VcsError::Io { path: seg.path.clone(), source: e }),
        };
        // SAFETY: segments are append-only; bytes below `end` never change.
        let m = Arc::new(unsafe { Mmap::map(&f) }.at(&seg.path)?);
        if m.len() as u64 >= end {
            *g = Some(m.clone());
        }
        Ok(Some(m))
    }

    /// Read an object and check its kind.
    pub fn get_kind(&self, id: &ObjectId, kind: ObjectKind) -> Result<Vec<u8>> {
        let (k, body) = self.get(id)?;
        if k != kind {
            return Err(VcsError::Corrupt(format!("object {id} is a {k:?}, expected {kind:?}")));
        }
        Ok(body)
    }

    /// Length of an object's body without reading it: compressed records carry
    /// the raw length in front of the zstd bytes, raw records are the body.
    /// One index lookup and at most a 4-byte read (e.g. file sizes of a tree).
    pub fn body_len(&self, id: &ObjectId) -> Result<u64> {
        let loc = self.loc(id)?;
        let first = match self.body_len_at(id, &loc) {
            Ok(Some(n)) => return Ok(n),
            Ok(None) => None,
            Err(e) => Some(e),
        };
        // Relocated by a GC repack between the lookup and the read (as in `get`).
        let again = self.loc(id)?;
        if again == loc {
            return Err(first.unwrap_or_else(|| VcsError::NotFound(format!("object {id}"))));
        }
        self.body_len_at(id, &again)?.ok_or_else(|| VcsError::NotFound(format!("object {id}")))
    }

    /// [`ObjectStore::body_len`] at `loc`; `Ok(None)` as in `read_at`.
    fn body_len_at(&self, id: &ObjectId, loc: &Loc) -> Result<Option<u64>> {
        if loc.flags & FLAG_ZSTD == 0 {
            return Ok(Some(loc.len as u64));
        }
        let seg = match self.segments.read().get(loc.seg as usize) {
            Some(Some(s)) => s.clone(),
            Some(None) => return Ok(None),
            None => return Err(VcsError::Corrupt(format!("segment {} missing", loc.seg))),
        };
        let end = loc.off + 4;
        let Some(map) = Self::mapping(&seg, end)? else { return Ok(None) };
        if loc.len < 4 || (map.len() as u64) < end {
            return Err(VcsError::Corrupt(format!("object {id} truncated")));
        }
        let at = loc.off as usize;
        Ok(Some(u32::from_le_bytes(map[at..at + 4].try_into().expect("4 bytes")) as u64))
    }

    /// Copy of every live index entry (unordered) — the input of a GC snapshot.
    pub(crate) fn index_entries(&self) -> Vec<(ObjectId, Loc)> {
        let mut out = Vec::with_capacity(self.index.len() + 1024);
        out.extend(self.index.iter().map(|e| (*e.key(), *e.value())));
        out
    }

    /// Re-hash an object and compare against its id.
    pub fn verify(&self, id: &ObjectId) -> Result<bool> {
        let (k, body) = self.get(id)?;
        Ok(ObjectId::compute(k, &body) == *id)
    }

    // ───────────────────────────── generations (plan §2.4) ─────────────────────────────

    /// What a cycle starting now would compare against, without changing
    /// anything (dry runs): the latest watermark, and as sealed every segment
    /// whose writer is closed or idle in the pool (a real cycle rotates
    /// pooled writers away). Segments checked out right now are not sealed.
    pub(crate) fn gen_preview(&self) -> GenView {
        let gens = self.generations.lock();
        let segs = self.segments.read();
        let mut old_below = gens.latest.clone();
        old_below.resize(segs.len(), 0);
        let sealed = segs
            .iter()
            .map(|s| s.as_ref().is_some_and(|s| s.state.load(Ordering::Acquire) != SEG_OUT))
            .collect();
        GenView { generation: gens.generation, old_below, sealed, prev_sealed_ms: gens.sealed_ms }
    }

    /// Start a generation (the first step of a real GC cycle): rotate every
    /// pooled writer onto a fresh segment (its current one is closed, fsynced
    /// and thereby sealed), record the watermark `{segment -> len}` of every
    /// live segment and persist it in `objects/gc.state`. Segments whose
    /// writer is checked out (a `put` in flight, a [`WriteSession`]) are not
    /// sealed; they are closed when returned and sealed by a later cycle.
    ///
    /// Returns the view **this** cycle uses: the watermark recorded by the
    /// previous call (or the open), so an object must survive one full GC
    /// interval before it can be condemned.
    #[cfg(test)]
    pub(crate) fn seal_generation(&self) -> Result<GenView> {
        self.seal_generation_at(mlc_protocol::now_ms())
    }

    /// [`ObjectStore::seal_generation`], recording `now_ms` as the time of the
    /// new watermark ([`GenView::prev_sealed_ms`] of the next cycle).
    pub(crate) fn seal_generation_at(&self, now_ms: u64) -> Result<GenView> {
        let mut gens = self.generations.lock();
        let retired: Vec<Writer> = {
            let mut pool = self.pool.lock();
            self.rotation.fetch_add(1, Ordering::Relaxed);
            pool.drain(..).collect()
        };
        for w in retired {
            self.close_writer(w);
        }
        let segs = self.segments.read().clone();
        let mut latest = gens.latest.clone();
        latest.resize(segs.len(), 0);
        let mut sealed = vec![false; segs.len()];
        let mut file = GcStateFile {
            version: GC_STATE_VERSION,
            generation: gens.generation + 1,
            sealed_ms: Some(now_ms),
            ..Default::default()
        };
        for (i, s) in segs.iter().enumerate() {
            let Some(s) = s else { continue };
            let closed = s.state.load(Ordering::Acquire) == SEG_CLOSED;
            let len = match std::fs::metadata(&s.path) {
                Ok(m) => m.len(),
                Err(e) => {
                    tracing::warn!("gc: cannot stat {}: {e}", s.path.display());
                    continue; // keep its previous watermark
                }
            };
            // A closed segment never grows again: all of it is below.
            latest[i] = latest[i].max(if closed { u64::MAX } else { len });
            sealed[i] = closed;
            file.watermark.insert(s.name.clone(), len);
        }
        let data = serde_json::to_vec(&file).map_err(|e| VcsError::Other(e.to_string()))?;
        crate::fsutil::atomic_write_durable(&self.dir.join(GC_STATE_NAME), &data)?;
        let mut old_below = std::mem::replace(&mut gens.latest, latest);
        old_below.resize(segs.len(), 0);
        gens.generation = file.generation;
        self.current_gen.store(file.generation, Ordering::SeqCst);
        let prev_sealed_ms = gens.sealed_ms.replace(now_ms);
        // From now on dedup hits on anything below the new watermark are logged.
        self.gc.set_old_slots(segs.len() as u32);
        Ok(GenView { generation: gens.generation, old_below, sealed, prev_sealed_ms })
    }

    /// Load `objects/gc.state` (generation counter and latest watermark).
    fn load_gc_state(&self) {
        let path = self.dir.join(GC_STATE_NAME);
        let data = match std::fs::read(&path) {
            Ok(d) => d,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
            Err(e) => return tracing::warn!("cannot read {}: {e}", path.display()),
        };
        let file: GcStateFile = match serde_json::from_slice(&data) {
            Ok(f) => f,
            Err(e) => return tracing::warn!("ignoring unreadable {}: {e}", path.display()),
        };
        let mut gens = self.generations.lock(); // lock order: gen, then segments
        let segs = self.segments.read();
        gens.generation = file.generation;
        self.current_gen.store(file.generation, Ordering::SeqCst);
        gens.sealed_ms = file.sealed_ms;
        // Every segment present at open is already entirely old (implicit
        // watermark), so this only matters for consistency of the record.
        for (i, s) in segs.iter().enumerate() {
            let Some(s) = s else { continue };
            if let (Some(&len), Some(l)) = (file.watermark.get(&s.name), gens.latest.get_mut(i)) {
                *l = (*l).max(len);
            }
        }
    }

    /// Register a multi-step write (see [`WriteTicket`]). Take it before the
    /// first object is stored and drop it after the objects are published.
    ///
    /// The generation is read before the ticket is registered, so a seal
    /// racing this call can only make the ticket look older (more
    /// conservative), never younger than the write it covers.
    pub(crate) fn write_ticket(&self) -> WriteTicket<'_> {
        let generation = self.current_gen.load(Ordering::SeqCst);
        *self.tickets.lock().entry(generation).or_insert(0) += 1;
        WriteTicket { store: self, generation }
    }

    /// Generation at the start of the oldest multi-step write in flight.
    pub(crate) fn oldest_write_ticket(&self) -> Option<u64> {
        self.tickets.lock().keys().next().copied()
    }

    /// Watermarks recorded so far (persisted).
    pub(crate) fn generation(&self) -> u64 {
        self.generations.lock().generation
    }

    /// Retire a sealed segment: tombstone its slot (never reused) and drop
    /// the store's reference to its mapping. Readers holding a stale `Loc`
    /// then re-read the index (see [`ObjectStore::get`]). The caller (M3
    /// sweep) must have relocated every live record first and moves the file
    /// into `cruft/` *before* calling this (a tombstoned slot whose file is
    /// still a `seg-*` would be rescanned by the next open). Returns the
    /// segment's path.
    pub(crate) fn retire_segment(&self, slot: u32) -> Result<PathBuf> {
        let mut segs = self.segments.write();
        let s = segs
            .get(slot as usize)
            .and_then(|s| s.as_ref())
            .ok_or_else(|| VcsError::Other(format!("segment slot {slot} is not live")))?;
        if s.state.load(Ordering::Acquire) != SEG_CLOSED {
            return Err(VcsError::Other(format!("segment {} still has a writer", s.name)));
        }
        let path = s.path.clone();
        if let Some(s) = segs[slot as usize].take() {
            // Concurrent readers keep their own `Arc<Mmap>`; ours goes now.
            s.map.write().take();
        }
        Ok(path)
    }

    /// Remove `id` from the index (what an M3 finalize does to condemned ids).
    #[cfg(test)]
    pub(crate) fn forget_for_test(&self, id: &ObjectId) {
        let _g = self.gc.gate_exclusive();
        self.index.remove(id);
    }

    /// Slot and name of every live segment.
    pub(crate) fn live_segments(&self) -> Vec<(u32, String)> {
        self.segments
            .read()
            .iter()
            .enumerate()
            .filter_map(|(i, s)| s.as_ref().map(|s| (i as u32, s.name.clone())))
            .collect()
    }

    // ───────────────────────────── GC sweep primitives (plan §2.5) ─────────────────────────────

    /// This process's writer-name prefix (unique per open).
    pub(crate) fn session(&self) -> &str {
        &self.session
    }

    /// Path of a live slot, if its segment is closed (no writer).
    pub(crate) fn closed_segment_path(&self, slot: u32) -> Option<PathBuf> {
        let segs = self.segments.read();
        let s = segs.get(slot as usize)?.as_ref()?;
        (s.state.load(Ordering::Acquire) == SEG_CLOSED).then(|| s.path.clone())
    }

    /// A mapping of a live slot covering at least `len` bytes. `Ok(None)`:
    /// tombstoned or the file is gone.
    pub(crate) fn map_segment(&self, slot: u32, len: u64) -> Result<Option<Arc<Mmap>>> {
        let seg = match self.segments.read().get(slot as usize) {
            Some(Some(s)) => s.clone(),
            _ => return Ok(None),
        };
        Self::mapping(&seg, len)
    }

    /// Add a finished repack output (`len` bytes, fsynced, in place under
    /// `name`) as a closed segment. Its records are copies of records that
    /// were below the latest watermark, so the segment counts as entirely
    /// below it too: the next cycle may condemn them, and dedup hits on them
    /// are logged from now on (before any index entry points here).
    pub(crate) fn register_segment(&self, name: String, path: PathBuf, len: u64) -> u32 {
        let mut gens = self.generations.lock(); // lock order: gen, then segments
        let seg = Segment::new(name, path, SEG_CLOSED);
        seg.indexed.store(len, Ordering::Release);
        let slot = {
            let mut segs = self.segments.write();
            segs.push(Some(seg));
            (segs.len() - 1) as u32
        };
        if gens.latest.len() <= slot as usize {
            gens.latest.resize(slot as usize + 1, 0);
        }
        gens.latest[slot as usize] = u64::MAX;
        self.gc.set_old_slots(slot + 1);
        slot
    }

    /// Point `id` at its copy `to` if it is still at `from` (plan §2.5 step
    /// 5: readers see either copy, both are valid). False if it moved or left.
    pub(crate) fn relocate(&self, id: &ObjectId, from: &Loc, to: Loc) -> bool {
        match self.index.get_mut(id) {
            Some(mut l) if *l == *from => {
                *l = to;
                true
            }
            _ => false,
        }
    }

    /// Remove a condemned `id` if it is still at `at` (a writer that found
    /// it in the condemned filter may have stored a fresh copy meanwhile).
    /// Called after the finalize installed the condemned filter. True if removed.
    pub(crate) fn remove_condemned(&self, id: &ObjectId, at: &Loc) -> bool {
        self.index.remove_if(id, |_, l| l == at).is_some()
    }

    /// Does the index entry of `id` live in `slot`?
    pub(crate) fn indexed_in(&self, id: &ObjectId, slot: u32) -> bool {
        self.index.get(id).is_some_and(|l| l.seg == slot)
    }
}

/// An exclusive writer (own segment). Returned to the pool on drop.
pub struct WriteSession<'a> {
    store: &'a ObjectStore,
    w: Option<Writer>,
}

impl WriteSession<'_> {
    pub fn put(&mut self, kind: ObjectKind, body: &[u8]) -> Result<ObjectId> {
        let id = ObjectId::compute(kind, body);
        if self.store.dedup_hit(&id) {
            return Ok(id);
        }
        if self.w.is_none() {
            self.w = Some(self.store.take_writer()?);
        }
        self.store.write_record(self.w.as_mut().unwrap(), id, kind, body)?;
        Ok(id)
    }

    /// Make what this session stored durable, and what it found stored: another
    /// writer may not have synced that yet ([`ObjectStore::sync`]).
    pub fn sync(&mut self) -> Result<()> {
        self.store.sync()
    }
}

impl Drop for WriteSession<'_> {
    fn drop(&mut self) {
        if let Some(w) = self.w.take() {
            self.store.give_back(w);
        }
    }
}

/// Decode a record payload (`flags` bit 0: zstd with a raw-length prefix).
pub(crate) fn decode_payload(id: &ObjectId, flags: u8, bytes: &[u8]) -> Result<Vec<u8>> {
    if flags & FLAG_ZSTD == 0 {
        return Ok(bytes.to_vec());
    }
    if bytes.len() < 4 {
        return Err(VcsError::Corrupt(format!("object {id} truncated")));
    }
    let raw = u32::from_le_bytes(bytes[..4].try_into().unwrap()) as usize;
    DECOMPRESSOR.with(|d| -> Result<Vec<u8>> {
        let mut d = d.borrow_mut();
        if d.is_none() {
            *d = Some(zstd::bulk::Decompressor::new()?);
        }
        let out = d.as_mut().unwrap().decompress(&bytes[4..], raw)?;
        Ok(out)
    })
}

/// Walk the complete records of a segment image from `pos`:
/// `f(id, payload offset, payload len, flags)`. Stops at a torn tail.
/// Returns the end of the last complete record.
pub(crate) fn scan_records(map: &[u8], mut pos: usize, mut f: impl FnMut(ObjectId, u64, u32, u8)) -> usize {
    while pos + HEADER <= map.len() {
        let mut h = [0u8; 32];
        h.copy_from_slice(&map[pos..pos + 32]);
        let plen = u32::from_le_bytes(map[pos + 32..pos + 36].try_into().unwrap());
        let flags = map[pos + 36];
        let end = pos + HEADER + plen as usize;
        if end > map.len() {
            break; // torn tail
        }
        f(ObjectId(h), (pos + HEADER) as u64, plen, flags);
        pos = end;
    }
    pos
}

struct Reader<'a> {
    d: &'a [u8],
    p: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let s = self.d.get(self.p..self.p + n)?;
        self.p += n;
        Some(s)
    }
    fn u16(&mut self) -> Option<u16> {
        Some(u16::from_le_bytes(self.take(2)?.try_into().ok()?))
    }
    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }
    fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }
}

/// Leftovers of an interrupted repack (`.gc-tmp-*`) or atomic write
/// (`.<name>.tmp-<pid>-<n>`, see `fsutil::atomic_write`).
fn is_stale_tmp(name: &str) -> bool {
    name.starts_with(GC_TMP_PREFIX) || (name.starts_with('.') && name.contains(".tmp-"))
}

fn session_id() -> String {
    let mut h = blake3::Hasher::new();
    h.update(&std::process::id().to_le_bytes());
    h.update(&mlc_protocol::now_ms().to_le_bytes());
    let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    h.update(&t.as_nanos().to_le_bytes());
    static C: AtomicU64 = AtomicU64::new(0);
    h.update(&C.fetch_add(1, Ordering::Relaxed).to_le_bytes());
    crate::id::to_hex(&h.finalize().as_bytes()[..6])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn put_get_reopen() {
        let d = tempfile::tempdir().unwrap();
        let big = vec![b'x'; 10_000];
        let (a, b) = {
            let s = ObjectStore::open(d.path()).unwrap();
            let a = s.put(ObjectKind::Blob, b"hello").unwrap();
            let b = s.put(ObjectKind::Blob, &big).unwrap();
            assert_eq!(s.put(ObjectKind::Blob, b"hello").unwrap(), a);
            assert_eq!(s.get(&a).unwrap(), (ObjectKind::Blob, b"hello".to_vec()));
            assert_eq!(s.get(&b).unwrap().1, big);
            (a, b)
        };
        // reopen without checkpoint: full scan
        let s = ObjectStore::open(d.path()).unwrap();
        assert_eq!(s.get(&a).unwrap().1, b"hello");
        assert_eq!(s.get(&b).unwrap().1, big);
        let c = s.put(ObjectKind::Tree, b"tree-ish").unwrap();
        s.checkpoint().unwrap();
        let e = s.put(ObjectKind::Blob, b"after checkpoint").unwrap();
        drop(s);
        let s = ObjectStore::open(d.path()).unwrap();
        assert_eq!(s.len(), 4);
        assert_eq!(s.get(&c).unwrap().0, ObjectKind::Tree);
        assert_eq!(s.get(&e).unwrap().1, b"after checkpoint");
        assert!(s.verify(&b).unwrap());
    }

    #[test]
    fn body_len_without_reading() {
        let d = tempfile::tempdir().unwrap();
        let s = ObjectStore::open(d.path()).unwrap();
        let small = s.put(ObjectKind::Blob, b"hello").unwrap(); // stored raw
        let big = s.put(ObjectKind::Blob, &vec![b'x'; 10_000]).unwrap(); // compressed
        let empty = s.put(ObjectKind::Blob, b"").unwrap();
        assert_eq!(s.body_len(&small).unwrap(), 5);
        assert_eq!(s.body_len(&big).unwrap(), 10_000);
        assert_eq!(s.body_len(&empty).unwrap(), 0);
        assert!(matches!(s.body_len(&ObjectId::compute(ObjectKind::Blob, b"nope")), Err(VcsError::NotFound(_))));
        drop(s);
        let s = ObjectStore::open(d.path()).unwrap();
        assert_eq!(s.body_len(&big).unwrap(), 10_000);
    }

    #[test]
    fn torn_tail_is_ignored() {
        let d = tempfile::tempdir().unwrap();
        let a = {
            let s = ObjectStore::open(d.path()).unwrap();
            s.put(ObjectKind::Blob, b"complete").unwrap()
        };
        let seg = std::fs::read_dir(d.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .find(|e| e.file_name().to_string_lossy().starts_with("seg-"))
            .unwrap()
            .path();
        let mut f = OpenOptions::new().append(true).open(&seg).unwrap();
        f.write_all(&[1u8; 40]).unwrap();
        let s = ObjectStore::open(d.path()).unwrap();
        assert_eq!(s.len(), 1);
        assert_eq!(s.get(&a).unwrap().1, b"complete");
    }

    // ───────────── M1: slots, tombstones, checkpoint v2, generations, barrier ─────────────

    fn blob(s: &ObjectStore, x: &str) -> ObjectId {
        s.put(ObjectKind::Blob, x.as_bytes()).unwrap()
    }

    /// Copy `id`'s record into a brand-new segment and point the index at the
    /// copy: what the M3 repack + relocate steps do. Returns (old, new) slots.
    fn relocate(s: &ObjectStore, id: &ObjectId) -> (u32, u32) {
        let loc = s.loc(id).unwrap();
        let seg = s.segments.read()[loc.seg as usize].clone().unwrap();
        let data = std::fs::read(&seg.path).unwrap();
        let rec = &data[loc.off as usize - HEADER..(loc.off + loc.len as u64) as usize];
        let n = s.next_writer.fetch_add(1, Ordering::Relaxed);
        let comp = zstd::bulk::Compressor::new(1).unwrap();
        let mut w = s.new_segment(format!("{}reloc{n}", s.session), 0, comp).unwrap();
        w.file.write_all(rec).unwrap();
        let new = Loc { seg: w.seg, off: HEADER as u64, ..loc };
        s.index.insert(*id, new);
        let slot = w.seg;
        drop(w); // closed
        (loc.seg, slot)
    }

    fn write_v1_checkpoint(s: &ObjectStore, skip: &ObjectId) {
        // The pre-M1 writer: every slot listed, entries use slots directly.
        let segs: Vec<Arc<Segment>> = s.segments.read().iter().map(|x| x.clone().unwrap()).collect();
        let mut out = Vec::new();
        out.extend_from_slice(CKPT_MAGIC_V1);
        out.extend_from_slice(&(segs.len() as u32).to_le_bytes());
        for seg in &segs {
            out.extend_from_slice(&(seg.name.len() as u16).to_le_bytes());
            out.extend_from_slice(seg.name.as_bytes());
            out.extend_from_slice(&std::fs::metadata(&seg.path).unwrap().len().to_le_bytes());
        }
        let entries: Vec<(ObjectId, Loc)> = s.index_entries().into_iter().filter(|(id, _)| id != skip).collect();
        out.extend_from_slice(&(entries.len() as u64).to_le_bytes());
        for (id, l) in entries {
            out.extend_from_slice(&id.0);
            out.extend_from_slice(&l.seg.to_le_bytes());
            out.extend_from_slice(&l.off.to_le_bytes());
            out.extend_from_slice(&l.len.to_le_bytes());
            out.push(l.flags);
        }
        std::fs::write(s.dir.join(CKPT_NAME), out).unwrap();
    }

    #[test]
    fn checkpoint_v1_still_loads_and_v2_is_written() {
        let d = tempfile::tempdir().unwrap();
        let (ids, skipped) = {
            let s = ObjectStore::open(d.path()).unwrap();
            let mut ids: Vec<ObjectId> = (0..50).map(|i| blob(&s, &format!("first {i}"))).collect();
            // A second segment: a session holds the pooled writer meanwhile.
            let mut w = s.writer();
            w.put(ObjectKind::Blob, b"session one").unwrap();
            ids.push(blob(&s, "while the session is out"));
            drop(w);
            assert_eq!(s.stats().segments, 2);
            let skipped = ids[7];
            write_v1_checkpoint(&s, &skipped);
            (ids, skipped)
        };
        // The v1 checkpoint claims both segments fully scanned, so the entry it
        // omits is not found again: proof that it was loaded, not rescanned.
        let s = ObjectStore::open(d.path()).unwrap();
        assert!(!s.contains(&skipped));
        for id in ids.iter().filter(|i| **i != skipped) {
            assert!(s.get(id).is_ok());
        }
        assert_eq!(s.len(), 51 - 1 + 1 - 1 + 1, "50 + session blob + pooled blob - skipped");
        s.checkpoint().unwrap();
        let data = std::fs::read(d.path().join(CKPT_NAME)).unwrap();
        assert_eq!(&data[..8], CKPT_MAGIC);
        drop(s);
        let s = ObjectStore::open(d.path()).unwrap();
        assert_eq!(s.len(), 51);
        // A corrupt checkpoint means a full rescan, which finds everything.
        std::fs::write(d.path().join(CKPT_NAME), b"MLCIDX02garbage").unwrap();
        drop(s);
        let s = ObjectStore::open(d.path()).unwrap();
        assert_eq!(s.len(), 52);
        assert!(s.contains(&skipped));
    }

    #[test]
    fn tombstoned_slots_get_retry_and_v2_skips_them() {
        let d = tempfile::tempdir().unwrap();
        let s = ObjectStore::open(d.path()).unwrap();
        let a = blob(&s, "relocated object");
        let gone = blob(&s, "condemned, same segment");
        s.seal_generation().unwrap(); // closes the pooled writer
        let (old, new) = relocate(&s, &a);
        assert_ne!(old, new);
        let path = s.retire_segment(old).unwrap();
        assert!(s.retire_segment(old).is_err(), "tombstones stay tombstones");
        assert_eq!(s.get(&a).unwrap().1, b"relocated object", "relocated copy is read");
        // Not relocated: slot tombstoned and the Loc is unchanged -> NotFound, not Corrupt.
        assert!(matches!(s.get(&gone), Err(VcsError::NotFound(_))), "{:?}", s.get(&gone));
        // A stale Loc pointing at the tombstone resolves through the index.
        let old_loc = Loc { seg: old, off: HEADER as u64, len: 1, flags: 0 };
        assert!(s.read_at(&a, &old_loc).unwrap().is_none());
        // Slots are never reused.
        let fresh = blob(&s, "after the retirement");
        assert!(s.loc(&fresh).unwrap().seg > new);
        assert_eq!(s.stats().segments, s.live_segments().len() as u64);
        assert!(s.live_segments().iter().all(|(slot, _)| *slot != old));
        // Checkpoint v2 lists live segments only; the condemned entry pointing
        // at the tombstone is dropped. Move the retired file out (cruft).
        s.index.remove(&gone);
        s.checkpoint().unwrap();
        std::fs::create_dir_all(d.path().join(CRUFT_DIR)).unwrap();
        std::fs::rename(&path, d.path().join(CRUFT_DIR).join("1-retired")).unwrap();
        let n = s.len();
        drop(s);
        let s = ObjectStore::open(d.path()).unwrap();
        assert_eq!(s.len(), n);
        assert_eq!(s.get(&a).unwrap().1, b"relocated object");
        assert!(!s.contains(&gone), "cruft is never indexed");
        assert!(s.get(&fresh).is_ok());
    }

    #[test]
    fn retire_requires_a_closed_segment_and_mapping_failure_retries() {
        let d = tempfile::tempdir().unwrap();
        let s = ObjectStore::open(d.path()).unwrap();
        let a = blob(&s, "pooled writer's segment");
        let slot = s.loc(&a).unwrap().seg;
        assert!(s.retire_segment(slot).is_err(), "a pooled writer still appends to it");
        s.seal_generation().unwrap();
        // File moved away before anyone mapped it (fresh store: no cached map).
        let path = s.segments.read()[slot as usize].as_ref().unwrap().path.clone();
        drop(s);
        let s = ObjectStore::open(d.path()).unwrap();
        std::fs::rename(&path, d.path().join("elsewhere")).unwrap();
        assert!(matches!(s.get(&a), Err(VcsError::NotFound(_))));
        std::fs::rename(d.path().join("elsewhere"), &path).unwrap();
        assert_eq!(s.get(&a).unwrap().1, b"pooled writer's segment");
        // Once mapped, the mapping outlives a rename (Unix semantics) ...
        std::fs::rename(&path, d.path().join("elsewhere")).unwrap();
        assert!(s.get(&a).is_ok());
        // ... until the slot is retired: the store's map is released.
        let slot = s.loc(&a).unwrap().seg;
        s.retire_segment(slot).unwrap();
        assert!(matches!(s.get(&a), Err(VcsError::NotFound(_))));
    }

    #[test]
    fn open_ignores_cruft_and_removes_stale_tmp() {
        let d = tempfile::tempdir().unwrap();
        let a = {
            let s = ObjectStore::open(d.path()).unwrap();
            blob(&s, "live")
        };
        let seg = std::fs::read_dir(d.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .find(|e| e.file_name().to_string_lossy().starts_with("seg-"))
            .unwrap()
            .path();
        // A cruft copy (records!) and an interrupted repack output.
        std::fs::create_dir_all(d.path().join(CRUFT_DIR)).unwrap();
        let s2 = ObjectStore::open(d.path().join("other")).unwrap();
        let b = blob(&s2, "only in cruft");
        drop(s2);
        let other_seg = std::fs::read_dir(d.path().join("other"))
            .unwrap()
            .filter_map(|e| e.ok())
            .find(|e| e.file_name().to_string_lossy().starts_with("seg-"))
            .unwrap()
            .path();
        std::fs::copy(&other_seg, d.path().join(CRUFT_DIR).join("3-seg-old")).unwrap();
        std::fs::copy(&other_seg, d.path().join(".gc-tmp-3-0")).unwrap();
        std::fs::write(d.path().join(".index.ckpt.tmp-999-1"), b"half").unwrap();
        let s = ObjectStore::open(d.path()).unwrap();
        assert!(s.contains(&a));
        assert!(!s.contains(&b), "neither cruft nor tmp files are segments");
        assert!(!d.path().join(".gc-tmp-3-0").exists(), "stale repack output removed");
        assert!(!d.path().join(".index.ckpt.tmp-999-1").exists());
        assert!(d.path().join(CRUFT_DIR).join("3-seg-old").exists(), "cruft is left for expiry/recovery");
        assert!(seg.exists());
        assert_eq!(s.stats().segments, 1);
    }

    #[test]
    fn generations_rotate_seal_and_persist_the_watermark() {
        let d = tempfile::tempdir().unwrap();
        let s = ObjectStore::open(d.path()).unwrap();
        // A session that stays checked out across the first watermark.
        let mut w = s.writer();
        let ws = w.put(ObjectKind::Blob, b"in a session").unwrap();
        let lws = s.loc(&ws).unwrap();
        let a = blob(&s, "before the first watermark"); // pooled writer
        let la = s.loc(&a).unwrap();
        assert_ne!(la.seg, lws.seg);
        // Preview: nothing recorded yet, written after open -> young; the pooled
        // writer's segment counts as sealed (a real cycle rotates it away), the
        // checked-out session's does not.
        let v = s.gen_preview();
        assert_eq!(v.generation, 0);
        assert!(!v.is_old(&la) && v.is_sealed(la.seg));
        assert!(!v.is_sealed(lws.seg));

        let v1 = s.seal_generation().unwrap();
        assert_eq!(v1.generation, 1);
        assert!(!v1.is_old(&la), "cycle 1 compares against the open watermark only");
        assert!(v1.is_sealed(la.seg), "pooled writer rotated: closed and sealed");
        assert!(!v1.is_sealed(lws.seg), "session segment skipped");
        assert_eq!(s.segments.read()[la.seg as usize].as_ref().unwrap().state.load(Ordering::Relaxed), SEG_CLOSED);
        // Writes after the watermark go to a fresh segment.
        let b = blob(&s, "after the first watermark");
        let lb = s.loc(&b).unwrap();
        assert!(lb.seg > la.seg && lb.seg != lws.seg);
        // The session writes on (same segment) and returns its writer: closed.
        let ws2 = w.put(ObjectKind::Blob, b"in a session, later").unwrap();
        let lws2 = s.loc(&ws2).unwrap();
        assert_eq!(lws2.seg, lws.seg);
        drop(w);
        assert_eq!(s.segments.read()[lws.seg as usize].as_ref().unwrap().state.load(Ordering::Relaxed), SEG_CLOSED);

        let v2 = s.seal_generation().unwrap();
        assert_eq!(v2.generation, 2);
        assert!(v2.is_old(&la) && v2.is_sealed(la.seg), "below watermark 1: condemnable by cycle 2");
        assert!(v2.is_old(&lws), "session record written before watermark 1");
        assert!(!v2.is_old(&lws2), "session record written after watermark 1");
        assert!(v2.is_sealed(lws.seg), "closed since: sealed now");
        assert!(!v2.is_old(&lb) && v2.is_sealed(lb.seg), "after watermark 1: young in cycle 2");
        let st: GcStateFile = serde_json::from_slice(&std::fs::read(d.path().join(GC_STATE_NAME)).unwrap()).unwrap();
        assert_eq!((st.version, st.generation), (GC_STATE_VERSION, 2));
        assert_eq!(st.watermark.len(), s.live_segments().len());
        // Hot path: dedup hits below the latest watermark are logged.
        let before = s.gc.len();
        blob(&s, "after the first watermark");
        assert_eq!(s.gc.len(), before + 1, "b is below watermark 2");
        let c = blob(&s, "brand new");
        blob(&s, "brand new");
        assert_eq!(s.gc.len(), before + 1, "a hit on young data is not logged");
        let _ = c;
        drop(s);
        // Reopen: the generation survives; everything present is old and sealed.
        let s = ObjectStore::open(d.path()).unwrap();
        let v = s.gen_preview();
        assert_eq!(v.generation, 2);
        for (_, l) in s.index_entries() {
            assert!(v.is_old(&l) && v.is_sealed(l.seg));
        }
        let before = s.gc.len();
        blob(&s, "brand new");
        assert_eq!(s.gc.len(), before + 1, "pre-open data is old: hits are logged");
    }

    #[test]
    fn barrier_logs_new_records_and_hits_while_active() {
        let d = tempfile::tempdir().unwrap();
        let s = ObjectStore::open(d.path()).unwrap();
        let young = blob(&s, "young");
        assert_eq!(s.gc.len(), 0);
        {
            let _a = s.gc.activate();
            blob(&s, "young"); // dedup hit
            let n = blob(&s, "new during the cycle");
            let mut w = s.writer();
            w.put(ObjectKind::Blob, b"young").unwrap();
            let m = w.put(ObjectKind::Tree, b"session record").unwrap();
            assert!(s.touch(&young));
            assert!(!s.touch(&ObjectId([3; 32])));
            let mut cur = crate::gc::barrier::LogCursor::default();
            let mut got = s.gc.read_since(&mut cur);
            got.sort();
            let mut want = vec![young, n, m];
            want.sort();
            assert_eq!(got, want, "deduplicated");
            assert_eq!(s.gc.logged_total(), 5);
        }
        let before = s.gc.len();
        blob(&s, "young");
        assert_eq!(s.gc.len(), before, "inactive again");
    }

    #[test]
    fn dedup_against_a_removed_object_writes_a_fresh_copy() {
        let d = tempfile::tempdir().unwrap();
        let s = ObjectStore::open(d.path()).unwrap();
        let a = blob(&s, "condemned then rewritten");
        s.seal_generation().unwrap();
        s.seal_generation().unwrap();
        let old = s.loc(&a).unwrap();
        // What finalize does under the exclusive gate (M3).
        {
            let _g = s.gc.gate_exclusive();
            s.index.remove(&a);
        }
        assert!(!s.touch(&a));
        assert_eq!(blob(&s, "condemned then rewritten"), a);
        let new = s.loc(&a).unwrap();
        assert_ne!(new.seg, old.seg, "a fresh record, not a resurrection");
        assert_eq!(s.get(&a).unwrap().1, b"condemned then rewritten");
    }

    #[test]
    fn a_checkpoint_racing_writers_loses_no_record() {
        // Records whose index insert lands in a DashMap shard the checkpoint
        // has already visited, while a later record of the same segment is
        // seen: the scan start must not skip the former (`Segment::indexed`).
        for round in 0..20 {
            let d = tempfile::tempdir().unwrap();
            let s = ObjectStore::open(d.path()).unwrap();
            let stop = std::sync::atomic::AtomicBool::new(false);
            let ids: Vec<ObjectId> = std::thread::scope(|sc| {
                let ck = sc.spawn(|| {
                    while !stop.load(Ordering::Relaxed) {
                        s.checkpoint().unwrap();
                    }
                });
                let hs: Vec<_> = (0..4)
                    .map(|t| {
                        let s = &s;
                        let stop = &stop;
                        sc.spawn(move || {
                            let mut v = Vec::new();
                            for i in 0..4000 {
                                if i == 3000 && t == 0 {
                                    stop.store(true, Ordering::Relaxed); // last checkpoint races the rest
                                }
                                v.push(blob(s, &format!("r{round} t{t} {i}")));
                            }
                            v
                        })
                    })
                    .collect();
                let ids = hs.into_iter().flat_map(|h| h.join().unwrap()).collect();
                ck.join().unwrap();
                ids
            });
            drop(s); // no final checkpoint: the racing one is what open loads
            let s = ObjectStore::open(d.path()).unwrap();
            assert_eq!(s.len(), ids.len(), "round {round}");
            for id in &ids {
                assert!(s.contains(id));
            }
        }
    }

    #[test]
    fn a_segment_shorter_than_its_checkpoint_only_loses_its_tail() {
        // A power loss can cut an unsynced segment tail that a (durable)
        // checkpoint already covers. The rest of the checkpoint must stand: a
        // full rescan would re-index records a GC finalize removed from the
        // other (sealed, fsynced) segments, whose children may be in cruft.
        let d = tempfile::tempdir().unwrap();
        let s = ObjectStore::open(d.path()).unwrap();
        let keep = blob(&s, "keep");
        let gone = blob(&s, "condemned");
        s.seal_generation().unwrap(); // closes (and fsyncs) segment A
        let b1 = blob(&s, "b1 survives");
        let b2 = blob(&s, "b2 is cut by the power loss");
        assert_ne!(s.loc(&b1).unwrap().seg, s.loc(&keep).unwrap().seg);
        {
            let _g = s.gc.gate_exclusive();
            s.index.remove(&gone); // condemned by a finalize
        }
        s.checkpoint().unwrap();
        let l2 = s.loc(&b2).unwrap();
        let bpath = s.segments.read()[l2.seg as usize].as_ref().unwrap().path.clone();
        drop(s);
        let f = OpenOptions::new().write(true).open(&bpath).unwrap();
        f.set_len(l2.off - HEADER as u64 + 10).unwrap(); // torn inside b2's header
        drop(f);
        let s = ObjectStore::open(d.path()).unwrap();
        assert!(!s.contains(&gone), "a condemned record was re-indexed");
        assert_eq!(s.get(&keep).unwrap().1, b"keep");
        assert_eq!(s.get(&b1).unwrap().1, b"b1 survives");
        assert!(!s.contains(&b2), "lost with the tail");
        assert_eq!(s.len(), 2);
        // New writes and a checkpoint round trip.
        let c = blob(&s, "after");
        s.checkpoint().unwrap();
        drop(s);
        let s = ObjectStore::open(d.path()).unwrap();
        assert_eq!(s.len(), 3);
        assert!(s.contains(&c) && !s.contains(&gone));
    }

    #[test]
    fn concurrent_puts_during_seal_lose_nothing() {
        let d = tempfile::tempdir().unwrap();
        let s = ObjectStore::open(d.path()).unwrap();
        let stop = std::sync::atomic::AtomicBool::new(false);
        let ids: Vec<ObjectId> = std::thread::scope(|sc| {
            let hs: Vec<_> = (0..4)
                .map(|t| {
                    let s = &s;
                    sc.spawn(move || {
                        let mut v = Vec::new();
                        // At least two seals meet the puts, also where each waits long for the disk.
                        for i in 0.. {
                            if i >= 3000 && s.generation() > 1 {
                                break;
                            }
                            if i % 3 == 0 {
                                let mut w = s.writer();
                                v.push(w.put(ObjectKind::Blob, format!("s {t} {i}").as_bytes()).unwrap());
                            } else {
                                v.push(blob(s, &format!("p {t} {i}")));
                            }
                        }
                        v
                    })
                })
                .collect();
            sc.spawn(|| {
                while !stop.load(Ordering::Relaxed) {
                    s.seal_generation().unwrap();
                    std::thread::yield_now();
                }
            });
            let ids = hs.into_iter().flat_map(|h| h.join().unwrap()).collect();
            stop.store(true, Ordering::Relaxed);
            ids
        });
        s.sync().unwrap();
        assert!(s.generation() > 1);
        for id in &ids {
            assert!(s.get(id).is_ok());
        }
        // Every segment that is not open is closed; nothing pooled leaks a stale rotation.
        let rot = s.rotation.load(Ordering::Relaxed);
        assert!(s.pool.lock().iter().all(|w| w.rotation == rot));
        s.checkpoint().unwrap();
        drop(s);
        let s = ObjectStore::open(d.path()).unwrap();
        assert_eq!(s.len(), ids.len());
    }

    #[test]
    fn an_object_damaged_in_a_crash_is_written_again() {
        let d = tempfile::tempdir().unwrap();
        let bodies: [&[u8]; 3] = [b"first", b"second", &[b'x'; 5000]];
        let ids = {
            let s = ObjectStore::open(d.path()).unwrap();
            bodies.map(|b| s.put(ObjectKind::Blob, b).unwrap())
        };
        let seg = std::fs::read_dir(d.path()).unwrap().next().unwrap().unwrap().path();
        let mut data = std::fs::read(&seg).unwrap();
        let second = HEADER + bodies[0].len() + HEADER;
        data[second..second + bodies[1].len()].fill(0);
        std::fs::write(&seg, data).unwrap();

        let s = ObjectStore::open(d.path()).unwrap();
        assert_eq!(ids.map(|id| s.contains(&id)), [true, false, true]);
        s.put(ObjectKind::Blob, bodies[1]).unwrap();
        s.checkpoint().unwrap();
        drop(s);
        let s = ObjectStore::open(d.path()).unwrap();
        for (id, body) in ids.iter().zip(bodies) {
            assert_eq!(s.get(id).unwrap().1, body);
            assert_eq!(s.body_len(id).unwrap(), body.len() as u64);
        }
    }

    fn is_synced(s: &Segment) -> bool { *s.synced.lock() == s.written.load(Ordering::Acquire) }

    /// The power fails right after the index was saved, while others were writing.
    #[test]
    fn the_saved_index_knows_only_what_is_on_disk() {
        let d = tempfile::tempdir().unwrap();
        let s = ObjectStore::open(d.path()).unwrap();
        let (mut a, mut b) = (s.writer(), s.writer());
        let early = a.put(ObjectKind::Blob, b"early").unwrap();
        b.put(ObjectKind::Blob, b"in the other segment").unwrap();
        let segs: Vec<Arc<Segment>> = s.segments.read().iter().flatten().cloned().collect();
        // The segments are synced one after the other. Stop before the second...
        let stop = segs[1].synced.lock();
        let (late, on_disk) = std::thread::scope(|t| {
            let saving = t.spawn(|| s.checkpoint().unwrap());
            while !is_synced(&segs[0]) && !saving.is_finished() {
                std::thread::yield_now();
            }
            assert!(s.ckpt_lock.is_locked(), "somebody else could save at the same time");
            // ...and write to the first, which is done: something new, and once
            // more what somebody else has stored at the same time.
            let on_disk = std::fs::metadata(&segs[0].path).unwrap().len() as usize;
            let late = a.put(ObjectKind::Blob, b"late").unwrap();
            s.write_record(a.w.as_mut().unwrap(), early, ObjectKind::Blob, b"early").unwrap();
            drop(stop);
            saving.join().unwrap();
            (late, on_disk)
        });
        drop((a, b));
        drop(s);
        let mut data = std::fs::read(&segs[0].path).unwrap();
        data[on_disk..].fill(0);
        std::fs::write(&segs[0].path, data).unwrap();
        let s = ObjectStore::open(d.path()).unwrap();
        assert_eq!([early, late].map(|id| s.contains(&id)), [true, false]);
    }

    /// Somebody else has written a file and not synced it yet. Whoever moves a branch
    /// may rely on that.
    #[tokio::test]
    async fn a_branch_moves_only_to_what_is_on_disk() {
        use crate::{RefUpdate, Repo};
        use mlc_protocol::Author::Human;
        let d = tempfile::tempdir().unwrap();
        let repo = Repo::init_or_open(d.path().join("vcs")).unwrap();
        let dir = d.path().join("dir");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("imported"), "").unwrap();
        repo.create_empty_branch("main", None).unwrap();
        let commit = |branch: &str, file: &str| repo.commit_files(branch, &[(file.into(), Some(b"1".to_vec()))], Human, "edit").unwrap().id;
        let one = commit("main", "one");
        for branch in ["beside", "work"] {
            repo.create_branch(branch, "main", None).unwrap();
        }
        commit("beside", "beside");
        let two = commit("main", "two");
        let work = repo.workspace("work", d.path().join("work")).await.unwrap();
        std::fs::write(d.path().join("work/new"), "").unwrap();
        let mut other = repo.store().writer();
        let mut check = |what: &str| {
            let all_synced = || repo.store().segments.read().iter().flatten().all(|s| is_synced(s));
            assert!(all_synced(), "{what}");
            other.put(ObjectKind::Blob, what.as_bytes()).unwrap();
            assert!(!all_synced());
        };
        repo.store().sync().unwrap();
        check("at first");
        commit("main", "three");
        check("a commit");
        work.commit(Human, "new").await.unwrap().unwrap();
        check("the commit of a working copy");
        repo.import_dir(&dir, "imported", Human, "import").unwrap();
        check("an import");
        repo.merge("main", "beside").unwrap();
        check("a merge");
        repo.reset_branch("main", one).unwrap();
        repo.push(&[RefUpdate { branch: "main".into(), old: one, new: two, force: false }]).unwrap();
        check("a push");
    }
}
