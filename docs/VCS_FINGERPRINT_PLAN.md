# Fingerprints, the depot, and simple conflict resolution

Status: **F0–F3 implemented** (branch `feat/fingerprints`; as built in §2.1, §4.1, §5.1 and §6.1, review
follow-ups in §5.2). F4 (the depot process) and F5 (CI) are still a plan. Owner decisions 2026-12-17. Builds on
`docs/VCS_GC_PLAN.md`. Its §0 constraints apply here too: people touch only porcelain, and storage words never
reach them.

## 0. Principles

1. **Every file version has a fingerprint:** the BLAKE3 id of its contents. Same contents means the same fingerprint,
   everywhere, forever. This is what mlc-vcs blob ids already are. The plan turns them into the unit of
   distribution, caching and merging.
2. **A simple conflict engine.** A person sees a conflict as *which file*, and for each candidate version *what
   change made it, who made it, and why* (commit, author, message). **Code is never shown by default.** "Pull code"
   shows contents on request.
3. **Resolve like Mercurial.** Per-file history, and a premerge that combines non-overlapping edits. What remains is
   an explicit per-file *unresolved → resolved* state, like `hg resolve`. Resolving means picking a version, i.e.
   a fingerprint.
4. **Move only what's missing.** Agents, mlcd and (later) CI ask for fingerprints they don't have; nothing is
   cloned twice.
5. "Fingerprint" is an internal word, like the §0 plumbing words. People see *versions* of a file, labeled by
   change, author and message.

## 1. What exists today

- Blobs, per-directory trees and changesets are content-addressed (BLAKE3); identical subtrees share ids.
- Every working copy is an APFS `clonefile` of a pristine checkout per base changeset under `<repo>/checkouts/`.
  Each checkout extracts the whole tree again, so the checkout cache outgrew the object store (21 MB vs 8.8 MB).
  *(Replaced by F3, §4.1.)*
- `merge.rs`: one tree-level 3-way merge from a single project-wide merge base, `diffy` inside files. Conflicts write
  markers into the file and land in the merge commit's `conflicts` list. There's no resolve state and no
  per-file ancestry.

## 2. Per-file history (Mercurial filelog analogue)

- A **file version** records `{ fingerprint, parents: [file version ids], changeset }`: the version(s) it was
  derived from, and the change that introduced it. Its id is BLAKE3 of that record, so two histories that reach
  the same contents keep separate history but share one stored copy of the contents.
- Trees point at file versions (the fingerprint is one hop away). Commit, import and merge write file versions.
  Renames carry the parent across paths: detected for exact-fingerprint moves, recorded explicitly when a tool
  moves a file.
- **Migration:** existing trees are read as file versions with no parents. The first commit touching a file starts
  its history. GC roots and mark traverse file versions (an edge type in the M5 sidecar).

### 2.1 F0 as built (`crates/mlc-vcs/src/filelog.rs`)

Where it differs from the sketch above, the code wins, for these reasons:

- **Record.** `FileVersion { fingerprint, parents, change, generation }`, object kind 4 (`ObjectKind::FileVersion`).
  `generation` = 1 + max over the parents, as for changesets, so ancestry walks can stop early.
- **`change` is a change key, not the changeset id.** The changeset id hashes its tree, the tree names the
  versions, and so a version can't name the changeset id. The key is BLAKE3 (derive_key `"mlc-vcs change key v1"`)
  of `(parents, author, branch, message, time_ms)`, everything in the changeset except the tree and the derived
  counts. `Changeset::change_key()` recomputes it, and `Repo::file_version_change(from, version)` walks history from
  `from` to find the changeset. Two changes with the same key (same parents, author, message and millisecond) that
  give a path the same contents from the same parent share one version. That's harmless, since it's the same
  derivation.
- **Trees keep the fingerprint inline** and add the version: `TreeEntry { name, kind, hash, exec, version }`.
  `version` is a trailing optional field and is skipped when `None`. So reading contents (checkout, diff, merge,
  import compare) never takes the extra hop, trees without versions keep their old bytes and ids, and old 4-field
  entries decode as they are. fsck checks that an entry's version has the entry's fingerprint.
- **Migration.** Nothing is rewritten. An entry without a version reads as `FileVersion::root(fp)`
  `{fp, [], change = NULL, generation 1}`. That root is stored only when a new version derives from it. Ancestry walks
  treat an unstored root as parentless with generation 1. An unchanged entry keeps `version: None`, so untouched
  old trees are shared byte for byte.
- **Which version a write gets** (`VersionCtx`): an explicit version wins (workspace commits that already know the
  file's version). An explicit move (`Repo::commit_changes(.., moves, ..)`, `WorkspaceHandle::move_file`) takes the
  source as parent. Unchanged contents keep the old version. Changed contents derive from the old version. A new
  path takes as parent the version of a file deleted in the same change with exactly the same fingerprint (paired
  in path order, each used once). Otherwise the version starts a new, parentless history. So a file deleted and
  re-added later gets a new history, and a move with edits counts as a move only if it was declared.
- **Merge** follows Mercurial's `_filecommit`. A path both sides changed: if one side's version is an ancestor of the
  other's, the descendant is the only parent, and it's reused as is when the result equals its contents. Otherwise
  the new version has parents `[ours, theirs]`, even when the contents are equal (criss-cross merges that reach the
  same text stay two histories, and their merge records both).
- **Per-file common ancestor** (`Repo::file_common_ancestors`, `file_ancestor`, `file_is_ancestor`): git's
  `paint_down_to_common` over versions. It uses a generation-ordered heap, paints from both sides, and stops once
  only stale entries are left. Heads are reduced to those that aren't ancestors of another head, and sorted by
  (generation desc, id asc), so `file_ancestor` is deterministic on criss-cross histories.
- **GC.** Version edges are strong: tree → (fingerprint, version), version → (fingerprint, parents); `change` is not
  an edge. They're defined once, in `gc::edges::decode_children`. The M5 sidecar format went to `MLCEDG02`, which
  stores rows for versions. `MLCEDG01` files are never read. They're ignored and rebuilt by the next sweep, since
  their tree rows lack version edges.
- **Cost** (`bench_mark_1m_objects`, release): the bench's bulk commits create 1M new files. Each now also gets a
  version, so the store goes from 1.04M to 2.05M objects. Full mark without sidecars: ~70 ms → ~370 ms (1M versions
  decoded). With sidecars: ~62 ms → ~195 ms. Seeded incremental: ~31 ms → ~70 ms. Store throughput benches are
  unchanged. A repo with few files per change pays about one small record per changed file.

## 3. The depot (separate process)

`mlc-depot` is a new crate and binary, run by sub-zero as an enabled daemon (`daemons/depot.bash`), on its own
socket `$MLC_HOME/depot.sock`. It owns, per category:

- the object store, refs and op log (moved out of mlcd; GC runs here, same scheduler rules);
- **the map:** changeset → path → file version / fingerprint, served from trees;
- the **shared fingerprint cache** `$MLC_HOME/cache/fp/<aa>/<fingerprint>`: read-only extracted contents, written
  once per fingerprint.

Requests (depot protocol, additive like the others):

| Request | Purpose |
|---|---|
| `Map { changeset, paths? }` | path → (file version, fingerprint, size) for the whole tree or a subset |
| `Fetch { fingerprints }` | ensure they are in the shared cache; returns cache paths |
| `Missing { have: changeset or fingerprint summary, want: changeset }` | the fingerprints the caller lacks (for CI) |
| `Put { files }` / `Commit {...}` / `Merge {...}` / `Resolve {...}` | writes. Only mlcd calls these, on behalf of agents and people |

mlcd becomes a client: workspace actors stay in mlcd, but read and write through the depot. Agents never talk to the
depot directly; they keep using mlcd's tools. When the depot is down, mlcd reports "history is unavailable", and
sub-zero restarts it.

## 4. Working copies from the shared cache

- An agent's working copy is still the **whole tree**. Each file is a `clonefile` of its fingerprint in the shared
  cache, so it shares disk blocks with every other copy and is never extracted twice. `checkouts/` goes away.
- Moving a workspace to a new head re-links only the paths whose fingerprint changed (diff of two maps, with
  identical subtrees skipped by hash).
- The cache is plain files keyed by content. Entries no map references are released by the depot's GC on its usual
  schedule; nobody browses the cache.

### 4.1 F3 as built (`crates/mlc-vcs/src/fpcache.rs`, `workspace.rs`)

This lands inside today's process: mlcd owns the cache until F4 moves it to the depot. Where it differs from
the sketch above, the code wins. Decisions made without the owner are marked **(decided)**.

- **Layout.** `<root>/<aa>/<fingerprint>` (64 hex), plus `<root>/claims/`. The daemon uses one root for every
  category, `$MLC_HOME/cache/fp` (`RepoOptions::fp_cache`, `DaemonConfig::fp_cache_dir`). The library default is
  `<repo>/cache/fp`. One live cache instance per root per process, shared by every `Repo` using it.
- **Entries** are written once: the blob is read from the store and its fingerprint re-checked, then it goes to a
  `.tmp-*` file in the same directory, is made read-only (0444) and renamed into place. A concurrent writer of the
  same entry is harmless (same contents). **No fsync (decided):** instead, an entry this process did not write
  is re-hashed on its first use in this process. A mismatch, such as a write torn by a power loss or a stray edit,
  is rewritten. For a 37.5 MB tree that check costs one read of the tree, once per daemon start.
- **Entries from a commit.** A commit has just read the agent's file, so a file of 64 KiB or more becomes the entry by a
  clone of itself (`FpCache::adopt`), if there is none yet. Without it the agent's file and the entry written later from
  the store were two copies on disk of every image. The file may change between the read and the clone, so such an entry
  counts as not verified: its first use hashes it. Smaller files are not worth the calls.
- **Dropping entries.** `Repo::drop_cached_files` (disk space, `mlc-daemon/src/storage`) removes given entries under the
  same rule as the release: not one used recently in this process. They are written again when needed.
- **Working copies.** Materializing notes every fingerprint as used, creates the folders, then in parallel clones
  each file's entry (`clonefile(2)`), sets its mode (0644/0755) and records the dirstate. The clone keeps the
  entry's mtime. That is safe for a new working copy, which has no build output yet, and it keeps the dirstate
  trusted at once. Symlinks are written from the store. **Fallbacks:** if the entry vanished between the lookup
  and the clone, the clone is retried, up to 3 times, rewriting the entry. If cloning is unsupported (other OS,
  filesystem or volume), the entry is copied (`std::fs::copy`, which clones where it can). If that fails too, the
  file is written from the store. `checkouts/` is gone.
- **Transitions** (reconcile, sync, a commit merged with a moved branch) diff the two trees and skip identical
  subtrees by id. They remove the paths that went away first, so a file↔folder swap has room, then re-link only
  the changed files. Each new clone is renamed over the old file atomically and **gets the current mtime
  (decided)**, so build tools see the change. The unchanged files keep their inode and mtime.
- **Release (GC).** Every sweep, and every dry run (which only counts), runs it after cruft expiry. An entry is
  kept when any of these holds:
  1. It is *claimed*: a file of a branch head, or of the base of a workspace whose working copy still exists, of
     any repository using the root. Repositories open in the process are asked live. Their claims are also
     written to `claims/<blake3(repo dir)>.claim` (`MLCFPC01`: the repository directory and its fingerprints, with a BLAKE3 checksum) so that a later
     process knows them before they sweep. A claim whose repository directory is gone is dropped. An unreadable
     claim skips the release for that cycle. **A state file whose working copy was removed claims nothing
     (decided)**: the daemon deletes finished agents' directories but leaves their state files, and those would
     otherwise pin every version ever materialized. They stay GC roots for history (R3), unchanged.
  2. It was *used recently*: noted by a materialization or transition of this process since the release before
     last. That is two release intervals, like the generations of segments.
  3. It is *young*: written at or after the previous cycle's seal (`prev_sealed_ms`), or there was no previous cycle.

  Otherwise it is renamed to a `.del-*` tombstone, the used set is checked again, and it is unlinked (or put
  back). Leftover `.tmp-*`/`.del-*` files older than a day go too. An empty cache skips everything, including
  the claims. The bytes released are added to `GcReport::checkout_bytes_freed`, along with old `checkouts/`
  directories. An entry still cloned into a working copy frees its blocks only when the last clone goes.
- **Races (constraint 4 kept).** The release takes no lock that porcelain waits on, except the used-set mutex for
  a moment. Correctness never depends on an entry existing. Users note a fingerprint *before* they look it up, and
  the release re-checks the note *after* moving the entry away, under the same mutex. So either the release puts
  the entry back, or the user's lookup happens after the move and rewrites the entry. A clone that still loses
  its entry retries or falls back. A working copy never depends on an entry once its clone exists. Tests:
  - `fpcache::tests::a_release_keeps_an_entry_noted_while_it_moved` (a hook makes a working copy inside the
    release's window)
  - `a_clone_whose_entry_went_away_retries`
  - `an_unreadable_entry_falls_back_to_the_store`
  - `releases_racing_materializations_lose_nothing` (four threads making working copies while releases loop
    with every entry old and unclaimed, and another thread deletes entries at random)
  - `tests/fp_cache.rs::sweeps_racing_working_copies_never_break_one` (real sweeps a day ahead, not yielding,
    while six workspaces are made, committed, synced and merged; every working copy matches its change, the
    heads' entries survive, fsck clean)

  Mutation check: making a lost entry fail the clone instead of retrying fails three of these tests.
- **Old data dirs.** The first sweep removes `checkouts/` entirely: every cache, `.tmp-*`/`.gc-del-*` older than
  a day, then the empty folder. Nothing reads it any more, and working copies cloned from it keep their blocks.
  (`tests/gc_sweep.rs::old_checkouts_are_removed_by_the_first_sweep`.)

**Numbers** (`tests/working_copies_bench.rs`, release, 10-core laptop, other builds running). The tree is 3,000
files, 37.5 MB. Disk is the drop in free space after `sync(2)`, so it is accurate to a few MB.

| 20 working copies | before (checkouts/) | after (F3) |
|---|---|---|
| of one change: time | 175 ms first, then 31 ms each | 290 ms first, then 128 ms each |
| of one change: disk | 69 MB | 74 MB |
| of 20 different changes (10 files apart): time | 220 ms each | 134 ms each |
| of 20 different changes: disk | **904 MB** | **27–33 MB** |
| moving all 20 to the newest change: time | 1.24 s | 0.45 s |

Disk now grows with the distinct contents plus per-file metadata, about 0.5 KB per file per working copy, and no
longer with the number of distinct bases. Per-file cloning costs about 40 µs a file on APFS (≈90 µs
single-threaded; parallel threads give ≈2×). So a working copy of an *already cached change* is slower than one
directory clone. A cache of cloned folders keyed by tree id would win that back (not built).

## 5. Merge engine

Per file, in order:

1. **Same fingerprint on both sides:** nothing to do.
2. **Only one side changed it** since the file's own common ancestor, found in that file's history (§2) rather than
   the project's: take that side. Criss-cross histories resolve per file, as in Mercurial.
3. **One side's version descends from the other's:** take the descendant.
4. **Premerge:** a line merge (`diffy`) of the file ancestor with both sides. If it's clean, write a new version
   (new fingerprint) with both sides as parents. Its author is the merge, and its message names both changes.
5. **Otherwise the file is unresolved.** The merge record lists the candidate versions (ours, theirs, the ancestor).
   Each candidate is presented as the change that introduced it: commit, author, message, time.

A merge with unresolved files is a **pending merge**: it is stored, but not on the target branch yet. No conflict
markers are written into anyone's files. It lands once every file is resolved.

### 5.1 F1 as built (`crates/mlc-vcs/src/merge.rs`, `pending.rs`)

Where this differs from the sketch above, the code wins. Decisions made without the owner are marked **(decided)**.

- **Tree walk.** `merge_trees` walks the base, ours and theirs trees from the project merge base. A whole subtree
  that is unchanged on one side is taken from the other without descending. A file both sides changed goes to the
  per-file engine (`merge_pair`). Folders recurse. The mode bit merges on its own: a side that changed it wins.
- **Rule order.** The order is 1 (same fingerprint and kind, then `VersionCtx::merge_version`: one version with both
  parents unless one descends from the other), **3 before 2**, then 4 and 5. Rule 3 compares versions
  (`common_ancestor_heads == [ours]` means ours is an ancestor of theirs) and is cheaper. When it applies, rule 2
  would pick the same side. Rule 2 compares fingerprints with the file ancestor's, so an edit and its revert count
  as unchanged. It takes the other side's version as it is, with no new version.
- **The file ancestor** is computed per file, from the versions' own history (§2.1), not from the project base.
  If all ancestor heads share one fingerprint, that is the ancestor. **Two disagreeing heads** (criss-cross) get a
  git-style *virtual ancestor*: the line merge of the two heads over their own ancestor, recursing at most
  `MAX_VIRTUAL_DEPTH = 4` levels. If that merge is clean, rules 2 and 4 use its text. Otherwise, with three or
  more heads, or past the depth limit, the ancestor is *unknown*: rules 2 and 4 are skipped and the file waits for
  a decision. The ancestor candidate shown is the best real head. Unrelated histories (no common version) premerge
  against an empty file, except when one side was last written before file versions existed (its history is
  missing, not unrelated): then the project base's file is the ancestor (§5.2).
- **Premerge** (rule 4) runs only when both sides and the ancestor are text (not `is_binary`, valid UTF-8, each
  under `MAX_DIFF_INPUT`) and `diffy` merges them cleanly. It writes a blob and a version with parents
  `[ours, theirs]` whose change key is the merge changeset's, so `file_version_change` names the merge. Binary
  files therefore never line-merge: one side or a decision.
- **Modify/delete.** If the surviving side's contents equal the base's, the deletion wins. Otherwise **moves are
  followed (decided)**: among the files the deleting side *added* since the base, the first path (in path order)
  that is free on the surviving side and whose version descends from the base version is the move target. The
  surviving side's edit is merged there with the same rules. Versions carry no path, so if the deleting side
  removed several files sharing the base's version (the same contents written by one change, or pre-version
  files), the move is ambiguous and is not followed (§5.2). With no target the file waits, with `Missing` on
  the deleting side. Only explicit moves (or exact-content renames, §2.1) carry version ancestry, so an undeclared
  move with edits is a modify/delete.
- **File/folder clash:** the path waits, with candidates `File` and `Folder` (`MergeContent`). Picking the folder
  keeps the merged folder. Picking the file replaces it, along with any decisions nested under it.
- **No conflict markers anywhere.** `FileChangeKind::Conflicted` is no longer produced by merges.

**Pending merges** are records at `<repo>/merges/<id>.merge` (rmp, `format: 1`, written atomically, and durably
when `fsync` is on). The id is 16 hex characters of the merge's change key. A record holds `into`, `ours` (the
target head when the merge was asked for), `theirs`, `base`, the author and message, a draft tree (ours as a
placeholder at each waiting path), the per-file candidates (`ours`/`theirs`/`ancestor`: content as
`File(FileMeta)`/`Missing`/`Folder`, plus the change that introduced it, from the version's change key or else
the newest change that touched the path, which is best effort and bounded to 10 000 steps), and each file's
resolution `{pick: Side(..) | Combined, result, by, why, time_ms}`. The record fixes the merge's header (parents
`[ours, theirs]`, author, message, time), so versions written by premerge and by decisions carry the change key
of the changeset that finally lands.

- `Repo::merge_changeset` / `Repo::merge`: if anything waits, the outcome has `pending: Some(id)`, `head` equal to
  the **unchanged** target head, and `conflicts` listing the waiting paths. Asking for the same merge again
  (`into`, `theirs`) returns the same pending merge **(decided)**. Merging the same branch (`from`) into the same
  target again, after either moved, **replaces** the waiting merge (§5.2). The protocol shape is unchanged
  (`Merged { head, conflicts }`). The daemon does not announce a waiting merge as `Committed`. The CLI says the
  merge waits and exits 2.
- `resolve_merge_file(id, path, MergeChoice::Side(side) | Contents(bytes), by, why)`: choosing a side that is a
  file writes a version with both sides as parents (`merge_version`). Combined contents are a new blob and
  version, with the exec bit from ours (else theirs). Resolving again replaces the pick.
- `finish_merge(id)` refuses with `VcsError::Unresolved(paths)` while anything waits. Otherwise it writes the merge
  changeset and CASes the target from `ours`. **If the target moved meanwhile (decided)**, the finished merge
  changeset is merged into the new head like any other change (message "merge concurrent changes into X"), and
  that may open a new pending merge. That replaces the old record. If the target moved to something that does
  not contain `ours` (an undo or reset), the merge is redone from `theirs` against the new head instead (§5.2).
  The finish holds the merges lock throughout, so a decision taken meanwhile is never lost. A crash between landing and removing the
  record is healed on load: the record notes its landing changeset, and a record whose landing is in the
  target's history is removed.
- `abort_merge(id)` removes the record. The target was never touched.
- **GC root R3b:** every record's ours, theirs, base, draft tree, landing changeset, and the blob and version of
  each written decision (`gc/roots.rs`, via `pending::record_roots`). It is durable like R3. A record's roots are
  logged in the GC barrier before and after it is written, like a published head, so a cycle that read the
  records before the new one existed still keeps what only it references (§5.2). A record that can't be read is
  logged and skipped. A record whose target branch no longer exists is dropped on load. Finishing or aborting removes tree roots, so the next incremental mark may fall
  back to a full mark. That costs performance, not correctness.

**Workspaces.** `sync_from` whose merge waits returns the outcome and leaves the branch, the working copy and its
base untouched. When the merge is finished, the working copy follows the branch on its next reconcile. A
**commit that races a conflicting branch move (decided)** keeps its changeset (it is the merge's `theirs`, off the
branch for now), makes it the working copy's base so the agent's files stay as written, and returns it. The
workspace then *waits*: `commit` and `sync_from` fail with `VcsError::MergePending(id)` ("this working copy's last
change is waiting for a merge decision") until the merge is finished or aborted. The wait is persisted in the
workspace state file, so it survives restarts. After finishing, the working copy follows the branch. If the
finish opened a new pending merge that holds the commit, the workspace waits on that one. After an abort the
workspace **steps back to the commit's parent (decided, §5.2)**: nothing on disk moves, the commit's changes (and
edits made while waiting) are uncommitted edits again, and the next commit is merged with the branch like any
raced commit. The abandoned commit stays a root of the workspace (state file `abandoned`, GC R3) until then.

Tests: `crates/mlc-vcs/tests/merge.rs` (each rule, criss-cross, contradicting criss-cross ancestors, moves, binary,
modify/delete, file/folder, resolve/finish/abort, finish after the target moved, restart, GC with a pending merge,
workspaces), `crates/mlc-vcs/tests/merge_followups.rs` (§5.2) and `crates/mlc-daemon/tests/merge_waits.rs`.

### 5.2 Review follow-ups

A review of F0–F3 found these; each has a regression test that fails without its fix
(`crates/mlc-vcs/tests/merge_followups.rs` unless noted).

- **An abandoned raced commit lost the agent's work.** The workspace followed the branch head and dropped the
  commit's files. Now it steps back to the commit's parent and keeps everything as uncommitted edits (see
  Workspaces above). An earlier fix that kept the agent's files on top of the head was replaced: the agent's next
  (end-of-turn) commit would have silently overwritten the branch's version of any file both had changed. Now
  that file waits for a decision again. mlcd tells the agent (`merge_decisions.rs`).
- **A decision taken during a finish could be lost.** The finish released the merges lock before merging into a
  moved target. The lock is now a `ReentrantMutex`, held for the whole finish (the nested merge may replace the
  record).
- **Finishing after the target was undone resurrected the undone change.** A target that no longer contains `ours`
  made the finish fast-forward over it. Now the merge is redone from `theirs` against the new head
  (`redo_merge`), keeping the decisions whose candidates did not change.
- **A second pending merge for the same branch pair.** Merging a branch again after it (or the target) moved
  opened a second record next to the first. Now the new merge replaces the waiting ones with the same
  `into`/`from`, and a decision (or question) carries over when the file's candidates are the same contents
  (an ancestor pick also needs the same ancestor). `MergeOutcome.replaced` lists the merges it replaced. mlcd
  announces each as `MergeFinished` with nothing landed, so the card goes away.
- **A workspace waiting on a merge that was replaced** was released as if the merge had been abandoned. Now it
  waits on the pending merge that holds its commit (`pending_merge_holding`).
- **Deleting a branch left merges waiting to land on it.** `delete_branch` now drops them, and a record whose
  target is gone is dropped on load.
- **Pre-version files merged against an empty ancestor.** A file last written before F0 has no version history,
  so every edit on both sides conflicted. Now such a file premerges against the project base's file.
- **A version shared by several removed files** was followed as a move to an arbitrary one of them. Now an
  ambiguous move is not followed and the file waits as modify/delete. The version identity still carries no path
  (no format change).
- **GC could collect a waiting merge's draft tree.** A pending merge record published new roots without logging
  them in the GC barrier. A draft tree written two or more cycles earlier, whose write ticket was gone before the
  cycle finalized, was condemned. This surfaced as a flaky `gc::sweep::tests::seeded_sweeps_racing_writers`.
  Records now log their roots like heads (`pending::tests::a_record_written_during_a_cycle_keeps_its_draft`).
- **A combined version for a merge into another branch** was written at the file's own path in the agent's
  workspace, so the end-of-turn commit put it on the agent's own branch. See §6.1.

## 6. Who resolves: the guideline

The agent doing the merge proposes a resolution for each unresolved file; a person sees it and can change it.

- **Pick a side** when one change's stated intent (its message) covers the other, e.g. a revert, a rename that
  supersedes, or a fix built on the other side.
- **Write a combined version** when both intents are needed. It is a new version, with both sides as parents and
  a message saying why. It goes through the agent's normal sandboxed edit and commit path.
- **Leave it unresolved and ask** when the intents contradict (two different fixes for the same bug). The person
  decides.
- Every resolution records **who** chose (agent or person) and **why** (one line). A person sees, per file: the
  chosen version (change, author, why) and the alternatives, with "pull code" to see contents. "Choose another"
  swaps the pick. Picks can be undone like any change.

Surfaces (porcelain only): `PendingMerges`, `Conflicts { merge }`, `ResolveFile { merge, path, pick, why }`,
`FinishMerge`. CLI: `mlc merge` (§6.1), and its single steps `mlc vcs conflicts <project>`,
`mlc vcs pick <project> <file> <change>`, `mlc vcs show <project> <file> <change>` (pull code). The UI uses a merge card in the room with one row per file:
who, why, Choose another, Show code.

### 6.1 F2 as built

Where this differs from the sketch above, the code wins. Decisions made without the owner are marked **(decided)**.

**Engine additions** (`mlc-vcs`, `pending.rs`; records stay `format: 1`, new fields default):
- a pending merge keeps the branch merged in (`from`; `None` for a commit that raced its own branch, and for
  records written before F2);
- records of older versions may carry a question about a file (`question`). It stays readable; nothing asks one any more
  (DECISIONS 413);
- `clear_merge_decision(id, path)` takes a decision back, so the file waits again. This is "picks can be undone".
  Versions written by the old decision become unreferenced;
- `merge_file_contents(id, path, Side(..) | Decided)` reads one version on request;
- `merge_file_parts(id, path)` gives a text file conflict by conflict: the parts that need nobody (`Same`) and the
  conflicts with both sides and the lines both started from. `ConflictParts::assemble(picks)` builds the file from a pick
  per conflict, so nobody has to write the whole file again. A binary, a removed or a too large file is `whole`;
- `pick_merge_parts(id, path, picks, by, why)` keeps a pick per conflict while the file is only partly decided (a draft in
  the record; the file waits until no place is open), and `leave_merge_file` marks a file as left to an agent. Both stay
  when the merge is made again and the file's versions are the same. A whole-file decision replaces a draft, and turning a
  merge round drops it: half a decision is no decision for somebody else;
- `preview_merge(change, into)` says which files a merge would change, which would wait and in how many places, and moves
  nothing.
  `merge_result(id)` compares the target with what a waiting merge would put on it in the files both sides changed;
- `turn_merge(id, author, keep)` does a waiting merge the other way round, into the branch it came from, and takes the
  decisions that were made along; with `keep` the merge itself goes on waiting. `land(src, from, into, msg)` moves `into` to
  `src` only when it already holds `into`, `from` still stands where it was read, and no merge of `from` into `into` waits in
  which somebody has chosen something (`MergeBegun`). `undo_change(branch, change, author)` takes one change back wherever it
  is in the branch, always with a new change on top.

**Protocol** (additive, `mlc_protocol::merge`): `PendingMerges { category }`, `Conflicts { category, merge }`,
`ResolveFile { category, merge, path, pick, why }` (`pick`: a side, a change id or unique prefix, `combined`
with the text, `parts` with a pick per conflict, or `undecided`), `ConflictParts { category, merge, path }`, `ShowVersion { category, merge, path, candidate }` (a side, a change, or the
decided version), `FinishMerge` and `AbortMerge`. With `merge.settle.v1` also: the picks `draft` (a place per conflict,
some still open), `to_agent` and `file` (contents mlcd reads from a path, for what is no text); `VersionText` (a version from
byte `offset` on, in pieces of `MAX_VERSION_PIECE`), `MergeResult`, and `MergeableBranches { category, into, branch }`. Each candidate is shown as a `ChangesetInfo` (author, message),
never as contents. **ShowVersion, VersionText, ConflictParts and MergeResult are the only requests that carry contents:**
UTF-8 text up to `MAX_VERSION_TEXT` (1 MiB, then `truncated`; `VersionText` gives the rest), and `text: None` for binary
files. `Merged` gained an optional
`merge` naming the waiting merge. This updates §5.1, where the shape was unchanged. Events: `MergePending` (a
merge started waiting), `MergeResolved` (one decision), and `MergeFinished` (landed
with `landed: Some(changeset)`, also announced as `Committed`, or abandoned or replaced by a newer merge, with
`None`). When a person abandons the merge of an agent's raced commit, the agent is told that its changes are
uncommitted edits again, and which files will wait again on its next commit. Human-facing errors
say "a merge `id` waiting for decisions" and never use storage words.

**Who merges (DECISIONS 413–415):**
- an agent merges with one tool. `merge_branch {branch}` brings any branch of the project into its own branch and working
  copy, in every permission mode and without a question; its uncommitted edits are committed first. What cannot be combined
  waits as a merge into the agent's branch, which it settles itself;
- `merge_branch {into: "main"}` lands the agent's own branch. In full-auto without a question, in workspace-write with one
  card ("Merge <branch> into main: N files", Always possible), in read-only never, and not for the agents of a workflow.
  Uncommitted files are named and refused. When `main` has new work it is brought into the branch first, and when that left
  files to decide, or files combined line by line that nobody has tried, the tool stops so that the agent runs its check
  before it lands. `main` therefore only moves to a state that stood in a working copy;
- after a landing the room gets one line: what landed and `mlc vcs undo <project> --change <id>`. When it is taken back, the
  agent whose work it was is told. A settled merge gets one
  line too, with each file, what was taken and why;
- a merge a person starts is the person's: no agent is woken. `SettleMerge { category, merge, agent }` leaves it to an agent:
  the merge is turned round into that agent's branch with the person's decisions kept, the agent settles the rest and may land
  it once without a question. That order belongs to this merge: it ends when the work is on the target, whoever put it there,
  and when the merge is given up. A merge that is completely decided simply lands;
- a merge in which the person has chosen something stays theirs while the agent works on. The agent may bring `main` into its
  branch meanwhile, but its landing is refused until the person's merge is over;
- agents see and decide only merges into their own branch. When their own commit raced the branch, or a person merged
  something into it that needs decisions, they get a short notice;
- nothing here writes into the project folder. What the owner has not committed there stays as it is; their next
  `mlc vcs commit` is merged like every other change, and what clashes waits for them;
- **an agent's why is required, a person's may be empty (decided).** It is cut to one line of at most 300
  characters.

**Agent tools** (`mlc-agent/src/tools/merge.rs`; also exposed to Claude Code through the MCP bridge):
`merge_branch`, `merge_conflicts` (the files and the changes behind each side; with `path` the conflicts of that file, or what
decides it when it goes as a whole), `show_version` (one whole version), `resolve_conflict` (`conflicts`: per conflict target /
incoming / both / own text; or `pick` for the whole file: target / incoming / ancestor / a change id / `combined`, which reads
the file from the agent's working copy; plus `why`) and `finish_merge`. `merge` can be left out while one merge waits. The
guideline is `prompt::MERGE_GUIDELINE`, in every agent prompt (harness and external).

**CLI: `mlc merge`** (`mlc-cli/src/merge/`; DECISIONS 417) is the tool a person merges with:
- without a name it lists the branches with work `main` (or `--into`) does not have (agent, age, files, clean, N conflicts, or that its agent settles it)
  and the merges that wait. With a branch, an `@agent` or the id of a waiting merge it merges: clean is done, with the files
  and the undo command; else it exits with 2 and the merge waits. A merge that was left to an agent is found by its branch
  too: it says how far the agent is, and `--abort` takes it back. The project is `--project`, else the one of the current
  folder, else the only one, else the one that has the branch, so the line copied from the app works anywhere;
- on a terminal it asks first (resolve here, let the agent settle it, leave it) and then shows conflict after conflict: both
  sides under each other with branch, author, message and line numbers, three settled lines around them. Keys: `c` `i` `b`
  current, incoming, both; `e` the file in `$VISUAL`/`$EDITOR` with git's markers; `n` `p` next, previous; `u` undo; `f` the
  whole file from one side; `a` leave the file to the agent; `q` save and quit; `?` help. A file without lines to choose from
  is one question in words. At the end the result is shown and confirmed once;
- **every choice is saved in mlcd when it is made**, so `q`, Ctrl-C, a closed window or ten minutes without a key lose nothing,
  and the same command goes on. When the target moved, the merge is made again and only files that changed are asked again.
  Text from the editor that cannot be saved (the file is another one by now, the merge is over, mlcd is gone, or the person
  leaves while it is still in question) is written to a file, and the command names it;
- what it says landed is what changed on the target. Work that came on the branch after the merge was begun is named as not in it;
- the file in the editor (`markers.rs`) has markers around what is open; what is settled stands as it will be. When it comes
  back it becomes a choice per conflict again, or the whole file if other lines changed too. Markers are longer than seven
  characters when the file itself has such lines. Text that is only half settled is never taken: the tool says why and offers
  to edit on;
- in a script: `--current|--incoming|--both <path>`, `--resolve-with <file> <path>`, `--continue`, `--abort`, `--agent[=name]`,
  `--json`. It begins the merge when none waits (only `--continue` alone does not). Everything is checked before the first
  decision is taken;
- "current everywhere" is the target's file byte for byte when the other side changed nothing outside of the conflicts; else
  its other changes stay combined, as with git. The whole file of one side (`f`, `--current`) always is that file.

**The single steps:** `mlc vcs conflicts <project> [--merge id]`, `mlc vcs pick <project> <file> <version> [--why ..]`
(`version`: `target`, `incoming`, `ancestor`, a change id, `combined --from <path>`, or `none` to take the
decision back), `mlc vcs show <project> <file> [version]` (default: the chosen one), `mlc vcs finish <project>` and
`mlc vcs abort <project>`. `mlc vcs undo <project> [branch] --change <id>` takes one change back, also when more came
since. The merge is found from `--merge` (an id prefix), else as the one waiting on the file,
else as the only one waiting. `mlc vcs merge` names the files, points to `mlc merge`, and exits 2.

**UI:** `StoreState.merges` (per category) follows the three events and is refetched with everything else.
`merges_for_room(room)` gives the merges involving the branch of the room's agent; such a room also needs
attention. `AppStore` gains `pending_merges`, `resolve_file`, `show_version` (not kept in the store),
`finish_merge` and `abort_merge`. The chat widget shows a merge card above the composer: a row per file with the
chosen version (change, author, who chose it and why), the alternatives, the question if any, "Choose another"
(a person's pick, no why needed), "Show code" (fetched on click, kept in the widget until hidden), and Finish /
Abandon. The mock source seeds one merge (Quill's branch into main: one combined proposal, one question) and
answers all six requests.

Tests: `crates/mlc-vcs/tests/merge.rs` (`decisions_can_be_taken_back_and_shown`), `crates/mlc-vcs/tests/landing.rs`,
`crates/mlc-daemon/tests/merge_decisions.rs` (a person's merge: conflict by conflict, show code, choose
another, finish, abort; bit by bit, with a look before and after; an agent's raced commit decided and finished by the agent), `crates/mlc-daemon/tests/landing.rs`
(agents bringing in, settling, landing at once, undo, the owner's folder, a merge left to an agent),
`crates/mlc-cli/tests/merge.rs` (`mlc merge` in scripts and by keys on a pseudo terminal, against a real daemon; its
screens are in `tests/snapshots/merge`, at 80 and 140 columns, with and without colour),
`crates/mlc-cli/tests/cli.rs` (`vcs_merge_decisions`), `crates/mlc-ui-state/tests/state_reducer.rs`
(`merges_track_events_and_rooms`, `mock_merge_decisions`), `crates/mlc-ui-chat` (card model,
`merge_card_shows_code_chooses_and_finishes`), plus unit tests in `mlc-protocol`, `mlc-agent` and `mlc-cli`.

## 7. CI (later)

A CI runner keeps its own fingerprint cache. Each run sends `Missing { have: <last built change>, want: <change> }`,
then receives the map and only the missing fingerprints, and links the full tree from its cache. Refs aren't
cloned and nothing unchanged is transferred.

## 8. Milestones

| M | Scope |
|---|---|
| F0 (built) | File versions with parents (format, migration, GC edges); per-file ancestor; tests on criss-cross histories |
| F1 (built) | Merge engine §5 with pending merges and resolve state, in-process; premerge; replaces conflict markers |
| F2 (built) | Guideline §6 in the agent prompt and tools; porcelain requests and CLI; UI merge card |
| F3 (built) | Shared fingerprint cache and per-file `clonefile` working copies (§4); remove `checkouts/` (§4.1) |
| F4 | `mlc-depot` process: move store, refs, op log, GC and the map behind its socket; mlcd becomes a client; sub-zero daemon script |
| F5 | `Missing` for CI; a `mlc-depot` client library for runners |

F0–F3 land inside today's architecture, each one green on its own. F4 moves the storage behind the process
boundary once its shape is proven. This order keeps every step shippable, and the process split is mechanical by
then.
