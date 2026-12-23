# Memory: records that agents and people search

**Built and in use:** the store, the search, the agents' tools (`memory_search`, `memory_get`, `memory_write`), `mlc memory`.

**Planned, no code yet:** a Memory panel in the app (`ops-and-memory-views.md`), distance through the history of versions, pins by content
fingerprint (last section).

The main rule: search comes first. There is no index of embeddings, nothing is cut into chunks, and nothing is read before somebody asks. A query is matched
fuzzily against all records of the project, ranked, and answered with a few short hits; the full record is read by its id.

```sh
mlc memory add <project> --help
mlc memory search <project> "<words>"
mlc memory review <project>                  # what agents wrote and nobody accepted yet
mlc memory seed-aliases <project>
```

**Crates and seams**
- **Retrieval module:** `crates/mlc-memory` (`retrieval.rs`). It is pure: records come from a `MemorySource`, and
  current pin versions come from a `PinResolver`. Both are called only after the queries are checked. mlcd plugs in
  the store and the VCS (`crates/mlc-daemon/src/memory.rs`).
- **"The existing fuzzy search"** is `mlc-index`'s nucleo matcher. Its query parsing now lives in
  `mlc_index::fuzzy` (`FuzzyQuery`, `FuzzyMatcher`), and both code search and memory use it. `mlc-memory`
  depends on `mlc-index` for it.
- **Records:** `mlc-store` migration 2 adds four tables:
  - `memory_records`: id, category (NULL means global), tier, kind (decision / constraint / session / other),
    title, body, tags, author, session room, created_ms, changeset, needs_review;
  - `memory_pins`: `(path, version)` per record;
  - `memory_edges`: `derived_from` / `depends_on`;
  - `memory_messages`: the room messages a record points at (by id).
  Links must point at existing records, never at the record itself. Deleting a record or a project cascades.
- **Protocol:** `MemoryId`, the record and hit types in `mlc_protocol::memory`, and the requests
  `MemorySearch`, `MemoryGet`, `MemoryWrite`, `MemoryReview`, `MemorySeedAliases` and `MemorySeen`. `AgentEnv`
  has `has_memory`, `memory_search`, `memory_get`, `memory_write` and `memory_messages`, all with defaults.
- **Seams:** `MemorySource::load` returns every tier of the scope. `PinResolver` has `current_version(category,
  path)` and `includes(category, change)`; the second defaults to `true`.

**Scope and search**
- **Scope:** memory is per project, plus a global tier. A search covers one project and the
  global tier. With no project, it covers the global tier only.
  - A global record an agent wrote is unreviewed text from one project. Until a person accepts it, only that
    project sees it (its origin is the project of the record's session room), along with the global-only view and
    the review queue. Other projects' searches and agents' `memory_get` skip it (DECISIONS 60).
- **Search path:** each call loads the scope's rows once. The matcher then runs over each searchable record's
  title, tags and body. Body matches are discounted (`BODY_DISCOUNT`). Nothing is indexed, cached or pre-scanned.
  - The query is cleaned first: lowercased (the matcher's smart case would make `Database` case-sensitive) and
    with each word's leading and trailing punctuation dropped (`mode?`, `journal,`). Inner punctuation stays
    (`src/db.rs`, `sub-zero`). Alias keys are looked up on the cleaned words.
  - Every query word must match.
  - A word's score is its nucleo score over its self-score, times a compactness factor
    `sqrt(word length / matched span)`. This stops letters scattered across a sentence from counting as a match.
  - Hits need `MIN_RELEVANCE`.
- **Ranking:** the weights are constants at the top of `retrieval.rs`. `$MLC_HOME/memory/weights.toml` overrides
  any of them. The defaults are lexical 1.0, proximity 0.2, ancestry 0.15, recency 0.1 and fan 0.05. The
  non-lexical ones add up to half the lexical weight, so closeness to `current` reorders comparable matches but
  cannot lift a weak match over a strong one (DECISIONS 63). Signals:
  - **Lexical:** the match score described above.
  - **Proximity:** graph distance to the `current` record over both edge kinds, undirected, up to `MAX_HOPS`.
  - **Recency:** half depth in the `derived_from` chain, half write time, each normalised among the query's
    matches.
  - **Fan:** degree / (degree + 3).
  - **Ancestry:** a bonus when the hit is reachable from `current` through its links.
  - An unavailable signal is neutral (0.5). Examples: proximity and ancestry when there is no `current`, and a
    recency half when all matches share the same depth or time.
  - Graph distance runs over memory links only. It does not run through VCS change history (see open items).
  - The graph covers every record of the scope, unindexed ones included. So an unindexed `current` record keeps
    the graph signals, and links through unindexed records still connect. Only searchable records are matched.
- **Current record:** agents may pass `current`. If they don't, mlcd uses the record the agent last fetched or
  wrote in this session. People can pass it with `mlc memory search <project> --near <id> …`.

**Hits and results**
- **Cap and hits:**
  - At most 10 hits per query (`MAX_LIMIT`; `limit` can lower it).
  - On truncation the group has `truncated`, `omitted` and a "narrow the query" hint. There is no pagination.
  - Each hit carries:
    - id, kind and title (cut to 120 chars);
    - a snippet of up to 160 chars around the first match;
    - provenance: author, time, change, pins, session room;
    - `stale` plus `stale_paths`, `needs_review` and `low_confidence`.
  - `already_seen` lists at most as many ids as the group's hit limit, best first; `already_seen_omitted` counts
    the rest.
- **Staleness:** a hit is stale when a pinned path's current version differs from the pinned one, or the path is
  gone.
  - The version is the file's content hash (its blob id in `mlc-vcs`). "Current" means the project's `main`, for
    every reader, agents included (DECISIONS 53).
  - A record written on a change that `main` does not include yet (an agent's unmerged work) pins versions newer
    than `main`'s, not older, so it is not stale. Once the change lands, its pins are compared like any other
    (DECISIONS 59). A record about work that never lands is never flagged; the review queue is where it goes.
  - Lookups are lazy: one tree read and at most one history walk per change per project per call. They run only
    for the hits being returned and for matches the session already received.
  - Global records cannot pin files, so they are never flagged.
  - Stale hits are always returned and flagged.
- **Aliases:** `$MLC_HOME/memory/aliases.toml` (`term = "alt"` or `term = ["alt", …]`) is applied before scoring.
  A query expands to the whole query plus per-word substitutions, and alias matches are discounted
  (`ALIAS_DISCOUNT`). A query shorter than 3 characters is accepted when it is an alias key. Broken config files
  produce a warning in the result and fall back to the defaults. Neither file is ever created by Malachite.
- **Seeding aliases:** `mlc memory seed-aliases <project>` (`MemorySeedAliases`) writes
  `$MLC_HOME/memory/aliases.proposed.toml` and never writes `aliases.toml`.
  - Sources: the `docs/DECISIONS.md` (or `DECISIONS.md`) headings and bold list leads on each project's `main`,
    plus the last 500 change messages there.
  - It proposes abbreviations of 2–4-word runs whose initials appear as a standalone word in the sources (e.g.
    `wal = ["write ahead log"]`). It lists the titles so you can write more by hand.
- **Batching:** `queries[]` returns one group per query, in order, from one load. At most 8 queries; the rest are
  ignored with a hint.

**Edge cases**
- An empty query gets a hint and no dump.
- A too-short query gets a per-group hint. Words of one character don't count toward the 3 characters, so
  `a b o t` is too short; punctuation-only words are dropped.
- A query with no hits gets:
  - up to 5 near-misses (partial or weaker matches above `NEAR_MISS_RELEVANCE`), flagged `low_confidence`;
  - alias suggestions (the entries whose key or alternates fuzzily match a query word, at most 6);
  - a hint pointing at `aliases.toml`.

**One search path (request = tool)**
- `MemorySearch` (the CLI) and the agents' `memory_search` tool call the same function in
  mlcd with the same records, ranking and staleness. The tool's text is `mlc_agent::render_memory_results` of
  that result.
- Only the session differs. A person's search is a session that ends with the call: a record already listed by an
  earlier query of the same batch comes back as its id (in that group's `already_seen`; consumers join it with the
  earlier group, DECISIONS 55). An agent's session lasts while it runs.
- So on a fresh agent session the tool returns exactly the rendering of the request's result.
  `crates/mlc-daemon/tests/memory.rs` checks this for a fixed batch that includes a truncated group and a stale
  hit.

**Agent tools, sessions and writes**
- **Agent tools** (`mlc-agent`; also exported over MCP to Claude Code agents): `memory_search`, `memory_get` and
  `memory_write`. They are offered only when `AgentEnv::has_memory()`. An agent reads its own project's records
  and the global tier only.
- **Session dedupe:** mlcd keeps it per agent session in memory, keyed by the agent's runtime, and drops it when
  the session ends (stop, finish, restart). A record sent in full once is afterwards listed by id under
  `already_seen` and does not take a cap slot. Records an agent writes or fetches with `memory_get` count as
  sent. The UI can read the list with `MemorySeen { agent }` to highlight what an agent has "read".
  - The session remembers which pinned paths were flagged stale when a record was sent. A record that now reads
    stale for another path is no repeat: it is sent again in full, flagged, and takes a cap slot (DECISIONS 61).
  - An agent's session is held for the whole of each search, so its parallel calls take turns instead of each
    starting from the same set (DECISIONS 62).
- **Write tiers:**
  - **Searchable:** short records. Title ≤ 200 chars, body ≤ 2000, ≤ 16 tags, ≤ 32 pins and ≤ 32 links. Agent
    writes record:
    - the author (the agent) and the session room;
    - the agent branch head as the change;
    - pins at their versions on that branch. A path that is not committed there is refused.
    They are flagged `needs_review`. A person's write (`mlc memory add`) uses `main` and is not flagged.
  - **Global records** pin no paths and link only to global records, whoever writes them. Agents write only
    searchable global records (an unindexed one would point at messages no other project can read).
  - **Unindexed:** an id-only tier in the same table, never matched by search. A record there is a title (plus a
    short note) and the ids of existing room messages (`messages`, required). The transcript stays in the room
    and is never copied. Agents write to it freely, with no review flag.
    - Messages must exist and belong to the writer's project. A person's global record may point anywhere.
    - Agents find message ids with `read_channel { ids: true }`, and `post_message` names the message it posted.
    - `memory_get` shows the messages inline (the agent's own project's only; gone ones are named).
    - Searchable records may point at messages too, as extra provenance.
- **Review:** `MemoryReview { category, accept, reject }` lists the queue: agent-written searchable records not
  yet accepted, for the project plus the global tier.
  - Accepting clears `needs_review`. Rejecting deletes the record; only queued records can be rejected.
  - Every id is checked before anything changes.
- **CLI:** `mlc memory search|get|add|review|seed-aliases <project> …`, with `--json` on all of them. `<project>`
  is a project name or id, or `global` for the global tier when no project has that name.
  - `get` is also `show`.
  - `review` lists the queue; `--accept <id>` and `--reject <id>` are repeatable.
  - `seed-aliases global` reads every project's sources.

**What is missing**
- The Memory panel (`ops-and-memory-views.md`).
- Distance in the graph through the history of versions; now only links between records count.
- Pins by content fingerprint (`docs/VCS_FINGERPRINT_PLAN.md`). Only the resolver changes; records keep `(path, version)`.

**Tests:** `crates/mlc-memory/tests/retrieval.rs` (ranking, limits, stale, aliases, batches, nothing read before a query),
`crates/mlc-daemon/tests/memory.rs`, `crates/mlc-agent/tests/memory_tools.rs`, `crates/mlc-cli/tests/cli.rs`.
