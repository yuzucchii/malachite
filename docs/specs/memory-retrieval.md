# Spec: fuzzy-first, DAG-aware memory retrieval

Owner's spec (2026-12-17), verbatim below the mapping. The mapping section says how it lands in Malachite and is
the part to keep current.

## Mapping onto Malachite

- **"The existing fuzzy search"** is `mlc-index`'s nucleo matcher (`crates/mlc-index/src/search.rs`). It searches
  code (symbols, paths). Malachite has **no memory records yet**. The DAG the spec assumes is built from:
  - **Memory records**, a new table in `mlc-store` (SQLite, already per data dir) with columns: id, category, tier,
    kind (decision / constraint / session / other), title, body, tags, author (agent or human), parent session,
    created_ms, and provenance.
  - **Edges:** `derived_from` (ancestry) and `depends_on` (dependency) between records. A record also points at
    the VCS change it was written on, so graph distance can also run through the change history.
  - **Provenance:** changeset id plus `(path, fingerprint)` pins. A record is **stale** when the current fingerprint
    of a pinned path differs from the pinned one. This is a map lookup once `docs/VCS_FINGERPRINT_PLAN.md` F0/F3
    land, and a tree read before that. No pre-scan is involved.
- **Scope (owner decision):** memory is per category, plus a global tier for cross-project records. A search
  covers the current category and the global tier.
- **Search path:** nucleo over the searchable tier's title, body and tags, computed per query at call time. There
  is no index build, no embeddings and no file pre-scan. The SQLite rows are the store; the matcher runs over
  them per query.
- **Tools:** `memory_search` and `memory_get` are agent tools in `mlc-agent` (like `grep`/`repo_map`), served by
  mlcd. The same function serves the UI's Memory panel (see `ops-and-memory-views.md`).
- **Config:** `$MLC_HOME/memory/weights.toml` (ranking weights) and `$MLC_HOME/memory/aliases.toml` (alias map),
  both hand-edited.
  - Seeding the alias map is an explicit `mlc memory seed-aliases` that writes a proposal file for the user to
    merge; it never generates silently.
  - Sources: `docs/DECISIONS.md` titles and commit messages.
- **Write tiers:**
  - **Searchable:** short records with provenance. Writes made by agents are flagged `needs_review`.
  - **Non-indexed:** transcripts, referenced by id. These are the existing room messages, so nothing new is stored.
- **Session dedupe:** kept per agent session in mlcd memory and dropped when the session ends. The UI reads it to
  highlight what an agent has "read".

## Spec (verbatim)

TASK: Add a fuzzy-first, DAG-aware memory retrieval layer to the harness.

PRINCIPLE (hard constraint):
Retrieval starts with fuzzy/lexical search over the DAG. Do NOT build an
upfront embedding index or chunked RAG pipeline. Do NOT pre-scan or pre-index
files before searching. The agent formulates a query, we fuzzy-search, we
rank, we return a small triaged result set. Search is the entry point;
indexing is never a prerequisite for a query.

EXISTING STATE:
The harness already fuzzy-searches DAG trees (nodes have IDs, text content,
and graph metadata: parent/ancestor links, depth, children). Reuse that
search function; do not replace it.

WHAT TO BUILD:

1. DAG-aware ranking on top of the existing fuzzy search.
   Score each hit as a weighted sum of:
     - string/fuzzy match score          (baseline relevance)
     - graph distance to the current node (proximity in the DAG)
     - recency (DAG depth; newer = higher)
     - fan-in / fan-out (dependents count; hot spots rank higher)
     - ancestry bonus (hits that are ancestors of the current node)
   Expose weights as constants at the top of the module so they are tunable.
   If any signal is unavailable for a node, treat it as neutral, not zero.

2. Hard result cap with triage snippets.
   Default top-N = 10. Each hit returns:
     - stable node ID
     - short snippet (bounded length) so the agent can triage without a
       second fetch
     - provenance: source file/changeset + pinned version
     - staleness flag: true if the pinned version is older than the current
       version of that source
   If the cap is hit, include a "narrow your query" hint in the response
   instead of paginating.

3. Query batching.
   Allow the agent to submit multiple fuzzy queries in a single call and get
   results grouped per query. This is the main defense against token burn
   from many small round trips.

4. Tag / alias map for vocabulary mismatch.
   A small hand-maintained map (query term -> alternate terms/tags) applied
   before scoring. Seed it from commit messages and decision-record titles.
   Keep it a plain file the user can edit; do not auto-generate it silently.

5. Session-local dedupe.
   Track node IDs already returned in the current session; suppress repeats
   or mark them "already seen" rather than re-sending full payloads.

6. Write tiers (to keep the searchable corpus lean):
   - Searchable tier: short structured records (decisions, constraints,
     one-line session summaries) with provenance fields.
   - Non-indexed tier: verbose transcripts, referenced by ID only.
   Agents may freely write to the non-indexed tier; writes to the searchable
   tier must carry provenance and are flagged for review.

TOOL CONTRACT (expose to the agent):
  memory_search(query | queries[], limit=10) -> ranked hits with snippets,
    provenance, staleness, and a narrow-query hint when truncated.
  memory_get(id) -> full record (only called after triage).

EDGE CASES:
- Empty/very short queries: return a helpful hint, not a full dump.
- No hits: suggest alias-map expansions and return the top near-misses
  (lower threshold) marked as low-confidence.
- Stale hits: still returned, but always flagged; never silently dropped.

TESTS:
- Ranking: construct a small DAG where a lexically weaker but structurally
  closer ancestor must outrank a lexically stronger distant node.
- Cap: a broad query returns exactly N hits + the narrow-query hint.
- Staleness: a record pinned to an old version is flagged.
- Dedupe: the same ID returned twice in a session is suppressed/marked.
- Batch: two queries in one call return two correctly grouped result sets.
- No-index guard: assert the search path performs no upfront embedding or
  file pre-scan before returning results.

DELIVERABLE:
A single retrieval module plus the tool wiring, with the ranking weights and
alias map in editable config. Do not add new infrastructure beyond what the
existing fuzzy search already needs.
