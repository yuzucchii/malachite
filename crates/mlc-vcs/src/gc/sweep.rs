//! The sweep half of a GC cycle (plan §2.5 steps 3–8) plus cruft recovery and
//! checkout-cache release.
//!
//! Crash ordering (every step leaves a state that reopens without losing a
//! live object):
//!
//! * finalize (step 2) only changes memory: a crash re-indexes the condemned
//!   records from their segments on open (over-retention);
//! * repack (4) writes `.gc-tmp-*` (removed by open), fsyncs and renames it to
//!   `seg-gc-*`: a crash leaves duplicates, and open's `or_insert` keeps one
//!   valid copy;
//! * relocate (5) changes memory only;
//! * the checkpoint (6) lists the source segments as fully scanned with no
//!   entry in them: a crash before they leave re-indexes none of their dead
//!   records, and once a source is gone its row is skipped (open does not fall
//!   back to a full rescan, and condemned objects stay gone);
//! * retire (7) renames each source file into `objects/cruft/<cycle>-<name>`
//!   (zero copy; open never indexes cruft), then tombstones its slot. A
//!   source that cannot be moved stays a live (empty) segment and is retried
//!   by the next sweep;
//! * expiry (8) deletes cruft older than the TTL.
//!
//! Edge sidecars (M5, `edges`) are caches and never part of the crash
//! argument: a repack output's sidecar is written after the output is renamed
//! into place, a retired segment's sidecar is removed after the segment moved
//! to cruft, and the next sweep removes any orphan a crash left behind.
//!
//! Relocate, checkpoint and retire run under the store's checkpoint lock, so a
//! concurrent `checkpoint()` (e.g. after an import) can never be the last one
//! written before a segment leaves while describing pre-relocation entries.

use super::edges::{self, EdgeBuilder, children_from_record};
use super::snapshot::{BitSet, ObjIdx, Snapshot};
use super::{CycleMark, GcOptions, GcReport, Step, fault, mark_cycle};
use crate::error::{IoCtx, Result, VcsError};
use crate::id::{ObjectId, ObjectKind};
use crate::repo::Repo;
use crate::store::{CRUFT_DIR, GC_TMP_PREFIX, GenView, HEADER, Loc, ObjectStore, decode_payload, scan_records};
use memmap2::Mmap;
use rayon::prelude::*;
use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

/// Repack a sealed segment whose live bytes are below this share of its size.
const LIVE_RATIO: f64 = 0.5;
/// Sealed segments smaller than this are merged (segment sprawl: every process
/// run starts new writers), as long as at least two segments get repacked.
const SMALL_SEGMENT: u64 = 16 << 20;
/// Target live bytes per repack output.
const SHARD_TARGET: u64 = 256 << 20;
/// Leftover `checkouts/.tmp-*` / `.gc-del-*` directories older than this
/// are removed (nobody writes one for that long).
const CHECKOUT_TMP_TTL: Duration = Duration::from_secs(24 * 60 * 60);

fn ms(t: SystemTime) -> u64 {
    t.duration_since(SystemTime::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

// ───────────────────────────── selection (step 3) ─────────────────────────────

/// A sealed segment the sweep retires.
pub(crate) struct Pick {
    pub(crate) slot: u32,
    file_len: u64,
    live_bytes: u64,
    /// Surviving records, by offset (copied into the output).
    live: Vec<ObjIdx>,
    /// Every snapshot record in the slot (checked before retiring).
    all: Vec<ObjIdx>,
}

pub(crate) struct RepackPlan {
    pub(crate) picks: Vec<Pick>,
    /// Output shards: indices into `picks` (those with live records), each
    /// written to one new segment. Disjoint by source segment.
    pub(crate) shards: Vec<Vec<usize>>,
}

/// Choose the sealed segments to repack: no live record left, live bytes
/// below [`LIVE_RATIO`] of the file, or small (merged when at least two
/// segments get repacked); `aggressive` takes every sealed segment.
pub(crate) fn plan_repack(
    store: &ObjectStore,
    snap: &Snapshot,
    view: &GenView,
    condemned: &BitSet,
    aggressive: bool,
) -> RepackPlan {
    // Sealed, closed segments and their sizes, by slot (dense: slots are
    // small integers and this is indexed once per object).
    let segs = store.live_segments();
    let width = segs.iter().map(|(s, _)| *s as usize + 1).max().unwrap_or(0);
    let mut cand: Vec<Option<(u64, u64)>> = vec![None; width]; // slot -> (file len, live bytes)
    for (slot, _) in segs {
        if !view.is_sealed(slot) {
            continue;
        }
        let Some(path) = store.closed_segment_path(slot) else { continue };
        match std::fs::metadata(&path) {
            Ok(m) => {
                cand[slot as usize] = Some((m.len(), 0));
            }
            Err(e) => tracing::warn!("gc: cannot stat {}: {e}", path.display()),
        }
    }
    for (i, l) in snap.loc.iter().enumerate() {
        if !condemned.get(i)
            && let Some(Some(c)) = cand.get_mut(l.seg as usize)
        {
            c.1 += l.record_bytes();
        }
    }
    let mut chosen: Vec<u32> = Vec::new();
    let mut small: Vec<u32> = Vec::new();
    for (slot, &(file_len, live)) in cand.iter().enumerate().filter_map(|(s, c)| Some((s as u32, c.as_ref()?))) {
        if live == 0 || aggressive || (live as f64) < LIVE_RATIO * file_len as f64 {
            chosen.push(slot);
        } else if file_len < SMALL_SEGMENT {
            small.push(slot);
        }
    }
    let stat = |s: u32| cand[s as usize].expect("a candidate");
    let copying = chosen.iter().filter(|&&s| stat(s).1 > 0).count();
    if small.len() + copying >= 2 {
        chosen.extend(small);
    }
    chosen.sort_unstable();
    let mut pos: Vec<Option<usize>> = vec![None; width];
    for (k, &s) in chosen.iter().enumerate() {
        pos[s as usize] = Some(k);
    }
    let mut picks: Vec<Pick> = chosen
        .iter()
        .map(|&slot| Pick { slot, file_len: stat(slot).0, live_bytes: stat(slot).1, live: vec![], all: vec![] })
        .collect();
    for (i, l) in snap.loc.iter().enumerate() {
        if let Some(&Some(k)) = pos.get(l.seg as usize) {
            picks[k].all.push(i as ObjIdx);
            if !condemned.get(i) {
                picks[k].live.push(i as ObjIdx);
            }
        }
    }
    for p in &mut picks {
        p.live.sort_unstable_by_key(|&i| snap.loc[i as usize].off);
    }
    let mut shards: Vec<Vec<usize>> = Vec::new();
    let mut cur: Vec<usize> = Vec::new();
    let mut cur_bytes = 0u64;
    for (k, p) in picks.iter().enumerate() {
        if p.live_bytes == 0 {
            continue;
        }
        if !cur.is_empty() && cur_bytes + p.live_bytes > SHARD_TARGET {
            shards.push(std::mem::take(&mut cur));
            cur_bytes = 0;
        }
        cur.push(k);
        cur_bytes += p.live_bytes;
    }
    if !cur.is_empty() {
        shards.push(cur);
    }
    RepackPlan { picks, shards }
}

// ───────────────────────────── the sweep ─────────────────────────────

/// One real cycle (caller holds the single-flight lock).
pub(crate) fn run(repo: &Repo, opts: &GcOptions, t0: Instant) -> Result<GcReport> {
    let store = repo.store();
    let now = opts.now();
    // Op-log retention first: what it drops is no longer a root (R2).
    let retention = opts.oplog_retention.unwrap_or(repo.options().oplog_retention);
    let compacted = repo.compact_oplog_with(now, retention, repo.options().oplog_keep_per_branch)?;
    // Step 1: a new generation (rotates pooled writers: their segments seal).
    let view = store.seal_generation_at(ms(now))?;
    let cycle = view.generation;
    // Steps 1–2: mark and finalize (condemned ids leave the index).
    let Some(cm) = mark_cycle(repo, opts, &view, true)? else {
        // Finalize did not fit in its gate budget: nothing was condemned.
        // The new watermark and the compacted op log stand (a cycle that
        // condemns nothing is a valid outcome), the barrier log is kept.
        return Ok(super::abandoned(cycle, false, compacted as u64, t0));
    };
    fault(opts, Step::Finalized)?;
    // Step 3.
    let plan = plan_repack(store, &cm.snap, &view, &cm.condemned_bits, opts.aggressive);
    // Step 4.
    let outputs = repack(store, &cm, &plan, cycle, opts.use_edges())?;
    let out_slots: Vec<u32> =
        outputs.iter().map(|o| store.register_segment(o.name.clone(), o.path.clone(), o.len)).collect();
    fault(opts, Step::Repacked)?;
    // Where relocated objects live now (for the next cycle's seed), and the
    // ones whose relocation missed.
    let mut moved: Vec<(ObjIdx, u32, u64)> = Vec::new();
    let mut missed: Vec<ObjIdx> = Vec::new();
    let retired = {
        let _ck = store.ckpt_lock();
        // Step 5.
        for (o, &slot) in outputs.iter().zip(&out_slots) {
            for &(i, off) in &o.moves {
                let from = cm.snap.loc[i as usize];
                // A miss (entry moved or left meanwhile) is caught below.
                if store.relocate(cm.snap.id(i), &from, Loc { seg: slot, off, ..from }) {
                    moved.push((i, slot, off));
                } else {
                    missed.push(i);
                }
            }
        }
        fault(opts, Step::Relocated)?;
        // A source may leave only once no index entry points into it.
        let retirable: Vec<&Pick> = plan
            .picks
            .iter()
            .filter(|p| {
                let stuck = p.all.iter().find(|&&i| store.indexed_in(cm.snap.id(i), p.slot));
                if let Some(&i) = stuck {
                    tracing::warn!("gc: keeping segment slot {}: {} is still indexed there", p.slot, cm.snap.id(i));
                }
                stuck.is_none()
            })
            .collect();
        let slots: Vec<u32> = retirable.iter().map(|p| p.slot).collect();
        // Step 6.
        store.checkpoint_locked()?;
        fault(opts, Step::Checkpointed)?;
        // Step 7.
        let cruft = store.dir().join(CRUFT_DIR);
        if !slots.is_empty() {
            std::fs::create_dir_all(&cruft).at(&cruft)?;
        }
        let mut n = 0u32;
        for &slot in &slots {
            let Some(path) = store.closed_segment_path(slot) else {
                tracing::warn!("gc: segment slot {slot} is no longer a closed live segment; not retiring it");
                continue;
            };
            // Move the file first and tombstone the slot only once it is gone:
            // a segment that stays in place must stay live, so checkpoints
            // keep listing it as fully scanned (otherwise the next open would
            // rescan it and re-index condemned records). The next sweep picks
            // it again (it has no live record).
            if !retire_file(&path, &cruft, cycle, now) {
                continue;
            }
            store.retire_segment(slot)?;
            if let Some(name) = path.file_name() {
                edges::remove(store.dir(), &name.to_string_lossy());
            }
            n += 1;
            if n == 1 {
                fault(opts, Step::RetiredOne)?;
            }
        }
        if n > 0 {
            fsync_dir(store.dir());
            fsync_dir(&cruft);
        }
        n
    };
    fault(opts, Step::Retired)?;
    // Step 8.
    let cruft_bytes = expire_cruft(store.dir(), opts.cruft_ttl, now);
    fault(opts, Step::Expired)?;
    let checkout_bytes_freed = release_checkouts(repo, view.prev_sealed_ms, now, false);
    // The cycle succeeded: its durable-root closure may seed the next one.
    moved.sort_unstable_by_key(|m| m.0);
    missed.sort_unstable();
    cm.save_prev(repo, |i| {
        if missed.binary_search(&i).is_ok() {
            return None;
        }
        match moved.binary_search_by_key(&i, |m| m.0) {
            Ok(k) => Some((moved[k].1, moved[k].2)),
            Err(_) => Some((cm.snap.loc[i as usize].seg, cm.snap.loc[i as usize].off)),
        }
    });
    let report = GcReport {
        cycle,
        dry_run: false,
        objects: cm.snap.len() as u64,
        marked: cm.out.marked,
        condemned: cm.condemned.len() as u64,
        missing: cm.out.missing.len() as u64,
        segments_in: retired,
        segments_out: outputs.len() as u32,
        bytes_freed: cm.condemned_bytes(),
        cruft_bytes,
        oplog_compacted: compacted as u64,
        checkout_bytes_freed,
        mark_ms: cm.mark_ms,
        total_ms: t0.elapsed().as_millis() as u64,
        abandoned: false,
    };
    tracing::info!("gc cycle {cycle} (mark: {:?}): {report:?}", cm.mode);
    Ok(report)
}

/// A finished repack output.
struct Output {
    name: String,
    path: PathBuf,
    len: u64,
    /// (snapshot object, payload offset in the output).
    moves: Vec<(ObjIdx, u64)>,
}

/// Step 4: one rayon task per shard. On any failure every output of this
/// call is removed (none is registered yet) and the error returned.
fn repack(store: &ObjectStore, cm: &CycleMark, plan: &RepackPlan, cycle: u64, sidecars: bool) -> Result<Vec<Output>> {
    let results: Vec<Result<Output>> = plan
        .shards
        .par_iter()
        .enumerate()
        .map(|(k, shard)| write_shard(store, cm, plan, shard, cycle, k, sidecars))
        .collect();
    let mut outputs = Vec::with_capacity(results.len());
    let mut first_err = None;
    for r in results {
        match r {
            Ok(o) => outputs.push(o),
            Err(e) => {
                first_err.get_or_insert(e);
            }
        }
    }
    if let Some(e) = first_err {
        for o in &outputs {
            if let Err(e) = std::fs::remove_file(&o.path) {
                tracing::warn!("gc: cannot remove unused repack output {}: {e}", o.path.display());
            }
            edges::remove(store.dir(), &o.name);
        }
        return Err(e);
    }
    if !outputs.is_empty() {
        fsync_dir(store.dir());
    }
    Ok(outputs)
}

/// Write one repack output (and, with `sidecars`, its edge sidecar: rows
/// copied from the sources' sidecars, or decoded where a source has none).
fn write_shard(
    store: &ObjectStore,
    cm: &CycleMark,
    plan: &RepackPlan,
    shard: &[usize],
    cycle: u64,
    k: usize,
    sidecars: bool,
) -> Result<Output> {
    let dir = store.dir();
    let session = store.session();
    let tmp = dir.join(format!("{GC_TMP_PREFIX}{cycle}-{session}-{k}"));
    let file = OpenOptions::new().create_new(true).write(true).open(&tmp).at(&tmp)?;
    let mut rows = EdgeBuilder::default();
    let written = (|| -> Result<(u64, Vec<(ObjIdx, u64)>)> {
        let mut w = BufWriter::with_capacity(1 << 20, &file);
        let mut len = 0u64;
        let mut moves = Vec::new();
        for &p in shard {
            let pick = &plan.picks[p];
            let map = store
                .map_segment(pick.slot, pick.file_len)?
                .ok_or_else(|| VcsError::Corrupt(format!("gc: segment slot {} vanished during repack", pick.slot)))?;
            for &i in &pick.live {
                let loc = cm.snap.loc[i as usize];
                let (start, end) = ((loc.off - HEADER as u64) as usize, (loc.off + loc.len as u64) as usize);
                let id = cm.snap.id(i);
                if end > map.len() || map[start..start + 32] != id.0 {
                    return Err(VcsError::Corrupt(format!("gc: record of {id} not where the index says")));
                }
                w.write_all(&map[start..end]).at(&tmp)?;
                let off = len + HEADER as u64;
                if sidecars && matches!(loc.kind(), Some(ObjectKind::Tree | ObjectKind::Changeset)) {
                    let children = match cm.edges.lookup(&cm.snap, i) {
                        Some((f, r)) => Some(f.children(r).collect()),
                        None => children_from_record(id, loc.flags, &map[loc.off as usize..end]),
                    };
                    if let Some(c) = children {
                        rows.push(off, *id, c);
                    }
                }
                moves.push((i, off));
                len += (end - start) as u64;
            }
        }
        w.flush().at(&tmp)?;
        drop(w);
        // Always durable before anything points at it, whatever `fsync` says.
        crate::fsutil::fsync(&file).at(&tmp)?;
        Ok((len, moves))
    })();
    drop(file);
    let finish = written.and_then(|(len, moves)| {
        let name = format!("seg-gc-{cycle:06}-{session}-{k:03}");
        let path = dir.join(&name);
        if path.exists() {
            return Err(VcsError::Other(format!("gc: {} already exists", path.display())));
        }
        std::fs::rename(&tmp, &path).at(&path)?;
        if sidecars && let Err(e) = rows.write(dir, &name, len) {
            tracing::warn!("gc: cannot write the edge sidecar of {name}: {e}");
        }
        Ok(Output { name, path, len, moves })
    });
    if finish.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    finish
}

/// Move a retiring segment into `cruft/` (stamped with the cycle's time, which
/// expiry compares against). False if it could not be moved: the caller then
/// keeps the segment live (it is retried by the next sweep).
fn retire_file(path: &Path, cruft: &Path, cycle: u64, now: SystemTime) -> bool {
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let mut dst = cruft.join(format!("{cycle:06}-{name}"));
    let mut n = 0;
    while dst.exists() {
        n += 1;
        dst = cruft.join(format!("{cycle:06}-{name}.{n}"));
    }
    if let Err(e) = std::fs::rename(path, &dst) {
        tracing::warn!("gc: cannot move {} to {}: {e}", path.display(), dst.display());
        return false;
    }
    if let Err(e) = OpenOptions::new().write(true).open(&dst).and_then(|f| f.set_modified(now)) {
        tracing::warn!("gc: cannot stamp {}: {e}", dst.display());
    }
    true
}

fn fsync_dir(dir: &Path) {
    if let Err(e) = File::open(dir).and_then(|f| crate::fsutil::fsync(&f)) {
        tracing::warn!("gc: cannot fsync {}: {e}", dir.display());
    }
}

// ───────────────────────────── cruft (step 8) ─────────────────────────────

fn cruft_files(objects: &Path) -> Vec<(PathBuf, std::fs::Metadata)> {
    let dir = objects.join(CRUFT_DIR);
    let Ok(rd) = std::fs::read_dir(&dir) else { return vec![] };
    rd.filter_map(|e| e.ok())
        .filter_map(|e| Some((e.path(), e.metadata().ok()?)))
        .filter(|(_, m)| m.is_file())
        .collect()
}

/// Bytes currently held in `cruft/`.
pub(crate) fn cruft_bytes(objects: &Path) -> u64 {
    cruft_files(objects).iter().map(|(_, m)| m.len()).sum()
}

/// Delete cruft whose retirement stamp is at least `ttl` old. Returns the
/// bytes left in `cruft/`.
fn expire_cruft(objects: &Path, ttl: Duration, now: SystemTime) -> u64 {
    let mut left = 0;
    for (path, md) in cruft_files(objects) {
        let expired = md.modified().ok().is_some_and(|m| m + ttl <= now);
        if expired {
            match std::fs::remove_file(&path) {
                Ok(()) => {
                    tracing::debug!("gc: expired {}", path.display());
                    continue;
                }
                Err(e) => tracing::warn!("gc: cannot expire {}: {e}", path.display()),
            }
        }
        left += md.len();
    }
    left
}

// ───────────────────────────── checkout caches ─────────────────────────────

fn dir_size(p: &Path) -> u64 {
    let Ok(md) = std::fs::symlink_metadata(p) else { return 0 };
    if !md.is_dir() {
        return md.len();
    }
    std::fs::read_dir(p).map(|rd| rd.filter_map(|e| e.ok()).map(|e| dir_size(&e.path())).sum()).unwrap_or(0)
}

fn modified_ms(p: &Path) -> Option<u64> {
    std::fs::metadata(p).ok()?.modified().ok().map(ms)
}

/// Release `checkouts/<cs>` caches (APFS clone sources) that no persisted
/// workspace uses as its base and that were last used before the previous
/// cycle's watermark (`prev_ms`; `None`: keep everything). Stale `.tmp-*`
/// leftovers go too. Returns the bytes released (dry run: that would be).
///
/// A cache is renamed away first and its use time re-checked: an actor that
/// picked it up meanwhile has stamped it (it touches the cache before cloning)
/// and gets it back; one that looks it up afterwards finds nothing and writes
/// the tree instead (a failed clone falls back the same way).
pub(crate) fn release_checkouts(repo: &Repo, prev_ms: Option<u64>, now: SystemTime, dry_run: bool) -> u64 {
    let root = repo.dir().join("checkouts");
    let Ok(rd) = std::fs::read_dir(&root) else { return 0 };
    let used: HashSet<String> = workspace_bases(repo);
    let mut freed = 0;
    for e in rd.filter_map(|e| e.ok()) {
        let name = e.file_name().to_string_lossy().into_owned();
        let path = e.path();
        if name.starts_with('.') {
            // An interrupted cache build or release.
            let stale = modified_ms(&path).is_some_and(|m| m + (CHECKOUT_TMP_TTL.as_millis() as u64) <= ms(now));
            if stale && (name.starts_with(".tmp-") || name.starts_with(".gc-del-")) {
                let size = dir_size(&path);
                if dry_run || std::fs::remove_dir_all(&path).is_ok() {
                    freed += size;
                }
            }
            continue;
        }
        let Some(prev) = prev_ms else { continue };
        if used.contains(&name) || modified_ms(&path).is_none_or(|m| m >= prev) {
            continue;
        }
        if dry_run {
            freed += dir_size(&path);
            continue;
        }
        let gone = root.join(format!(".gc-del-{name}-{}", ms(SystemTime::now())));
        if std::fs::rename(&path, &gone).is_err() {
            continue;
        }
        if modified_ms(&gone).is_none_or(|m| m >= prev) {
            // Picked up while we looked: put it back (unless rebuilt meanwhile).
            if path.exists() || std::fs::rename(&gone, &path).is_err() {
                let _ = std::fs::remove_dir_all(&gone);
            }
            continue;
        }
        let size = dir_size(&gone);
        match std::fs::remove_dir_all(&gone) {
            Ok(()) => freed += size,
            Err(e) => tracing::warn!("gc: cannot remove checkout cache {}: {e}", gone.display()),
        }
    }
    freed
}

/// Hex ids of the bases of every persisted workspace.
fn workspace_bases(repo: &Repo) -> HashSet<String> {
    let dir = repo.dir().join("workspaces");
    let Ok(rd) = std::fs::read_dir(&dir) else { return HashSet::new() };
    rd.filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "state"))
        .filter_map(|p| std::fs::read(p).ok())
        .filter_map(|b| crate::workspace::state_file_roots(&b))
        .map(|(base, _)| base.to_hex())
        .collect()
}

// ───────────────────────────── recovery (plan §5 Q3) ─────────────────────────────

/// See [`Repo::gc_recover`] (caller holds the single-flight lock, so expiry
/// and retirement do not run meanwhile).
pub(crate) fn recover(repo: &Repo, id: ObjectId) -> Result<usize> {
    let store = repo.store();
    if id.is_null() || store.touch(&id) {
        return Ok(0);
    }
    // Every record no index entry knows: all of cruft, plus records left in
    // live segments (condemned, but their segment was not repacked).
    let mut files: Vec<PathBuf> = cruft_files(store.dir()).into_iter().map(|(p, _)| p).collect();
    files.extend(store.live_segments().into_iter().map(|(_, name)| store.dir().join(name)));
    let mut maps: Vec<Mmap> = Vec::new();
    let mut found: HashMap<ObjectId, (usize, u64, u32, u8)> = HashMap::new();
    for path in files {
        let Ok(f) = File::open(&path) else { continue };
        // SAFETY: segment files are append-only; cruft files are never written.
        let Ok(map) = (unsafe { Mmap::map(&f) }) else { continue };
        let fi = maps.len();
        scan_records(&map, 0, |rid, off, len, flags| {
            if !store.contains(&rid) {
                found.entry(rid).or_insert((fi, off, len, flags));
            }
        });
        maps.push(map);
    }
    let mut w = store.writer();
    let mut recovered = 0usize;
    let mut queue = vec![id];
    let mut seen: HashSet<ObjectId> = HashSet::from([id]);
    while let Some(x) = queue.pop() {
        if store.touch(&x) {
            continue; // still (or again) live: registered with the barrier
        }
        let Some(&(fi, off, len, flags)) = found.get(&x) else {
            if x == id {
                return Err(VcsError::NotFound(format!("object {id} (not in objects/{CRUFT_DIR})")));
            }
            tracing::warn!("gc recover: {x} (referenced by a recovered object) is gone for good");
            continue;
        };
        let kind = ObjectKind::from_u8(flags >> 4).ok_or_else(|| VcsError::Corrupt(format!("cruft record {x} has a bad kind")))?;
        let body = decode_payload(&x, flags, &maps[fi][off as usize..(off + len as u64) as usize])?;
        if ObjectId::compute(kind, &body) != x {
            return Err(VcsError::Corrupt(format!("cruft record {x} does not match its hash")));
        }
        w.put(kind, &body)?;
        recovered += 1;
        let children: Vec<ObjectId> = match kind {
            ObjectKind::Blob => vec![],
            ObjectKind::Tree => super::mark::decode_tree_children(&body)
                .map_err(VcsError::Corrupt)?
                .into_iter()
                .map(|(h, _)| h)
                .collect(),
            ObjectKind::Changeset => {
                let (parents, tree) = super::mark::decode_changeset_children(&body).map_err(VcsError::Corrupt)?;
                parents.into_iter().map(ObjectId::from).chain([tree]).collect()
            }
        };
        for c in children {
            if !c.is_null() && seen.insert(c) {
                queue.push(c);
            }
        }
    }
    w.sync()?;
    drop(w);
    tracing::info!("gc recover: {id}: {recovered} object(s) re-added");
    Ok(recovered)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::object::{EntryKind, Tree, TreeEntry};
    use crate::repo::RepoOptions;
    use crate::tree_ops::FileMeta;
    use mlc_protocol::{Author, BranchInfo, ChangesetId};
    use std::collections::{BTreeMap, BTreeSet};
    use std::sync::Arc;
    use std::sync::atomic::Ordering;

    const DAY: Duration = Duration::from_secs(24 * 60 * 60);

    fn open(dir: &Path) -> Repo {
        Repo::open_with(dir, RepoOptions { fsync: false, ..Default::default() }).unwrap()
    }

    /// Drop every handle (the last one checkpoints) and open again.
    fn reopen(repo: Repo) -> Repo {
        let dir = repo.dir().to_path_buf();
        drop(repo);
        let repo = open(&dir);
        assert_eq!(repo.store().stats().bytes_written, 0, "another handle kept the old instance alive");
        repo
    }

    /// Like a killed process: nothing is written on the way out.
    fn crash(repo: Repo) -> Repo {
        repo.inner.crashed.store(true, Ordering::Relaxed);
        reopen(repo)
    }

    fn later() -> SystemTime {
        SystemTime::now() + 40 * DAY
    }

    fn commit(repo: &Repo, branch: &str, path: &str, content: &str) -> ChangesetId {
        repo.commit_files(branch, &[(path.to_string(), Some(content.as_bytes().to_vec()))], Author::Human, "c")
            .unwrap()
            .id
    }

    fn ids(repo: &Repo) -> BTreeSet<ObjectId> {
        repo.store().index_entries().into_iter().map(|(id, _)| id).collect()
    }

    fn sweep(aggressive: bool) -> GcOptions {
        GcOptions { dry_run: false, aggressive, now: Some(later()), ..Default::default() }
    }

    fn assert_clean(repo: &Repo) {
        let f = repo.fsck().unwrap();
        assert!(f.missing.is_empty() && f.corrupt.is_empty(), "{f:?}");
        assert_eq!(f.verified, f.reachable);
    }

    /// The store is closed under references: every indexed object reads back,
    /// matches its hash, and everything it references is indexed too.
    fn assert_closed(repo: &Repo) {
        let store = repo.store();
        for (id, _) in store.index_entries() {
            let (kind, body) = store.get(&id).unwrap_or_else(|e| panic!("{id}: {e}"));
            assert_eq!(ObjectId::compute(kind, &body), id);
            let children: Vec<ObjectId> = match kind {
                ObjectKind::Blob => vec![],
                ObjectKind::Tree => super::super::mark::decode_tree_children(&body).unwrap().into_iter().map(|c| c.0).collect(),
                ObjectKind::Changeset => {
                    let (p, t) = super::super::mark::decode_changeset_children(&body).unwrap();
                    p.into_iter().map(ObjectId::from).chain([t]).collect()
                }
            };
            for c in children.into_iter().filter(|c| !c.is_null()) {
                assert!(store.contains(&c), "{id} references {c}, which is gone");
            }
        }
    }

    /// Every branch's history and files read back.
    fn assert_branches_readable(repo: &Repo) {
        for b in repo.branches() {
            repo.log(&b.name, 0).unwrap();
            for (p, m) in repo.flat_tree(&b.head).unwrap() {
                repo.store().get_kind(&m.hash, ObjectKind::Blob).unwrap_or_else(|e| panic!("{}:{p}: {e}", b.name));
            }
        }
    }

    /// Every edge sidecar belongs to a live segment and is valid, and every
    /// row of an indexed object lists exactly its decoded children (M5).
    fn assert_edges_sound(repo: &Repo) {
        let store = repo.store();
        let live: HashMap<String, u32> = store.live_segments().into_iter().map(|(s, n)| (n, s)).collect();
        let idx = edges::EdgeIndex::load(store);
        if let Ok(rd) = std::fs::read_dir(edges::dir(store.dir())) {
            for e in rd {
                let name = e.unwrap().file_name().to_string_lossy().into_owned();
                let seg = name.strip_suffix(".edges").unwrap_or_else(|| panic!("stray file {name}"));
                let slot = live.get(seg).unwrap_or_else(|| panic!("orphaned sidecar {name}"));
                assert!(idx.get(*slot).is_some(), "invalid sidecar {name}");
            }
        }
        let snap = Snapshot::build(store);
        for i in 0..snap.len() as ObjIdx {
            if let Some((f, r)) = idx.lookup(&snap, i) {
                let (kind, body) = store.get(snap.id(i)).unwrap();
                assert_eq!(f.children(r).collect::<Vec<_>>(), edges::decode_children(kind, &body).unwrap(), "{}", snap.id(i));
            }
        }
    }

    fn no_leftovers(repo: &Repo) {
        assert_edges_sound(repo);
        let live: HashSet<String> = repo.store().live_segments().into_iter().map(|(_, n)| n).collect();
        for e in std::fs::read_dir(repo.store().dir()).unwrap() {
            let name = e.unwrap().file_name().to_string_lossy().into_owned();
            assert!(!name.starts_with(GC_TMP_PREFIX), "tmp file {name} left behind");
            if name.starts_with("seg-") {
                assert!(live.contains(&name), "segment {name} on disk but not open");
            }
        }
    }

    /// Three generations of history in at least three segments: main (kept),
    /// a deleted feature branch and orphans (garbage once the op log is
    /// compacted). Returns (repo, live ids, garbage ids).
    fn fixture(dir: &Path) -> (Repo, BTreeSet<ObjectId>, BTreeSet<ObjectId>) {
        let repo = open(dir);
        repo.create_empty_branch("main", None).unwrap();
        for i in 0..4 {
            commit(&repo, "main", &format!("src/f{}.rs", i % 2), &format!("main {i}\n"));
        }
        repo.create_branch("feature", "main", None).unwrap();
        for i in 0..3 {
            commit(&repo, "feature", "feat.rs", &format!("feature only {i}\n"));
        }
        repo.store().put(ObjectKind::Blob, b"orphan 1").unwrap();
        let repo = reopen(repo);
        for i in 0..3 {
            commit(&repo, "main", "docs/readme.md", &format!("readme {i}\n"));
        }
        repo.delete_branch("feature").unwrap();
        let ob = repo.store().put(ObjectKind::Blob, b"orphan 2").unwrap();
        let entries = vec![TreeEntry { name: "o".into(), kind: EntryKind::File, hash: ob, exec: false }];
        repo.store().put(ObjectKind::Tree, &Tree { entries }.encode()).unwrap();
        let repo = reopen(repo);
        commit(&repo, "main", "src/f0.rs", "main again\n");
        let repo = reopen(repo);
        assert!(repo.store().stats().segments >= 3);
        repo.compact_oplog_with(later(), crate::repo::DEFAULT_OPLOG_RETENTION, 50).unwrap();
        let garbage: BTreeSet<ObjectId> = repo.gc_candidates(&GcOptions::default()).unwrap().into_iter().collect();
        assert!(garbage.contains(&ObjectId::compute(ObjectKind::Blob, b"orphan 1")));
        assert!(garbage.contains(&ObjectId::compute(ObjectKind::Blob, b"feature only 1\n")));
        assert!(garbage.len() >= 3 * 3 + 3, "feature commits, their trees and blobs, orphans: {}", garbage.len());
        let live = ids(&repo).difference(&garbage).copied().collect();
        (repo, live, garbage)
    }

    fn check(repo: &Repo, live: &BTreeSet<ObjectId>, heads: &[BranchInfo]) {
        for id in live {
            assert!(repo.store().verify(id).unwrap_or_else(|e| panic!("live {id} lost: {e}")));
        }
        assert_eq!(repo.branches(), heads);
        assert_clean(repo);
        assert_closed(repo);
        assert_branches_readable(repo);
        assert_edges_sound(repo);
    }

    #[test]
    fn a_sweep_collects_garbage_repacks_and_reopens_consistently() {
        let d = tempfile::tempdir().unwrap();
        let (repo, live, garbage) = fixture(d.path());
        let heads = repo.branches();
        let before = repo.store().stats().segments;
        let r = repo.gc(&sweep(true)).unwrap();
        assert!(!r.dry_run);
        assert_eq!(r.condemned as usize, garbage.len());
        assert_eq!(r.segments_in as u64, before, "aggressive: every sealed segment");
        assert_eq!(r.segments_out, 1);
        assert!(r.cruft_bytes > 0 && r.bytes_freed > 0);
        assert_eq!(repo.store().stats().segments, 1, "only the repack output (no writer yet)");
        for g in &garbage {
            assert!(!repo.store().contains(g));
            assert!(matches!(repo.store().get(g), Err(VcsError::NotFound(_))));
        }
        check(&repo, &live, &heads);
        no_leftovers(&repo);
        let n = repo.store().len();
        let repo = reopen(repo);
        assert_eq!(repo.store().len(), n);
        check(&repo, &live, &heads);
        for g in &garbage {
            assert!(!repo.store().contains(g), "cruft is never re-indexed");
        }
        // Nothing left to do; expiry empties cruft/.
        let r = repo.gc(&GcOptions { cruft_ttl: Duration::ZERO, ..sweep(false) }).unwrap();
        assert_eq!((r.condemned, r.cruft_bytes), (0, 0));
        assert_eq!(cruft_bytes(repo.store().dir()), 0);
        check(&repo, &live, &heads);
    }

    #[test]
    fn crash_after_each_step_loses_no_live_object() {
        use Step::*;
        for step in [Finalized, Repacked, Relocated, Checkpointed, RetiredOne, Retired, Expired] {
            for crash_it in [true, false] {
                let d = tempfile::tempdir().unwrap();
                let (repo, live, garbage) = fixture(d.path());
                let heads = repo.branches();
                let base = GcOptions { cruft_ttl: Duration::ZERO, ..sweep(true) };
                let opts = GcOptions { fault: Some(Arc::new(move |s| s == step)), ..base.clone() };
                let e = repo.gc(&opts).unwrap_err().to_string();
                assert!(e.contains("injected fault"), "{step:?}: {e}");
                let repo = if crash_it { crash(repo) } else { repo };
                check(&repo, &live, &heads);
                if crash_it && step >= Checkpointed {
                    for g in &garbage {
                        assert!(!repo.store().contains(g), "{step:?}: condemned {g} came back");
                    }
                }
                // The next full cycle finishes the job.
                let r = repo.gc(&base).unwrap();
                assert!(r.segments_in >= 1, "{step:?}/{crash_it}: {r:?}");
                check(&repo, &live, &heads);
                for g in &garbage {
                    assert!(!repo.store().contains(g), "{step:?}/{crash_it}: {g} survived");
                }
                no_leftovers(&repo);
                let repo = reopen(repo);
                check(&repo, &live, &heads);
                assert_eq!(ids(&repo), live, "{step:?}/{crash_it}");
                no_leftovers(&repo);
            }
        }
    }

    #[test]
    fn race_b_a_put_after_finalize_of_a_condemned_id_writes_a_fresh_copy() {
        let d = tempfile::tempdir().unwrap();
        let (repo, live, garbage) = fixture(d.path());
        let orphan = ObjectId::compute(ObjectKind::Blob, b"orphan 1");
        let r = repo.clone();
        let opts = GcOptions {
            fault: Some(Arc::new(move |s| {
                if s == Step::Finalized {
                    assert!(!r.store().contains(&orphan) && !r.store().touch(&orphan), "condemned: left the index");
                    assert_eq!(r.store().put(ObjectKind::Blob, b"orphan 1").unwrap(), orphan);
                }
                false
            })),
            ..sweep(true)
        };
        let rep = repo.gc(&opts).unwrap();
        drop(opts); // its closure holds a handle
        assert_eq!(rep.condemned as usize, garbage.len());
        assert_eq!(repo.store().get(&orphan).unwrap().1, b"orphan 1", "the fresh copy outlives the old segment");
        for g in garbage.iter().filter(|g| **g != orphan) {
            assert!(!repo.store().contains(g));
        }
        check(&repo, &live, &repo.branches());
        // The fresh copy is young: kept by the next cycle, collected by the one after.
        repo.gc(&sweep(false)).unwrap();
        assert!(repo.store().contains(&orphan));
        repo.gc(&sweep(false)).unwrap();
        assert!(!repo.store().contains(&orphan));
        let repo = reopen(repo);
        assert!(!repo.store().contains(&orphan));
        check(&repo, &live, &repo.branches());
    }

    #[test]
    fn race_c_a_cas_losers_orphans_are_kept_one_cycle_then_collected() {
        let d = tempfile::tempdir().unwrap();
        let repo = open(d.path());
        repo.create_empty_branch("main", None).unwrap();
        commit(&repo, "main", "README.md", "readme\n");
        let repo = reopen(repo);
        let head = repo.head("main").unwrap();
        // Two writers start from `head`; the winner publishes first.
        commit(&repo, "main", "w.txt", "winner\n");
        let store = repo.store();
        let mut w = store.writer();
        let blob = w.put(ObjectKind::Blob, b"loser\n").unwrap();
        let map = BTreeMap::from([("l.txt".to_string(), Some(FileMeta { kind: EntryKind::File, hash: blob, exec: false }))]);
        let tree = crate::tree_ops::apply_changes(store, &mut w, &repo.tree_of(&head).unwrap(), &map).unwrap();
        let (cs, _) = repo.write_changeset(&mut w, vec![head], tree, &Author::Human, "main", "loser", vec![]).unwrap();
        drop(w);
        assert!(matches!(repo.inner.refs.cas("main", head, cs, "commit", "loser"), Err(VcsError::Stale { .. })));
        let orphans = [blob, tree, cs.into()];
        let r1 = repo.gc(&sweep(true)).unwrap();
        assert_eq!(r1.condemned, 0, "young: a writer might still publish them");
        assert!(orphans.iter().all(|o| store.contains(o)));
        let r2 = repo.gc(&sweep(true)).unwrap();
        assert_eq!(r2.condemned, 3);
        assert!(orphans.iter().all(|o| !store.contains(o)));
        assert!(repo.load_changeset(&cs).is_err(), "purged from the changeset cache");
        assert_clean(&repo);
        assert_closed(&repo);
        assert_branches_readable(&repo);
    }

    /// Sweeps (mostly seeded: not aggressive) racing writers that commit,
    /// merge, delete branches and write orphans. Every seeded mark is checked
    /// against a full one inside `mark_cycle` (cfg(test) oracle); afterwards
    /// the store is consistent and the sidecars sound.
    #[test]
    fn seeded_sweeps_racing_writers() {
        use std::sync::atomic::{AtomicBool, AtomicU64};
        let d = tempfile::tempdir().unwrap();
        let repo = open(d.path());
        repo.create_empty_branch("main", None).unwrap();
        commit(&repo, "main", "README.md", "readme\n");
        let stop = Arc::new(AtomicBool::new(false));
        let cycles = Arc::new(AtomicU64::new(0));
        let collector = {
            let (repo, stop, cycles) = (repo.clone(), stop.clone(), cycles.clone());
            std::thread::spawn(move || {
                let mut i = 0u32;
                while !stop.load(Ordering::Relaxed) || i < 6 {
                    i += 1;
                    let opts = GcOptions {
                        dry_run: i.is_multiple_of(4),
                        aggressive: i.is_multiple_of(9),
                        cruft_ttl: Duration::ZERO,
                        oplog_retention: i.is_multiple_of(3).then_some(Duration::ZERO),
                        // Racing the writers is the point (they keep it busy).
                        yield_to_porcelain: false,
                        ..Default::default()
                    };
                    repo.gc(&opts).unwrap_or_else(|e| panic!("cycle {i}: {e}"));
                    cycles.fetch_add(1, Ordering::Relaxed);
                }
            })
        };
        let writers: Vec<_> = (0..6)
            .map(|w| {
                let repo = repo.clone();
                std::thread::spawn(move || {
                    let own = format!("w{w}");
                    repo.create_branch(&own, "main", None).unwrap();
                    for i in 0..250 {
                        commit(&repo, &own, &format!("w{w}/f{}.txt", i % 4), &format!("{w} {i}\n"));
                        repo.store().put(ObjectKind::Blob, format!("orphan {w} {i}").as_bytes()).unwrap();
                        if i % 5 == 4 {
                            let tmp = format!("tmp/{w}/{i}");
                            repo.create_branch(&tmp, &own, None).unwrap();
                            commit(&repo, &tmp, "tmp.txt", &format!("tmp {w} {i}\n"));
                            if i % 10 == 9 {
                                let _ = repo.merge(&tmp, "main");
                            }
                            repo.delete_branch(&tmp).unwrap();
                        }
                    }
                })
            })
            .collect();
        for w in writers {
            w.join().unwrap();
        }
        stop.store(true, Ordering::Relaxed);
        collector.join().unwrap();
        let mut seeded = 0;
        for (m, ..) in std::mem::take(&mut *repo.inner.gc.marks.lock()) {
            seeded += usize::from(m == super::super::MarkMode::Incremental);
        }
        eprintln!("{} cycles, {seeded} seeded", cycles.load(Ordering::Relaxed));
        assert!(seeded > 0);
        assert_clean(&repo);
        assert_closed(&repo);
        assert_branches_readable(&repo);
        no_leftovers(&repo);
        let repo = reopen(repo);
        assert_clean(&repo);
        assert_closed(&repo);
        assert_edges_sound(&repo);
    }

    /// xorshift64*: a tiny seeded generator (no extra dependency).
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
        }
        fn below(&mut self, n: usize) -> usize {
            (self.next() % n as u64) as usize
        }
        fn pick<'a, T>(&mut self, v: &'a [T]) -> &'a T {
            &v[self.below(v.len())]
        }
    }

    /// Random op sequences (commit, merge, branch, delete, undo, reset,
    /// orphan writes, reopen, crash, gc); after every gc and reopen: fsck is
    /// clean, the store is closed under references and every branch reads
    /// back, and gc/reopen never move a head.
    #[test]
    fn property_random_ops_with_gc() {
        for seed in 1..=6u64 {
            let d = tempfile::tempdir().unwrap();
            let mut repo = open(d.path());
            let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
            repo.create_empty_branch("main", None).unwrap();
            let mut known: Vec<ChangesetId> = Vec::new();
            let mut n_branch = 0;
            let mut gcs = 0;
            let (mut condemned, mut retired, mut lost_resets, mut resets, mut crashes) = (0, 0, 0, 0, 0);
            let mut modes: BTreeMap<String, usize> = BTreeMap::new();
            let paths = ["a.txt", "b.txt", "d/c.txt", "d/e/f.txt", "g/h.txt"];
            for step in 0..160 {
                let branches: Vec<String> = repo.branches().into_iter().map(|b| b.name).collect();
                let ctx = format!("seed {seed} step {step}");
                match rng.below(100) {
                    0..=29 => {
                        let b = rng.pick(&branches).clone();
                        let p = rng.pick(&paths).to_string();
                        // A small content pool: dedup hits on old and condemned blobs.
                        let c = if rng.below(10) == 0 { None } else { Some(format!("v{}\n", rng.below(12)).into_bytes()) };
                        let info = repo.commit_files(&b, &[(p, c)], Author::Human, "c").unwrap_or_else(|e| panic!("{ctx}: {e}"));
                        known.push(info.id);
                    }
                    30..=37 => {
                        n_branch += 1;
                        let from = rng.pick(&branches).clone();
                        repo.create_branch(&format!("b{n_branch}"), &from, None).unwrap();
                    }
                    38..=45 if branches.len() > 1 => {
                        let (a, b) = (rng.pick(&branches).clone(), rng.pick(&branches).clone());
                        if a != b {
                            let out = repo.merge(&a, &b).unwrap_or_else(|e| panic!("{ctx}: merge {a} into {b}: {e}"));
                            known.push(out.head);
                        }
                    }
                    46..=51 => {
                        let b = rng.pick(&branches).clone();
                        if b != "main" {
                            repo.delete_branch(&b).unwrap();
                        }
                    }
                    52..=59 => {
                        let _ = repo.undo(rng.pick(&branches));
                    }
                    60..=67 if !known.is_empty() => {
                        // May be collected by now: then NotFound, never a broken head.
                        let to = *rng.pick(&known);
                        let b = rng.pick(&branches).clone();
                        match repo.reset_branch(&b, to) {
                            Ok(()) => {
                                resets += 1;
                                assert_branches_readable(&repo)
                            }
                            Err(e) => {
                                lost_resets += 1;
                                assert!(e.is_not_found(), "{ctx}: {e}")
                            }
                        }
                    }
                    68..=72 => {
                        let x = repo.store().put(ObjectKind::Blob, format!("orphan {}", rng.below(8)).as_bytes()).unwrap();
                        let entries = vec![TreeEntry { name: "x".into(), kind: EntryKind::File, hash: x, exec: false }];
                        repo.store().put(ObjectKind::Tree, &Tree { entries }.encode()).unwrap();
                    }
                    73..=76 => {
                        let heads = repo.branches();
                        repo = if rng.below(2) == 0 {
                            crashes += 1;
                            crash(repo)
                        } else {
                            reopen(repo)
                        };
                        assert_eq!(repo.branches(), heads, "{ctx}");
                        assert_clean(&repo);
                        assert_closed(&repo);
                        assert_edges_sound(&repo);
                    }
                    _ => {
                        let heads = repo.branches();
                        let opts = GcOptions {
                            dry_run: false,
                            aggressive: rng.below(2) == 0,
                            oplog_retention: Some(if rng.below(2) == 0 { Duration::ZERO } else { 30 * DAY }),
                            cruft_ttl: if rng.below(2) == 0 { Duration::ZERO } else { DAY },
                            now: Some(if rng.below(2) == 0 { SystemTime::now() } else { later() }),
                            ..Default::default()
                        };
                        let dry = repo.gc(&GcOptions { dry_run: true, ..opts.clone() }).unwrap();
                        let r = repo.gc(&opts).unwrap_or_else(|e| panic!("{ctx}: gc: {e}"));
                        assert!(r.condemned >= dry.condemned || opts.oplog_retention.is_some(), "{ctx}");
                        gcs += 1;
                        condemned += r.condemned;
                        retired += r.segments_in;
                        assert_eq!(repo.branches(), heads, "{ctx}: gc moved a head");
                        assert_clean(&repo);
                        assert_closed(&repo);
                        assert_branches_readable(&repo);
                        no_leftovers(&repo);
                        // Seeded or not, a dry run condemns what a full, decoding one does.
                        let full = GcOptions { full_mark: true, no_edges: true, ..GcOptions::default() };
                        let a = repo.gc_candidates(&GcOptions::default()).unwrap();
                        assert_eq!(a, repo.gc_candidates(&full).unwrap(), "{ctx}");
                        for (m, ..) in std::mem::take(&mut *repo.inner.gc.marks.lock()) {
                            let key = match m {
                                super::super::MarkMode::Incremental => "incremental",
                                super::super::MarkMode::Full(why) => why,
                            };
                            *modes.entry(key.to_string()).or_default() += 1;
                        }
                    }
                }
            }
            eprintln!(
                "seed {seed}: {gcs} cycles, {condemned} condemned, {retired} segments retired, \
                 {resets} resets ({lost_resets} to collected changesets), {crashes} crashes, marks {modes:?}"
            );
            assert!(gcs > 5 && condemned > 0 && retired > 0, "seed {seed}: too little exercised");
            assert!(modes.get("incremental").is_some_and(|&n| n > 0), "seed {seed}: no seeded mark");
            let heads = repo.branches();
            let repo = reopen(repo);
            assert_eq!(repo.branches(), heads);
            assert_clean(&repo);
            assert_closed(&repo);
            assert_branches_readable(&repo);
        }
    }

    // ───────────── review fixes ─────────────

    /// A failed rename into `cruft/` must not leave a tombstoned slot whose
    /// file is still a `seg-*`: later checkpoints would omit it and the next
    /// open would rescan it, re-indexing condemned records.
    #[test]
    fn a_failed_cruft_rename_keeps_the_segment_and_nothing_comes_back() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let (repo, live, garbage) = fixture(d.path());
        let heads = repo.branches();
        let cruft = repo.store().dir().join(CRUFT_DIR);
        std::fs::create_dir_all(&cruft).unwrap();
        std::fs::set_permissions(&cruft, std::fs::Permissions::from_mode(0o500)).unwrap();
        let r = repo.gc(&sweep(true));
        std::fs::set_permissions(&cruft, std::fs::Permissions::from_mode(0o755)).unwrap();
        let r = r.unwrap();
        assert_eq!(r.condemned as usize, garbage.len());
        assert_eq!(r.segments_in, 0, "nothing could be moved to cruft");
        check(&repo, &live, &heads);
        let repo = reopen(repo);
        check(&repo, &live, &heads);
        for g in &garbage {
            assert!(!repo.store().contains(g), "condemned {g} came back after reopen");
        }
        // The next cycle retires them for real.
        let r = repo.gc(&sweep(true)).unwrap();
        assert!(r.segments_in >= 1, "{r:?}");
        check(&repo, &live, &heads);
        no_leftovers(&repo);
        let repo = reopen(repo);
        check(&repo, &live, &heads);
        assert_eq!(ids(&repo), live);
    }

    /// Files for an import: one brand-new blob, one equal to an old orphan
    /// (a dedup hit on garbage), one unchanged.
    fn import_root() -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("keep.txt"), "keep\n").unwrap();
        std::fs::write(root.path().join("new.txt"), "brand new\n").unwrap();
        std::fs::write(root.path().join("revived.txt"), "revived\n").unwrap();
        root
    }

    fn set_hook(repo: &Repo, f: impl Fn(&str) + Send + Sync + 'static) {
        *repo.inner.test_hook.lock() = Some(Arc::new(f));
    }

    /// A writer whose operation spans two sweeps (a large import, or two
    /// manual `mlc vcs gc` in a row) keeps everything it stored or dedup-hit
    /// but has not published yet.
    #[test]
    fn a_writer_spanning_two_sweeps_loses_nothing() {
        let d = tempfile::tempdir().unwrap();
        let repo = open(d.path());
        repo.create_empty_branch("main", None).unwrap();
        commit(&repo, "main", "keep.txt", "keep\n");
        let orphan = repo.store().put(ObjectKind::Blob, b"revived\n").unwrap();
        let repo = reopen(repo); // the orphan is old garbage now
        let root = import_root();
        let r = repo.clone();
        let reports = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let rep = reports.clone();
        set_hook(&repo, move |at| {
            if at == "import:stored" {
                for _ in 0..3 {
                    // The import in flight would make a yielding cycle give up.
                    let opts = GcOptions { yield_to_porcelain: false, ..GcOptions::sweep() };
                    rep.lock().push(r.gc(&opts).unwrap());
                }
            }
        });
        let info = repo.import_dir(root.path(), "main", Author::System, "import").unwrap();
        *repo.inner.test_hook.lock() = None;
        assert_eq!(reports.lock().len(), 3);
        assert!(reports.lock().iter().all(|r| !r.abandoned));
        assert_eq!(repo.head("main").unwrap(), info.id);
        assert_eq!(repo.read_file(&info.id, "revived.txt").unwrap(), b"revived\n");
        assert_eq!(repo.read_file(&info.id, "new.txt").unwrap(), b"brand new\n");
        assert!(repo.store().contains(&orphan));
        assert_clean(&repo);
        assert_closed(&repo);
        assert_branches_readable(&repo);
        // Once the writer is done, collection resumes normally.
        repo.gc(&GcOptions::sweep()).unwrap();
        let repo = reopen(repo);
        repo.gc(&GcOptions::sweep()).unwrap();
        assert_clean(&repo);
        assert_closed(&repo);
    }

    /// Branch publishes (create from an id, reset, recover) register their
    /// target and then publish it: a thread stalled in between while sweeps
    /// run (and the op log entry that protected a deleted branch's head is
    /// compacted away) must not publish a condemned head. Their write ticket
    /// makes the sweeps that could condemn it condemn nothing.
    #[test]
    fn a_branch_publish_spanning_sweeps_keeps_its_head() {
        // (repo, an unreferenced old changeset, a deleted branch's head)
        let setup = |dir: &Path| {
            let repo = open(dir);
            repo.create_empty_branch("main", None).unwrap();
            commit(&repo, "main", "keep.txt", "keep\n");
            repo.create_branch("orphan", "main", None).unwrap();
            let orphan = commit(&repo, "orphan", "orphan.txt", "orphan\n");
            repo.delete_branch("orphan").unwrap();
            // The deletion ages out: `orphan` is unreferenced.
            repo.compact_oplog_with(later(), Duration::ZERO, 1).unwrap();
            repo.create_branch("rec", "main", None).unwrap();
            let rec = commit(&repo, "rec", "rec.txt", "rec\n");
            repo.delete_branch("rec").unwrap(); // protected by its `delete` entry, until compacted
            (reopen(repo), orphan, rec) // all of it is old
        };
        // Three sweeps between the touch and the publish (once), compacting
        // the op log down to nothing.
        let stall = |repo: &Repo| {
            let r = repo.clone();
            let fired = Arc::new(std::sync::atomic::AtomicBool::new(false));
            set_hook(repo, move |at| {
                if at == "publish:touched" && !fired.swap(true, std::sync::atomic::Ordering::SeqCst) {
                    for _ in 0..3 {
                        let opts = GcOptions {
                            yield_to_porcelain: false,
                            oplog_retention: Some(Duration::ZERO),
                            now: Some(later()),
                            ..GcOptions::sweep()
                        };
                        assert!(!r.gc(&opts).unwrap().abandoned);
                    }
                }
            });
        };
        let check = |repo: &Repo, c: ChangesetId| {
            *repo.inner.test_hook.lock() = None;
            repo.purge_cached_changesets([ObjectId::from(c)]);
            repo.changeset(&c).unwrap_or_else(|e| panic!("published head {}: {e}", c.short()));
            assert_branches_readable(repo);
            assert_clean(repo);
            assert_closed(repo);
        };
        let d = tempfile::tempdir().unwrap();
        let (repo, orphan, _) = setup(&d.path().join("reset"));
        stall(&repo);
        repo.reset_branch("main", orphan).unwrap();
        check(&repo, orphan);
        let (repo, orphan, _) = setup(&d.path().join("create"));
        stall(&repo);
        repo.create_branch("from-id", &orphan.to_hex(), None).unwrap();
        check(&repo, orphan);
        let (repo, _, rec) = setup(&d.path().join("recover"));
        stall(&repo);
        assert_eq!(repo.recover_branch("rec").unwrap().head, rec);
        check(&repo, rec);
    }

    /// A writer that dedup-hits old garbage while a cycle is marking keeps
    /// it through the next cycle too (the finalize that marked the hit must
    /// not be the only one that sees it).
    #[test]
    fn a_dedup_hit_during_a_cycle_survives_the_next_one() {
        use std::sync::mpsc;
        let d = tempfile::tempdir().unwrap();
        let repo = open(d.path());
        repo.create_empty_branch("main", None).unwrap();
        commit(&repo, "main", "keep.txt", "keep\n");
        repo.store().put(ObjectKind::Blob, b"revived\n").unwrap();
        let repo = reopen(repo);
        let root = import_root();
        let (reached_tx, reached_rx) = mpsc::channel::<()>();
        let (go_tx, go_rx) = mpsc::channel::<()>();
        let go_rx = parking_lot::Mutex::new(go_rx);
        set_hook(&repo, move |at| {
            if at == "import:stored" {
                reached_tx.send(()).unwrap();
                go_rx.lock().recv().unwrap();
            }
        });
        let writer: Arc<parking_lot::Mutex<Option<std::thread::JoinHandle<ChangesetId>>>> = Default::default();
        let (w, r, root_path) = (writer.clone(), repo.clone(), root.path().to_path_buf());
        let reached = parking_lot::Mutex::new(reached_rx);
        // Cycle a: the import starts (and dedup-hits the orphan) during its mark.
        let opts = GcOptions {
            before_finalize: Some(Arc::new(move || {
                let (r, p) = (r.clone(), root_path.clone());
                *w.lock() = Some(std::thread::spawn(move || r.import_dir(&p, "main", Author::System, "import").unwrap().id));
                reached.lock().recv().unwrap();
            })),
            ..GcOptions::sweep()
        };
        repo.gc(&opts).unwrap();
        drop(opts);
        // Cycle a+1, the writer still running (a yielding cycle would give up).
        let r = repo.gc(&GcOptions { yield_to_porcelain: false, ..GcOptions::sweep() }).unwrap();
        assert!(!r.abandoned);
        go_tx.send(()).unwrap();
        let head = writer.lock().take().unwrap().join().unwrap();
        *repo.inner.test_hook.lock() = None;
        assert_eq!(repo.read_file(&head, "revived.txt").unwrap(), b"revived\n");
        assert_clean(&repo);
        assert_closed(&repo);
        assert_branches_readable(&repo);
    }
}
