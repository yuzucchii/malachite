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
