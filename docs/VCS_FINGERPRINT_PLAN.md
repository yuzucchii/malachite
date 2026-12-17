# Fingerprints, the depot, and simple conflict resolution

Status: **plan** (owner decisions 2026-12-17). Builds on `docs/VCS_GC_PLAN.md`. Its §0 constraints apply
here too: people touch only porcelain, and storage words never reach them.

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
`FinishMerge`. CLI: `mlc vcs conflicts <project>`, `mlc vcs pick <project> <file> <change>`,
`mlc vcs show <project> <file> <change>` (pull code). The UI uses a merge card in the room with one row per file:
who, why, Choose another, Show code.

## 7. CI (later)

A CI runner keeps its own fingerprint cache. Each run sends `Missing { have: <last built change>, want: <change> }`,
then receives the map and only the missing fingerprints, and links the full tree from its cache. Refs aren't
cloned and nothing unchanged is transferred.

## 8. Milestones

| M | Scope |
|---|---|
| F0 | File versions with parents (format, migration, GC edges); per-file ancestor; tests on criss-cross histories |
| F1 | Merge engine §5 with pending merges and resolve state, in-process; premerge; replaces conflict markers |
| F2 | Guideline §6 in the agent prompt and tools; porcelain requests and CLI; UI merge card |
| F3 | Shared fingerprint cache and per-file `clonefile` working copies (§4); remove `checkouts/` |
| F4 | `mlc-depot` process: move store, refs, op log, GC and the map behind its socket; mlcd becomes a client; sub-zero daemon script |
| F5 | `Missing` for CI; a `mlc-depot` client library for runners |

F0–F3 land inside today's architecture, each one green on its own. F4 moves the storage behind the process
boundary once its shape is proven. This order keeps every step shippable, and the process split is mechanical by
then.
