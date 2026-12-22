# mlc-vcs garbage collection: plan and implementation

Status: **implemented** (M0–M5 and M4b; constraints of §0 in force). Drafted by poison-ivy (mlc-vcs branch
`agent/poison-ivy-18q4`), approved by the owner on 2026-12-17 (DECISIONS 41–43). Source: the "garbage collection"
post in the features forum. The design sections keep the plan's text. *Implementation notes* record what was built
and where it departs from the plan.

The proposed model is *concurrent generational mark–sweep–repack over a flat Merkle DAG*. This
plan keeps that model and maps each part onto what `mlc-vcs` actually is today. Where the
existing code already gives us a guarantee cheaply, the plan uses it rather than adding a new
mechanism.

---

## 0. Constraints (hard, above everything else in this plan)

These come from the owner (adopted 2026-12-17, DECISIONS 41–43). **Users touch only porcelain. They never change plumbing by hand.**
Plumbing means the object store, segments, the op log, `refs.json`, workspace dirstate, the cruft
area and the GC itself. (The "index" in this plan is the *object index* and the *workspace dirstate*.
It never means the code index, `mlc-index`.)

1. **No user-reachable plumbing.** No CLI command, UI action or protocol request reads, edits, deletes
   or addresses segments, the op log, the object index, refs, dirstate or cruft.
2. **GC is automatic.** It runs inside the daemon, with no user command, flag or setting. Every
   value in `GcOptions` is an internal default, and `Repo::gc` is a library API used only by the daemon and tests.
3. **Plumbing words never reach the user.** "epoch", "segment", "pack", "cruft", "unreachable",
   "mark", "sweep", "refs", "gc"/"garbage", "object", "blob" and "tree" must not appear in CLI help or
   output, in UI strings, or in error messages a human sees. Logs (`tracing`) may use them.
4. **GC never fails or blocks a porcelain operation.**
   - GC errors are logged. The cycle is abandoned, and it is retried later with exponential backoff.
   - The finalize gate (§2.5) is the only point where GC and writers contend. It is held for at
     most `GATE_BUDGET` (a few ms). If finalize cannot finish within that budget, it releases the gate,
     abandons the cycle and retries later. Writers never wait longer than the budget.
   - The daemon scheduler gives way: if a commit, merge or materialization is in flight, the cycle starts later.
   - If an old id can't be found because GC collected it, porcelain shows the outcome in user terms
     ("this change is no longer available"). The error never mentions storage.
5. **Recovery is porcelain, expressed as intent.** The human-facing features are **"undo my last change on X"**
   and **"recover the branch I deleted"**. Retention and cruft are the mechanism behind them, and nobody browses them.
   See §3.1.
6. **Diagnostics are developer-only.** `fsck` and the dry-run report live in tests and in a separate
   dev binary (`mlc-vcs-dev`, not installed with `mlc`). They never appear in `mlc` help.

*Status:* all six hold. (2) `Repo::gc` is called by the daemon scheduler (`mlc-daemon/src/gc.rs`) and tests
only. (4) `GATE_BUDGET` = 5 ms, see the constraint-4 notes in 2.5; the "no longer available" outcome is
`VcsError::NoLongerAvailable`. (5) §3.1. (6) `crates/mlc-vcs/src/bin/mlc-vcs-dev.rs`.

**Enforcement test.** A test in `mlc-cli/tests` renders the full `mlc --help` tree, every subcommand's
help, and the serialized names of every `Request` variant. It fails if any of them contain a banned term
from (3) or a GC-shaped command name. Error-message enforcement: the daemon maps `VcsError` to user
strings in one function (`vcs_err`), and that function gets a unit test across every variant.

---

## 1. What existed before GC (and why there was no garbage yet)

| Piece | Today | GC relevance |
|---|---|---|
| `store.rs` | One append-only `seg-<writer>-<n>` per writer, max 512 MB. Live index is `DashMap<ObjectId, Loc>`, and `Loc.seg` is a **position** in `segments: Vec<Arc<Segment>>`. Reads use `Arc<Mmap>`. `index.ckpt` maps segments by name. | Segment positions must become stable ids before any segment can go away. |
| Dedup | `put` / `WriteSession::put` return early when `index.contains_key(id)`. | **This is the main race.** A writer can dedup against an object that GC is about to delete. |
| `tree_ops::apply_changes` | Reuses subtree ids from the base tree **without** calling `put`. | A new tree can reference an old object without the store noticing. |
| `refs.rs` | Per-branch CAS head moves. `oplog` is append-only and **never truncated**. `undo` walks `e.old` values. `delete` keeps the changesets. | Every `old`/`new` in the op log is a root, so today *nothing* except orphans is ever unreachable. Op-log retention is a prerequisite. |
| `workspace.rs` | Each actor persists `workspaces/<h>.state`, which holds `base` and the `trash` blobs that make `delete_file` undoable, plus dirstate hashes that may not be stored. `checkouts/<cs>` caches are plain files. | `base` and `trash` are roots. Checkout caches are not roots, because they never read the store again. |
| `Repo` | One live instance per directory per process (`OPEN` map). The daemon is the only owner, and the CLI goes through RPC. | GC runs **in-process**, so no cross-process locking is needed. |
| `cs_cache` | In-memory `ChangesetId → Arc<Changeset>`. | Must drop condemned ids, otherwise a merge could create a parent link to a deleted object. |
| mlc-store chat | `Part::Commit { changeset }` is persisted in chat history. | An optional extra root source (open question Q2). |

Where garbage actually comes from:
1. Orphans from lost CAS races. `commit_files`, `merge_changeset` and workspace commits write trees and changesets, then retry on `Stale`.
2. Trash blobs after `restore`, or after the actor state is gone.
3. Deleted, reset or undone branch history, once it falls out of op-log retention.
4. Crashed or abandoned sessions.
5. Not garbage but still worth fixing: **segment sprawl**. Every process run creates new writer names, so there are many small segments. Repack also consolidates them.

---

## 2. Design, mapped from the proposal

### 2.1 Data structures (GC-local, not a rewrite of the live store)

The live index stays a `DashMap`, because the hot write and read paths depend on it. At the start
of each cycle the GC builds a **flat snapshot**:

```rust
struct Snapshot {                // SoA, ObjId = u32 = position in `ids`
    ids:   Vec<ObjectId>,        // sorted, so hash -> ObjId is a binary search (cold path only)
    loc:   Vec<Loc>,             // seg id, off, len, flags (kind lives in flags >> 4)
    young: BitVec,               // beyond the previous cycle's watermark (see 2.4)
}
struct MarkBits(Box<[AtomicU64]>);       // fetch_or test-and-set, Relaxed
struct Edges { offsets: Vec<u32>, targets: Vec<ObjId> }   // CSR, M5 only (persisted sidecar; landed ObjId-free, see 2.5 M5 notes)
```

What we drop from the proposal, and why:
- **No per-object `epoch` field.** Segments are append-only per writer, so a `(segment, offset)`
  watermark *is* the epoch. "Young" means at or beyond the watermark recorded by the previous cycle.
- **No `Trees{entry_name, entry_mode}`.** Mark only needs child hashes. Blobs are leaves and never
  get decoded. Kind comes from the record flags.
- **No hand-rolled work-stealing deques.** `rayon` is already a dependency. Mark is a
  level-synchronous frontier: `frontier.par_iter().flat_map(children).filter(|c| bits.set(c))`.
- **No reader epoch registration (EBR).** Readers already hold `Arc<Mmap>`. Unlinking or renaming
  a mapped file on Unix keeps the mapping valid. The only gap is a stale `Loc`, which the retry
  in 2.5 handles.
- **No "top-level index pointer swap".** Relocation is a per-entry `DashMap` update (old and new
  locations are both valid copies) followed by a checkpoint. See 2.5.

### 2.2 Roots (Phase 0)

| # | Root | Source |
|---|---|---|
| R1 | Branch heads | `Refs::list()` |
| R2 | `old` and `new` of every **retained** op-log entry | `oplog` after compaction (2.6) |
| R3 | Workspace `base` and `trash` blobs | `workspaces/*.state`, plus in-memory actor state (actors persist before replying; verify per message) |
| R3b | Pending merges (added by F1, `docs/VCS_FINGERPRINT_PLAN.md` §5.1) | `merges/*.merge`: both sides, base, draft tree, written decisions |
| R4 | Barrier log (2.3) | Writes made during the cycle |
| R5 | Pins | `Repo::pin(id) -> PinGuard`, for long in-process operations |
| R6 | External roots (optional) | `GcOptions::extra_roots: Arc<dyn Fn() -> Vec<ObjectId>>`. Unused by the daemon: chat is not a root (Q2) |
| R7 | Young objects | Everything at or beyond the previous cycle's watermark is kept without being traced (generational) |

Dangling references (for example dirstate hashes that were never stored) are counted as `missing`
in the report and skipped. They do not abort GC.

*Implementation notes (M0, `crates/mlc-vcs/src/gc/`).*
(a) **Order: snapshot first, then roots.** Writers store objects before they publish them (head CAS,
state persist), so every root seen after the snapshot references objects that are either in the snapshot or
newer. The mark looks newer ones up in the live store and traces through them (so their old children get
marked) instead of calling them missing. This is a change from "roots, then index": it protects a writer that
finished between the two steps. A writer still between `put` and its CAS shows up as condemned until R4/R7 land
in M1. That is harmless while nothing is swept.
(b) An unreadable or undecodable **reachable** object aborts `gc` (dry run included) with `Corrupt`, because its
children are unknown. Missing objects never abort. `fsck` reports both instead.
(c) R2 comes from M2's `Repo::oplog_roots()` (retained entries plus snapshot heads). R3 decodes `workspaces/*.state`
through `workspace::state_file_roots`. An unreadable state file is skipped with a warning, the same way the actor
ignores it.
(d) Per-repo GC state (single-flight mutex, pin counts) lives in a side table keyed by `Weak<Inner>`, so M0 did not
have to touch `repo.rs` while M2 was editing it. M1 can move it into `Inner` next to `gc_gate`.
(e) `GcOptions::default()` is a **dry run**. `oplog_retention` is `Option<Duration>` (where `None` means
`RepoOptions::oplog_retention`), because M2 put retention in `RepoOptions`. In a dry-run report, `bytes_freed` is the
number of record bytes the condemned candidates occupy, and `segments_in` is the number of segments that hold
live-index objects. `Repo::gc_candidates(opts)` lists the condemned ids.
(f) Mark decodes trees and changesets with lean serde mirrors (child ids only). If they fail, it falls back to the full
decoders, so a format change costs speed, not correctness.
(g) M0 numbers (release, M-series laptop, other builds running): 227,600 objects (200k files and 5,200 changesets)
take about 25 ms for a dry run (snapshot plus roots plus mark) and 80 ms for `fsck` (reading and re-hashing every
object).

### 2.3 Barrier (Phase 2): log creations **and dedup hits**

`ObjectStore` gets `gc: GcHooks { active: AtomicBool, log: Mutex<Vec<ObjectId>> }` (sharded if it
shows up in profiles). While `active` is set:
- `put` / `WriteSession::put` log the id **in both branches**: new record *and* `contains_key` hit.
  The dedup hit is what Git gets wrong, so it is the critical part.
- `Refs::create` / `Refs::cas` log the new head.

Subtree reuse in `apply_changes` needs no hook, because of this invariant:

> **Retention invariant.** Any changeset that was a branch head within the op-log retention window is
> a root (R2). A writer that read head H seconds ago therefore has H, and everything H reaches,
> protected. If H moved, the writer's CAS fails and it re-reads.

### 2.4 Generations (Phase 3)

When a cycle starts, it rotates every pooled writer onto a fresh segment and records the watermark
`{seg_id -> len}` for all segments. This **sealed** set is the only thing the cycle may sweep, and
segments still owned by a checked-out `WriteSession` are skipped. The watermark is persisted in
`objects/gc.state`. Cycle N may condemn only objects that were below cycle **N−1's** watermark. An
object therefore has to survive one full GC interval before it is collectible, which plays the role
of `grace` from the proposal.

### 2.5 Finalize, sweep, repack (Phase 1 → 4)

1. **Snapshot** roots and index, set `gc.active`, then mark concurrently with rayon while writers keep running.
2. **Finalize** under `gc_gate: RwLock<()>`. `put` and `cas` take it shared, for a few microseconds.
   GC takes it exclusive: it drains the barrier log, marks to a fixpoint, computes
   `condemned = sealed ∧ ¬young ∧ ¬marked`, **removes the condemned ids from the live index** and
   from `cs_cache`, then releases the gate.
   After that point a dedup against a condemned object misses, so the writer writes a fresh copy.
   Resurrection cannot happen. *As built:* under the gate the finalize installs a condemned filter instead,
   and the ids leave the index after the gate is released, so the hold stays within `GATE_BUDGET`
   (constraint-4 notes (a) below).
3. **Pick segments.** Choose sealed segments with `live_bytes / bytes < 0.5`, or that are small enough to merge.
4. **Repack.** Copy live records into `objects/.gc-tmp-<cycle>-<k>`, with one rayon task per output shard
   (shards are disjoint by source segment), then fsync and rename to `seg-gc-<cycle>-<k>`.
5. **Relocate.** `index.alter(id, |loc| if loc.seg == old { new } else { loc })`. Readers see either copy,
   and both are valid.
6. **Checkpoint** the index (format v2, see below).
7. **Retire** the old segments: tombstone their slot (`segments[i] = None`) and **rename** each to
   `objects/cruft/<cycle>-<name>`. That is zero copy, and condemned objects stay recoverable.
8. **Expire** cruft older than `cruft_ttl`, using `std::fs::remove_file` inside the store.

Store changes needed for this:
- `segments: RwLock<Vec<Option<Arc<Segment>>>>`, so slot ids are stable and never reused within a process.
- `get()`: if the slot is tombstoned, or mapping the path fails, re-read the index once and retry.
  If the `Loc` did not change, return `NotFound`.
- `index.ckpt` becomes `MLCIDX02`. It only writes live segments and remaps indices. v1 is still accepted when loading.
- `open()` ignores `.gc-tmp-*` and `cruft/`, and cleans up stale tmp files.

*Implementation notes (M1: `store.rs`, `gc/barrier.rs`, `gc/mod.rs`).*
(a) **Implicit open watermark.** Everything present when the store is opened counts as below a watermark
(old). No writer in this process can hold an unpublished id from before it started, so this is safe, and it
means a freshly started daemon can collect pre-existing garbage in its first cycle. Objects written in this
process become old only once `seal_generation` records a watermark above them. The persisted
`objects/gc.state` (`{version, generation, watermark: {segment name -> len}}`) is loaded and applied, but
after a restart the open watermark already covers it, so in practice it carries the generation counter
(`GcReport::cycle` = generation + 1). Tests that expect in-process orphans to be condemned now reopen the
repository first.
(b) **Dedup hits on old objects are logged outside a cycle too.** A hit logged only while `active` leaves a gap:
a writer dedups against an old orphan just before a cycle starts, and publishes after that cycle's finalize.
Rule: a hit (or `ObjectStore::touch`) is logged if a cycle is active **or** the object is below the *latest*
watermark (the hot-path test is `slot < old_slots`, one relaxed load). A hit on young data needs no entry,
because it cannot be condemned before the cycle after next, which is the same grace new records get. The
log keeps distinct ids only (per-shard hash set, append-only between drains), so it is bounded by the number
of distinct old objects that were touched. A dry run reads it without draining. In M1 nothing drains it,
because only the M3 finalize may.
(c) **`gc_gate` lives in the store** (`GcHooks`, shared with `Refs`), striped 16 ways (a writer takes its
thread's stripe; finalize takes all of them). Dedup hits re-check the index (and, first, the condemned filter, see the constraint-4 notes) under the gate. If the object
was removed or condemned meanwhile, the writer stores a fresh copy. `Refs::create`/`cas` log the new head before
appending, new records are logged while active, and `Repo::pin` logs while active. The per-repo
single-flight and pins moved into `repo::Inner::gc`, replacing M0's side table.
(d) **Callers that reference an id they did not just write** call `touch` (registers it like a dedup hit, or
`NoLongerAvailable` at the `Repo` level if it is gone; `NotFound` from `resolve`, see §3.1): `Repo::resolve`
(hex ids), `reset_branch`, `merge_changeset`, `create_branch`, `undo`, `recover_branch`.
`load_changeset` drops its cache insert if the store no longer has the id. `Repo::purge_cached_changesets`
is the finalize-side purge.
(e) **Sealed.** `seal_generation` closes (and fsyncs) every pooled writer. A writer that was checked out at
that moment is closed when it is returned, never pooled again, so its segment is sealed by a later cycle.
The dry-run preview treats pooled segments as sealed (a real cycle would rotate them) and checked-out ones as
unsealed. Segment state is a per-segment atomic (closed, pooled or checked out).
(f) **`get()` retry.** A `NotFound`-kind failure to map the file, or a tombstoned slot, means the segment is
gone. Any other read error also triggers one index re-read. If the `Loc` is unchanged, a "gone" failure
returns `NotFound` and any other error is returned as is (an EMFILE is not reported as "object not found").
`retire_segment` tombstones a closed segment's slot and drops the store's mapping. Readers keep their own
`Arc<Mmap>` until they finish.
(g) **Mark.** It is now resumable (`Marker`). A cycle takes the generation view, activates the barrier,
snapshots, collects roots, and marks. It then marks the log without the gate, and under the exclusive gate
marks the log entries added since (cursor) plus the pins, to a fixpoint. M3 inserts condemn, index removal
and cache purge there.
(h) **Bench** (`tests/stress.rs`, release, 10 cores, other builds running, so about ±5%). 1M new blobs:
540–553k/s before, 520–548k/s after. 1M dedup hits on young data: 47–50M/s before and after. 1M dedup hits
on old data (the logging path, new bench phase): 29M/s. That was 4.2M/s with a single gate lock and a
global counter, which is why the gate is striped. 256k session puts: about 640k/s before and after. Reopen
and 100k reads: unchanged (26 ms and 20 ms).

**Crash safety at each step.** Tmp files are ignored. A crash after the rename leaves duplicates, and
`or_insert` keeps one valid copy. A crash after the checkpoint but before the cruft rename leaves the
same duplicates. A crash after the cruft rename means the v2 checkpoint no longer names the retired
segment, so the load falls back to a full rescan, which is correct but slow. We never lose a live object.
*(M3 changed the last case, see note (b) below: no rescan and no resurrection.)*

*Implementation notes (M3: `gc/sweep.rs`, `gc/mod.rs`, `store.rs`).*
A real cycle (`GcOptions::sweep()`, or `dry_run: false`) runs: op-log compaction (retention from the options,
otherwise `RepoOptions`) → `seal_generation_at(now)` → mark and finalize → pick → repack → relocate → checkpoint →
retire → expire → checkout-cache release. A `cfg(test)` fault hook (`GcOptions::fault`, `gc::Step`) fires after
finalize and after each of steps 4–8 (including after the *first* retired segment). Departures and decisions:
(a) **Kept objects are traced.** Mark also traces everything it is not allowed to condemn (young, or in an
unsealed segment) and marks its children. Otherwise a young orphan tree, or a CAS loser's changeset, would keep
pointing at an old child that is condemned now, and a later dedup hit on the parent would publish a dangling
reference. Invariant: *no object that stays in the index references a condemned one.* Cost: one more pass
over the young part of the snapshot.
(b) **Step 6 checkpoint lists the retiring sources** as fully scanned with no entries. The v2 loader skips a
table row for a missing segment when no entry maps to it, and does a full rescan only when an entry does.
Without this, a crash between steps 6 and 7 would rescan the not-yet-renamed sources and re-index condemned
records whose children may already be in cruft (from the first rename).
(c) **Checkpoint scan-start race (pre-existing, fixed).** The checkpoint used the largest indexed offset per
segment as that segment's scan start, while iterating the DashMap concurrently with writers. An earlier record
whose insert landed in a shard that had already been visited fell below the scan start and was lost on reopen.
Each segment now has an `indexed` watermark (stored by its single writer after `index.insert`). The checkpoint
reads these *before* iterating, under a new `ckpt_lock` that it shares with the relocate–checkpoint–retire
section. Regression test: `store::tests::a_checkpoint_racing_writers_loses_no_record` (fails against the old
code). Hot path: one release store per write; the stress bench is unchanged (below).
(d) **Relocated records stay old.** `register_segment` adds the output as a closed, sealed slot below the
latest watermark (`old_slots`), so dedup hits on moved objects keep being logged.
(e) **Picking.** A sealed, closed segment is picked if it has no live bytes, if `aggressive` is set, or if
live/size < 0.5. Small segments (< 16 MiB) are merged when at least two copying picks result. Output shards
of about 256 MiB (whole source segments, so they are disjoint) are written in parallel to
`.gc-tmp-<cycle>-<session>-<k>` (`create_new`, always fsynced, whatever `RepoOptions::fsync` says), then
renamed to `seg-gc-<cycle:06>-<session>-<k:03>`. The session suffix avoids name clashes across processes. A
source is retired only when none of its ids is still indexed there. Otherwise it is kept with a warning.
(f) **Report semantics** (both modes). `segments_in` = sources retired (or that would be), `segments_out` =
outputs written (or that would be). `bytes_freed` = record bytes of the condemned objects. They leave the
index at once, but disk space comes back only once their segment is repacked and its cruft expires, so a
non-aggressive cycle that picks nothing still reports them. `cruft_bytes` = bytes left in `cruft/` after
expiry.
(g) **`GcOptions::now`** (an injected clock) drives retention, the seal time, cruft rename mtimes and expiry,
and checkout aging. Retired files get mtime = `now` on rename, so the TTL counts from retirement.
(h) **`gc_recover(id) -> usize`** first returns 0 if the id is live (touching it). Otherwise it scans the
cruft files **and the live segments** (condemned records in segments that were not repacked are unindexed but
still on disk) for unindexed records. It verifies each hash and re-appends the object **and everything it
references that is missing**, through a normal `WriteSession` (synced). It returns the number of objects
restored, or `NotFound` if the root record is nowhere. Recovered objects are young: kept by the next cycle.
(i) **Checkout caches.** `gc.state` now persists `sealed_ms` (the previous cycle's seal time). A
`checkouts/<cs>` cache is released if a previous cycle exists, it is not the base of any
`workspaces/*.state`, and its mtime (the actor touches it on reuse) is older than the previous seal. It is
renamed to `.gc-del-*`, its mtime is re-checked (and it is renamed back if it was touched), then it is
removed. Stale `.tmp-*`/`.gc-del-*` directories older than 24 h are removed too. A dry run reports the same
bytes without deleting anything.
(j) **Seeded generators instead of a property-testing crate.** `gc::sweep::tests::property_random_ops_with_gc`
uses xorshift64*. Six seeds × 160 ops (about 35 cycles each, with crashes and reopens); fsck, closure and
readability are checked after every cycle.
(k) **Numbers** (release, same laptop). 1M blobs: 556–586k/s before, 585–598k/s after. Dedup hits:
48–51M/s → 47–49M/s. On old data: 26–27M/s → 28–29M/s. 256k session puts: 711–721k/s → 716–737k/s.
Checkpoint 15 ms, reopen 25 ms, 100k reads 21 ms, unchanged. `bench_mark_and_fsck`, extended with a deleted
100k-file branch: a sweep condemning 100,300 of 327,900 objects takes 109 ms. An aggressive repack of the
remaining 227,600 objects (84 MB → one output) takes 124 ms. Checkpoint plus reopen afterwards: 8 ms.
(l) **Known gap.** If `index.ckpt` is lost or corrupt, the full rescan re-indexes condemned records in
segments that were never repacked. They are garbage (unreachable) and are condemned again next cycle, but a
dedup hit on one in between can publish a reference to a child that was already retired. That shows up as
`missing` in the next `GcReport` and in `fsck`, and `gc_recover` restores the child while it is in cruft
(24 h by default). Fixing this needs a persisted list of condemned ids per kept segment (deferred).
Narrowed by the review (below, (d)): checkpoints and `gc.state` are now durable, and a segment shorter than
its checkpoint entry no longer rejects the whole checkpoint. What remains is external loss or corruption.

*Implementation notes (M5: `gc/edges.rs`, `gc/incremental.rs`, `gc/mark.rs`, `gc/mod.rs`, `gc/sweep.rs`).*
(a) **Sidecars live in `objects/edges/<segment>.edges`, not `objects/<segment>.edges`.** This departs from
the plan because `ObjectStore::open` indexes every regular file in `objects/` whose name starts with `seg-`,
so `seg-….edges` would be scanned as a segment. The subdirectory also keeps them away from `cruft/`.
(b) **Format** (`MLCEDG01`, little-endian): a header (rows u32, edges u32, `covered` u64 = segment bytes the
file describes, the segment name), then `offs` (rows × u64 payload offset, ascending), `ids` (rows × 32),
`starts` ((rows+1) × u32, CSR offsets), `children` (edges × 32 ObjectId) and `kinds` (edges × u8: what the
parent expects), then a blake3 checksum of everything before it. There are no `ObjIdx`es: a row is looked up
by payload offset and **its id is compared**, so a row applies only to the object it names (content
addressing). Loading validates the size, the segment name, `covered` ≤ segment length, the checksum, ascending
offsets, monotonic starts and the kind bytes. Any failure is treated like a missing file. Rows exist only
for trees and changesets.
(c) **When they are written.** A sweep (never a dry run) first deletes sidecars of segments that are no
longer live, plus stray tmp files. It then builds the missing sidecar of every sealed, live segment from the
cycle's snapshot entries in that segment (parallel; one `map_segment` per segment; every record's hash is
verified before its children are taken), and the mark uses them. Repack writes each output shard's sidecar
after the shard is renamed, from the source rows (or decoded when there are none). A failed repack removes
them, and retirement removes a segment's sidecar right after the segment goes to cruft. `atomic_write`
(tmp + rename) with no fsync: a torn or lost sidecar only costs a decode.
(d) **Mark.** An *old* tree or changeset with a valid row is expanded from the row. Everything else (young,
unsealed, no or bad sidecar, or `verify` mode as in fsck) is read and decoded as before. "Never wrong,
only slower" holds structurally: the row's id equals the object's id, and objects are immutable. Trade-off: a
mark served from sidecars does not read the segment, so it does not notice bitrot in an old tree. `fsck`
(verify) still does.
(e) **Incremental mark** (the soundness argument is the module doc of `gc/incremental.rs`). After the
durable roots (R1, R2, R3, R6) are traced, and before pins, the barrier log and kept objects, the closure
`D_k` is captured as (segment name, payload offset, 24-bit id tag) per member, but only if the mark was
*closed in the snapshot*: nothing unreadable, and no edge to an id outside the snapshot. The next cycle sets
exactly those bits before tracing (Claim 1: safety, unconditional) if every member is found at its recorded
location with a matching tag. Otherwise it does a full mark. The seed is used only when every durable root
that went away is a changeset ancestor of the current roots (Claim 2: exactness, no extra retention).
Otherwise there is history to collect and the cycle marks from scratch. A sweep records the relocations it
makes; a member that fails to relocate drops `D_k`. `aggressive` forces a full mark, and so does every 8th
cycle (`MAX_STREAK`). `D_k` lives only in memory (8 B per member), so a restart means one full mark. In
`cfg(test)` every seeded mark is asserted equal to a full one. The property test, the crash test and a new
racing test (`seeded_sweeps_racing_writers`) run with that oracle on, and mutation checks (dropping the
closed-in-snapshot check, the removed-roots walk, a sidecar row's child, or relocation tracking) each make
tests fail.
(f) **Numbers** (release, same laptop; `gc::tests::bench_mark_1m_objects`, 1,041,300 objects = 1M files in
a 100×10×10×100 tree plus 5000 single-file commits; dry-run `mark_ms`, which includes the 18–23 ms snapshot):
decoding everything (36,300 trees and changesets) 69–91 ms; with sidecars 63–74 ms (0 decoded); seeded
after +100 commits 31–40 ms (500 decoded), seeded with nothing new 32–39 ms. The first sweep builds the
sidecars inside its mark: 140–154 ms (one 71.8 MB sidecar: 36,300 rows, 2.1M edges, 33 B per edge). A seeded
sweep afterwards: mark 34–42 ms. Sidecars save little here because these trees are small, uncompressed and
cheap to decode. What remains is the snapshot plus one id binary search per edge. The seed probe was
first written with shared atomic counters and cost about 64 ms; with per-word accumulation it costs about 5 ms.
`put`/`get`/`cas` are unchanged (the stress bench was not rerun).

*Review notes (adversarial review of M0–M5; each item has a test that failed before the fix).*
(a) **Writes spanning two cycles lost objects.** The barrier log is drained at a sweep's finalize, and pooled
writers are sealed by the next cycle. A multi-step write that outlived two cycles could therefore have
an object condemned before it published it. Examples: `import_dir` storing blobs while two sweeps
run back to back, or a dedup hit on old garbage logged during cycle N and then left to cycle N+1. Fix, in two
parts. (1) `GcState::carry`: the ids drained at a finalize are marked again by the next cycle. (2)
`ObjectStore::write_ticket()`: an RAII ticket that records the generation the write started in. It is taken
by `commit_files`, `import_dir`, `merge_changeset`, `Workspace::commit` and `Workspace::delete_file` before
they store anything, and dropped after the head CAS or state-file write. A finalize that finds a ticket from
two or more generations back condemns nothing (it logs a warning, and the barrier log is kept). The grace rule
from §2.4 still holds for writers outside these operations (the public `store().put` + `cas`); pins remain
their escape hatch. Tests: `gc::sweep::tests::{a_writer_spanning_two_sweeps_loses_nothing,
a_dedup_hit_during_a_cycle_survives_the_next_one}` (they use a `cfg(test)` hook inside `import_dir`).
(b) **`undo` and `create_branch` published untouched ids.** `undo` CASes to a target read from the op log,
and compaction can drop that entry (and the root it was) before the CAS. `create_branch` copies another
branch's head, which may move or go away meanwhile. Both now `touch_changeset` the target first, which logs
it and refuses an id the store no longer holds (now `NoLongerAvailable`; `undo` reports `NothingToUndo`). Test:
`gc::tests::undo_and_branching_refuse_collected_targets`.
(c) **Retire: rename first, then tombstone.** Previously the slot was tombstoned before the rename into
`cruft/`, and a failed rename only logged a warning. Later checkpoints then omitted the slot, so the next open
fully rescanned the leftover `seg-*` and re-indexed condemned records whose children were already in cruft.
Now a segment that cannot be moved stays live: it is empty and still listed as fully scanned, and the next
sweep picks it again. Test: `a_failed_cruft_rename_keeps_the_segment_and_nothing_comes_back` (it makes
`cruft/` read-only).
(d) **Crash durability of the index.** `index.ckpt` and `gc.state` are now written with
`fsutil::atomic_write_durable`: the tmp file is fsynced, renamed, and the directory is fsynced. A
zero-length checkpoint after a power loss would otherwise mean a full rescan, which is (l). Separately, a
segment shorter than its checkpoint entry (an unsynced tail cut by a power loss) used to reject the whole
checkpoint. Now only that segment's entries past its end are dropped; their bytes are gone anyway. Test:
`store::tests::a_segment_shorter_than_its_checkpoint_only_loses_its_tail`. The fsync uses plain `fsync(2)`,
as the rest of the crate does; on macOS that does not flush the drive cache (`F_FULLFSYNC`).
(e) **Numbers.** Put, get and CAS code is unchanged. The two new `ObjectStore` fields were A/B-tested under
the same load (stubbed out vs present): 1M blobs 545k/s vs 550–568k/s; dedup hits 43–46M/s vs 44–45M/s; on old
data 26M/s vs 26M/s; session puts 695–700k/s vs 700–718k/s. The pre-review baseline taken earlier on a
less loaded machine was 587k / 52.7M / 29.0M / 740k. Checkpoint 14–16 ms, unchanged with the fsync on this SSD.

*Constraint 4 notes (finalize budget, porcelain yield; `gc/mod.rs::mark_cycle`, `gc/barrier.rs`).*
(a) **The exclusive hold no longer grows with the number of condemned objects.** Step 2 used to remove every
condemned id from the index under the gate (O(condemned): ~100k DashMap removals for a deleted large branch).
Now the candidates (`sealed ∧ ¬young ∧ ¬marked`) and a `HashSet` of their ids are computed *before* the gate,
right after one more lock-free pass over the barrier log. Under the gate the finalize marks only what was logged
in the last moments plus the pins; if the mark count changed, it drops newly marked candidates. A sweep then
**installs the condemned filter** (an `Arc` swap) and **takes** the log: each of the 64 shards' id vector and
hash set is `mem::take`n and its epoch bumped, O(shards) whatever the log holds. After the gate is released the
taken shards are concatenated into the new `carry` and the old carry and hash sets are freed (O(entries): the log
keeps everything since the last successful sweep, ~3 ms for 1M entries, and an abandoned cycle keeps it all).
Then the condemned ids leave the index and `cs_cache`, the filter is removed, and only then is the barrier
deactivated. `install_condemned` returns a `FilterGuard` that removes the filter on drop, so a panic cannot
leave it on.
While the filter is installed, `log_hit` (every dedup hit and `touch` during a cycle) checks it **before** the
index and misses on a condemned id, so the writer stores a fresh copy. `index.insert` overwrites the entry, and
`remove_condemned(id, old_loc)` leaves a moved entry alone. The filter is cleared only after the removals, so a
cleared filter means the index is exact. Measured (debug, 50k condemned, 2M ids in the barrier log): gate held
≤ 21 µs, where handling the log under it would take 5–8 ms; a writer hammering dedup hits on old data waited at
most a few ms (scheduling).
(b) **Budget.** `GcOptions::gate_budget` (default `gc::GATE_BUDGET` = 5 ms) bounds each finalize attempt, from
the gate request to its release. The stripes are taken with `try_write_until(deadline)`; writers queue behind a
pending exclusive request, so they wait at most until the deadline. If the gate cannot be taken in time, or the
work under it ran past the budget, the attempt releases the gate before installing anything. Nothing has
changed at that point: the marks only grew and the log was only read. A new attempt follows (after 1, 2, 4 ms;
`FINALIZE_ATTEMPTS` = 4, so a preempted attempt does not cost the cycle). After the last attempt the cycle is
**abandoned**: `Ok(GcReport { abandoned: true, .. })`, nothing condemned, repacked or deleted, the barrier
log and `carry` kept. The previous cycle's incremental seed (`prev`) is put back, since nothing moved, so the
retry is seeded again instead of marking from scratch (a failed cycle, `Err`, still drops it). A sweep's op-log compaction and new watermark stand. A cycle
that condemns nothing is already a valid outcome (the write-ticket rule produces one), so every crash-ordering
and generation argument above holds unchanged. `gc_candidates` (diagnostics) retries up to 8 times.
(c) **Porcelain yield.** `Repo::porcelain_busy()` counts in-flight porcelain operations (an `AtomicUsize` in
`repo::Inner`, RAII `PorcelainGuard`, nesting allowed). Counted: `commit_files`, `import_dir`,
`merge_changeset` (so `merge`, `sync_from`), `export_git`, `write_tree_to` (checkouts and their caches), and
in the workspace actor `commit`, `delete_file`, `restore`, `materialize` and `transition_from` (checkout of a
new base). The daemon scheduler does not start a cycle while it is set. `Repo::gc` also returns an abandoned
report at once if it is set when the cycle starts (before compaction), unless `GcOptions::yield_to_porcelain`
is false. Tests that race GC against writers on purpose turn it off.
(d) **Tests.** `gc::tests::{a_finalize_over_its_budget_abandons_the_cycle_cleanly` (budget 0: abandoned after
`FINALIZE_ATTEMPTS`, a dedup hit's log entry survives, fsck clean, the next cycle collects), `a_slow_finalize_attempt_is_retried`,
`writers_wait_at_most_the_gate_budget` (50k condemned and 2M ids in the barrier log: max hold ≤ budget + 2 ms and
below half of what handling the log costs, max writer wait ≤ budget + 50 ms scheduling slack),
`the_condemned_filter_turns_dedup_hits_into_fresh_copies`, `a_cycle_yields_to_porcelain_in_flight`,
`an_abandoned_cycle_keeps_the_incremental_seed}` and `barrier::tests::the_condemned_filter_is_removed_even_on_unwind`.

*Second review notes (adversarial review of the constraint-4 and recovery work; a 2,700-cycle stress run
against 6 writers found no data loss).* (a) **Log work under the gate.** The budget was checked before the
drain, so a writer could wait budget + O(log). Now only the O(shards) take happens after the check (constraint
4 notes (a)); `writers_wait_at_most_the_gate_budget` fails with the drain under the gate. (b) **Panic in
`deleted_branches`.** The owner fallback re-read the op log for the branch and sliced `[1..]`; a compaction in
between could empty it (panic), and a recreated branch could give the wrong owner. Now one read,
`Refs::entries_per_branch` (snapshots expanded per branch), and the fallback looks only at entries older than
the `delete` in that listing. Test: `tests/repo.rs::a_legacy_delete_without_owner_takes_it_from_the_older_entries`.
(c) **Error kinds.** `resolve` returned `NoLongerAvailable` for any well-formed id it does not hold, including
ids that never existed; it now returns `NotFound("revision …")`. `load_changeset` mapped every `NotFound`
from the store to `NoLongerAvailable`, including an index entry pointing into a retired or missing segment;
now only "not in the index" is `NoLongerAvailable`, and an indexed id that stays unreadable (after one retry,
for a concurrent repack) is `Corrupt`. Test: `tests/repo.rs::an_indexed_changeset_in_a_missing_segment_is_corrupt`.
(d) **Filter by RAII** (`FilterGuard`, above). (e) **Touch → publish without a ticket.** `create_branch`,
`reset_branch`, `undo` and `recover_branch` touched their target and published it without a write ticket, so a
thread stalled across two sweeps could publish a condemned head. All four now hold `store.write_ticket()` from
before the touch until after the publish. Test: `gc::sweep::tests::a_branch_publish_spanning_sweeps_keeps_its_head`
(a hook runs three sweeps with op-log retention 0 between touch and publish, for reset, create from an id and
recover; it fails without the ticket in each). (f) **Liveness.** An abandoned cycle keeps the incremental
seed (constraint 4 notes (b)). (g) **Not fixed: the filter is by id, not location.** While the filter is
installed, a dedup hit on a condemned id misses even if a writer already stored a fresh copy of it in this
window, so further writers may store more fresh copies of the same object. The removal skips every moved entry
and the extra copies are ordinary young garbage for the next sweep; the window is the time the removals take
after the gate. Negligible, left as is.

### 2.6 Op-log retention (prerequisite for collecting history)

- `RepoOptions::oplog_retention` defaults to 30 days, with a floor of the last K = 50 entries per
  branch (Q1, confirmed).
- Compaction runs under the op-log mutex. It writes a new op log whose **first line is a `snapshot`
  record** holding every branch's `(head, owner)`, followed by the retained entries with their
  `seq` preserved. It then fsyncs, atomically renames the file, and calls `persist()` with the new offset.
  The snapshot line matters: `Refs::open` replays from offset 0 when `refs.json` is stale, and a
  truncated log without it would rebuild the wrong heads.
- `undo` treats `snapshot` like `create` and stops there. Update the docs, because "deleted branches
  keep their changesets" becomes "...until retention expires".
- *Implementation notes (M2).* (a) Each branch keeps a contiguous **suffix** of its own entries (from
  its first young entry, or its last K, whichever is longer), and the snapshot holds each branch's state
  just before that suffix, so `snapshot + retained` replays to exactly the same heads even with clock skew.
  (b) The K floor applies only to branches that are **live** at compaction time. Applied to a deleted
  branch it would pin that branch's last 50 changesets forever, which contradicts "deleted branches keep
  their changesets until retention expires". (c) Every rewrite bumps an `epoch` stored in the snapshot
  record and in `refs.json`. If they differ, `refs.json` describes another file, and open replays from 0
  (this covers a crash between the rename and `persist()`). (d) The parse, replay and select steps run on the
  stable prefix without the op-log mutex. Under the mutex, compaction only copies the tail appended
  meanwhile, fsyncs, renames and swaps the append and fsync handles. API: `Repo::compact_oplog(now)`,
  `Repo::compact_oplog_with(now, retention, keep)` and `Repo::oplog_roots()` (R2).

---

## 3. API surface

Everything in this block is **library-internal plumbing** (constraint 2). It is called only by the
daemon scheduler, tests and the developer tool, and no protocol request reaches it.

```rust
// mlc-vcs (gc/mod.rs)
pub const DEFAULT_CRUFT_TTL: Duration;   // 24 h
pub const GATE_BUDGET: Duration;         // 5 ms
pub struct GcOptions { dry_run: bool /* default true */, aggressive: bool, oplog_retention: Option<Duration>,
                       cruft_ttl: Duration, extra_roots: Option<ExtraRoots>, now: Option<SystemTime>,
                       gate_budget: Duration, yield_to_porcelain: bool /* default true */ }
// GcOptions::sweep() = a real cycle. GcReport lives in mlc-protocol (only reaches tracing logs):
pub struct GcReport  { cycle, dry_run, objects, marked, condemned, missing, segments_in, segments_out,
                       bytes_freed, cruft_bytes, oplog_compacted, checkout_bytes_freed, mark_ms, total_ms,
                       abandoned: bool }
impl Repo {
    pub fn gc(&self, opts: &GcOptions) -> Result<GcReport>;        // blocking, single-flight; never blocks porcelain
    pub fn gc_candidates(&self, opts: &GcOptions) -> Result<Vec<ObjectId>>;
    pub fn gc_recover(&self, id: ObjectId) -> Result<usize>;       // from cruft (dev tool only)
    pub fn fsck(&self) -> Result<FsckReport>;                      // mark from roots, verify every reachable object
    pub fn pin(&self, id: ObjectId) -> PinGuard;
    pub fn porcelain_busy(&self) -> bool;                          // the scheduler waits while true
    pub fn compact_oplog(&self, now) / compact_oplog_with(..) / oplog_roots();
}
```

**There is no GC request, CLI command or setting.** The daemon task (`mlc-daemon/src/gc.rs`) runs a cycle per
category when its agents are idle, `porcelain_busy()` is false, and the store has grown by more than 50k
objects, holds more than 64 segments, or was last collected 6 h ago. It backs off exponentially after errors,
and retries an abandoned cycle at its next tick (constraint 4). `GcReport` only goes to `tracing` logs.

**Developer tool** (constraint 6): `cargo run -p mlc-vcs --bin mlc-vcs-dev -- <cmd> <repo-dir>`, where `<cmd>` is
`fsck`, `report [--aggressive]` (dry run), `candidates`, or `recover-object <hex>` (`gc_recover`). It is not part of
`mlc` and not installed with it. It takes the data dir's `mlcd.lock` for its whole run and refuses to start
while mlcd holds it. Without a lock file it only warns.

### 3.1 Porcelain recovery (approved and implemented)

| Intent | Request → response | CLI | Backed by |
|---|---|---|---|
| Undo the last change on a branch | `VcsUndo { category, branch: Option<String> }` → `Response::Undone { head: ChangesetInfo }` | `mlc vcs undo <project> [branch]` (default `main`) | `Repo::undo` |
| Undo one change, also when more came since | `UndoChange { category, branch, change }` → `Response::Undone` | `mlc vcs undo <project> [branch] --change <id>` | `Repo::undo_change` |
| See recently deleted branches | `DeletedBranches { category }` → `Response::DeletedBranches(Vec<DeletedBranch>)` | `mlc vcs deleted <project>` | `Repo::deleted_branches` |
| Recover a deleted branch | `RecoverBranch { category, name }` → `Response::BranchRecovered(BranchInfo)` | `mlc vcs recover <project> <branch>` | `Repo::recover_branch` |

`DeletedBranch { name, deleted_ms, owner: Option<AgentId>, last_change: Option<ChangesetInfo> }` (mlc-protocol).
The wording speaks only of changes and branches. Errors (`VcsError`, mapped to user strings by the daemon's `vcs_err`):
- `NothingToUndo(branch)`: "nothing more to undo on X". Returned at the branch's creation, at a deletion, at the
  compaction snapshot, or when the target was collected between reading the op log and the CAS.
- `NotRecoverable(name)`: "X can no longer be recovered". Returned when no `delete` of the name is left in the
  retained op log, or its last change is no longer stored. `BranchExists` if the name is taken again.
- `NoLongerAvailable(id)`: "this change is no longer available". Returned by `load_changeset` (and so
  `changeset`, `diff`, `tree_of`, `read_file`, `log_from`) for a changeset the store's index does not hold,
  and by the barrier `touch` in `reset_branch`, `merge_changeset` and `create_branch`. `is_not_found()` is true
  for it. An indexed changeset whose segment is gone is `Corrupt` (storage damage, not collection).
- `resolve` returns `NotFound("revision …")` for a well-formed 64-hex id the store does not hold: it may have
  been collected, but it may as well never have existed, and nothing cheap tells the two apart.

*Implementation notes (M4b, `repo.rs`).* (a) `deleted_branches` reads the op log newest first. The first entry of
each branch decides: a `delete` of a branch that does not exist now is listed, and `deleted_ms` is the entry's
time. `last_change` is `changeset(entry.old)` (`None` for an empty branch). A branch whose last change is no
longer stored is **left out** with a warning, because it could not be recovered. While its `delete` entry is
retained that cannot happen, since the entry is a root (R2). Snapshot records are skipped: a branch
present only in the snapshot is live. (b) `Refs::delete` now records the branch owner in the `delete` entry (replay
ignores it). For older entries the owner comes from the branch's newest `create`/snapshot entry older than the
`delete`, in the same single read of the op log (`Refs::entries_per_branch`). (c)
`recover_branch` recreates the branch at `delete.old` through `Refs::create` (an op-log `create`, "recover
deleted branch"). Before publishing it `touch`es and loads the head, the same GC barrier as `undo` and
`create_branch`: compaction may drop the `delete` entry between the read and the create. It holds a write
ticket from before the touch until the create (as do `create_branch`, `reset_branch` and `undo`): nothing is
stored, but a stall across two sweeps must not publish a condemned head. (d) Deleted *files* inside a workspace are already recoverable through the
workspace `restore` (trash), and GC keeps trash alive as a root (R3). Test:
`tests/repo.rs::deleted_branches_can_be_listed_and_recovered_within_the_window`, plus
`gc::tests::a_deleted_branch_whose_last_change_is_gone_is_not_recoverable`.

---

## 4. Milestones (all landed)

| M | Scope | Status |
|---|---|---|
| **M0** | Snapshot, parallel mark, `fsck`, dry-run report (tests and `mlc-vcs-dev`). Banned-term enforcement test (mlc-cli). | Landed; notes in 2.2 |
| **M1** | Store groundwork: stable segment slots and tombstones, sealed/watermark, ckpt v2, `get()` retry, barrier hooks (put, dedup hit, cas), `gc_gate`, `cs_cache` purge. | Landed; notes in 2.5 |
| **M2** | Op-log compaction with a `snapshot` record, retention options, `undo` boundary. | Landed; notes in 2.6 |
| **M3** | Finalize, sweep, repack, cruft, expiry, with crash ordering as in 2.5. | Landed; notes in 2.5 |
| **M4** | Daemon scheduler only: idle and porcelain detection, backoff, log metrics. **No GC RPC or CLI command.** Finalize gate budget. | Landed (mlc-daemon `gc.rs`); constraint-4 notes in 2.5 |
| **M4b** | Porcelain `undo`, `deleted` and `recover` (§3.1). | Landed |
| **M5** | Persisted CSR edge sidecar per sealed segment, incremental mark. | Landed (Q4); notes in 2.5 |

### Tests
- Unit: bitset and frontier mark on synthetic DAGs (diamonds, deep chains, shared subtrees); ckpt v1 → v2 load.
- Integration: commit → delete branch → age out of retention → gc → condemned objects gone; every head passes `fsck`; reopen stays consistent.
- **Race tests**: (a) a dedup hit on a condemned-candidate blob during mark ends up live; (b) a put after
  finalize of a condemned id rewrites it; (c) a CAS loser's orphans are kept for one cycle, then collected.
- **Concurrency**: the existing 64 actors × 200 commits test with `gc()` looping in parallel, then `fsck` on every head.
- **Crash injection**: a `cfg(test)` fault hook after each of steps 4–8 in 2.5, then reopen, `fsck`, and check that no live object is lost.
- Property test: random op sequences (commit, merge, delete, undo, reset, gc), with `fsck` after each gc.
- **Constraint 4**: see the constraint-4 notes (d) in 2.5. **Porcelain recovery**: see §3.1.

---

## 5. Resolved questions (owner, 2026-12-17)

All of these are internal defaults, not user settings.

- **Q1 → 30 days + the last 50 entries per branch.** `RepoOptions::oplog_retention = 30d`,
  `oplog_keep_per_branch = 50` (live branches only, M2 note (b)). This is how far undo goes back and how long a
  deleted branch can be recovered.
- **Q2 → chat is not a root.** GC stays independent of mlc-store. An old commit card whose change was collected
  says "this change is no longer available" (`VcsError::NoLongerAvailable`). `GcOptions::extra_roots` (R6)
  remains as an optional hook, but the daemon does not use it.
- **Q3 → cruft TTL 24 h** (`gc::DEFAULT_CRUFT_TTL`). Cruft is only an internal crash and bug safety net. Recovery from
  it (`Repo::gc_recover`, M3 note (h)) is reachable only from `mlc-vcs-dev recover-object`.
- **Q4 → large scale: M5 built.** Edge sidecars and incremental mark (M5 notes in 2.5).
- **Q5 → leave existing porcelain as it is.** `Response::Exported { git_ref }` keeps showing
  `refs/heads/malachite/<branch>`, because export is the deliberate handoff to git. `mlc vcs diff <rev>` keeps accepting
  hex changeset ids. A collected one answers "this change is no longer available".
- Also in scope (resource discipline): GC releases `checkouts/<cs>` caches that no workspace references and
  that are older than one cycle (`GcReport::checkout_bytes_freed`, M3 note (i)).
- **Superseded:** the M3–M4 `VcsGc`/`VcsGcRecover`/`VcsFsck` requests, `Event::GcFinished` and `mlc vcs gc|fsck`
  were removed when §0 was adopted (DECISIONS 41).

> **Update (F3, `docs/VCS_FINGERPRINT_PLAN.md` §4.1):** `checkouts/<cs>` no longer exists. Working copies clone
> from the shared cache `$MLC_HOME/cache/fp`, and GC releases cache entries no branch head or live working copy
> claims (plus a used-recently and young window). Old `checkouts/` directories are deleted on the next cycle.
> Mentions of `checkouts/` above describe the pre-F3 design.
